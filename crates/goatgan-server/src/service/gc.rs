//! Blob GC: reclaims content nothing points at. See docs/architecture.md 10.3.
//!
//! Every write that stores content and adds a reference does both under
//! `blob_lock` (`Service::record`, the OCI mount), and every reference drop
//! deletes the content under it too. GC finds candidates without the lock,
//! then takes it for each one and checks the database again before deleting.
//! A writer either finished first (the reference is there: GC keeps the blob)
//! or starts after (it stores the content again). Readers only open blobs an
//! asset refers to, which GC never deletes.

use std::collections::HashSet;
use std::time::Duration;

use serde::Serialize;

use goatgan_storage::BlobStore;

use super::Service;
use crate::config::DEFAULT_STORAGE;
use crate::db::now_unix;
use crate::jobs::Handle;

const PAGE: usize = 1000;
const SAMPLE: usize = 20;

#[derive(Debug, Clone)]
pub struct GcOptions {
    /// Count only; delete nothing.
    pub dry_run: bool,
    /// Stored content the database does not know is kept until this old.
    pub min_age: Duration,
    /// Spool and store temporary files older than this go.
    pub spool_max_age: Duration,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GcReport {
    pub dry_run: bool,
    /// Blobs in the store, looked at one by one.
    pub scanned: u64,
    /// Database rows whose reference count was wrong, set right.
    pub refs_fixed: u64,
    /// Content no asset refers to (by the database), removed with its row.
    pub unreferenced: u64,
    pub unreferenced_bytes: u64,
    /// Content in the store the database does not know.
    pub stray: u64,
    pub stray_bytes: u64,
    /// Unknown content younger than `minAge`, left for a later run.
    pub young: u64,
    /// Known blobs whose content is gone from the store (not fixable here).
    /// Samples outside `default` are written `<storage>/<sha256>`.
    pub missing: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_sample: Vec<String>,
    /// Old files in the spool folder (`data.dir/tmp`).
    pub spool_files: u64,
    pub spool_bytes: u64,
    /// The store's own leftover temporary files (not counted in a dry run).
    pub temp_files: u64,
    pub temp_bytes: u64,
    /// Bytes freed (or that would be) in all.
    pub reclaimed_bytes: u64,
    pub cancelled: bool,
}

impl Service {
    /// Runs over every storage in turn; the report adds them up.
    pub async fn gc(&self, o: &GcOptions, h: Option<&Handle>) -> anyhow::Result<GcReport> {
        let mut rep = GcReport {
            dry_run: o.dry_run,
            ..Default::default()
        };
        let mut estimate = 0;
        for name in self.stores.names() {
            estimate += self.db.blob_totals(name).await?.0.max(0) as u64;
        }
        for (name, store) in self.stores.iter() {
            let run = StorageRun {
                name,
                store: store.as_ref(),
                estimate,
            };
            self.gc_storage(&run, o, h, &mut rep).await?;
            if rep.cancelled {
                return Ok(rep);
            }
            if !o.dry_run {
                let c = store.clean_temp(o.spool_max_age.as_secs()).await?;
                rep.temp_files += c.files;
                rep.temp_bytes += c.bytes;
            }
        }

        // Temporary files of the spool folder.
        let (files, bytes) = clean_dir(self.spool_dir(), o.spool_max_age, o.dry_run).await;
        rep.spool_files = files;
        rep.spool_bytes = bytes;
        rep.reclaimed_bytes =
            rep.unreferenced_bytes + rep.stray_bytes + rep.spool_bytes + rep.temp_bytes;
        Ok(rep)
    }

    /// One storage: its `blobs` rows against its listing.
    async fn gc_storage(
        &self,
        run: &StorageRun<'_>,
        o: &GcOptions,
        h: Option<&Handle>,
        rep: &mut GcReport,
    ) -> anyhow::Result<()> {
        let cancelled = || h.is_some_and(Handle::cancelled);
        let (name, store) = (run.name, run.store);

        // 1. Reference counts, as the assets table has them.
        for m in self.db.blob_ref_mismatches(name).await? {
            if cancelled() {
                rep.cancelled = true;
                return Ok(());
            }
            if o.dry_run {
                if m.actual == 0 {
                    rep.unreferenced += 1;
                    rep.unreferenced_bytes += m.size.max(0) as u64;
                } else {
                    rep.refs_fixed += 1;
                }
                continue;
            }
            let _g = self.blob_lock.lock().await;
            match self.db.recount_blob(name, &m.sha256).await? {
                Some(size) => {
                    store.delete(&m.sha256).await?;
                    rep.unreferenced += 1;
                    rep.unreferenced_bytes += size.max(0) as u64;
                }
                None => rep.refs_fixed += 1,
            }
        }

        // 2. The store against the database, both in id order.
        let now = now_unix();
        let min_age = o.min_age.as_secs() as i64;
        let mut after: Option<String> = None;
        loop {
            if cancelled() {
                rep.cancelled = true;
                break;
            }
            let page = store.list(after.as_deref(), PAGE).await?;
            let end = page.len() < PAGE;
            let upto = if end {
                None
            } else {
                page.last().map(|b| b.sha256.clone())
            };
            // Database ids in the same range: listed ones are known, the
            // others are missing from the store. Read in pages to bound memory.
            let listed: HashSet<&str> = page.iter().map(|b| b.sha256.as_str()).collect();
            let mut known: HashSet<String> = HashSet::new();
            let mut cursor = after.clone();
            loop {
                let ids = self
                    .db
                    .blob_ids(name, cursor.as_deref(), upto.as_deref(), PAGE as i64)
                    .await?;
                let full = ids.len() == PAGE;
                cursor = ids.last().cloned().or(cursor);
                for id in ids {
                    if listed.contains(id.as_str()) {
                        known.insert(id);
                    } else {
                        self.check_missing(run, &id, rep).await?;
                    }
                }
                if !full {
                    break;
                }
            }
            for b in &page {
                rep.scanned += 1;
                if known.contains(&b.sha256) {
                    continue;
                }
                if b.modified.is_some_and(|m| now - m < min_age) {
                    rep.young += 1;
                    continue;
                }
                if !o.dry_run {
                    let _g = self.blob_lock.lock().await;
                    // Stored and referenced meanwhile: keep it.
                    if self.db.blob_known(name, &b.sha256).await? {
                        continue;
                    }
                    store.delete(&b.sha256).await?;
                }
                rep.stray += 1;
                rep.stray_bytes += b.size;
            }
            if let Some(h) = h {
                h.progress(rep.scanned, run.estimate.max(rep.scanned));
            }
            if end {
                break;
            }
            after = page.last().map(|b| b.sha256.clone());
        }
        Ok(())
    }

    /// Counts a known blob the store did not list, if it is really gone.
    async fn check_missing(
        &self,
        run: &StorageRun<'_>,
        id: &str,
        rep: &mut GcReport,
    ) -> anyhow::Result<()> {
        if run.store.exists(id).await? || !self.db.blob_known(run.name, id).await? {
            return Ok(()); // written or dropped while listing
        }
        tracing::warn!(
            storage = run.name,
            sha256 = id,
            "blob content missing from storage"
        );
        rep.missing += 1;
        if rep.missing_sample.len() < SAMPLE {
            rep.missing_sample.push(sample_id(run.name, id));
        }
        Ok(())
    }
}

/// The storage GC is working on.
struct StorageRun<'a> {
    name: &'a str,
    store: &'a dyn BlobStore,
    /// Known blobs in all storages, for progress.
    estimate: u64,
}

/// `<sha256>` in `default`, `<storage>/<sha256>` elsewhere.
fn sample_id(storage: &str, id: &str) -> String {
    if storage == DEFAULT_STORAGE {
        id.to_string()
    } else {
        format!("{storage}/{id}")
    }
}

/// Removes regular files directly in `dir` older than `max_age`.
async fn clean_dir(dir: &std::path::Path, max_age: Duration, dry_run: bool) -> (u64, u64) {
    let mut out = (0, 0);
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return out;
    };
    let now = std::time::SystemTime::now();
    while let Ok(Some(e)) = rd.next_entry().await {
        let Ok(meta) = e.metadata().await else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= max_age);
        if !meta.is_file() || !old {
            continue;
        }
        if dry_run || tokio::fs::remove_file(e.path()).await.is_ok() {
            out.0 += 1;
            out.1 += meta.len();
        }
    }
    out
}
