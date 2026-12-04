//! Cleanup policies (`settings.cleanup`): which files a repository can let go
//! of, and removing them. See docs/architecture.md 10.1.
//!
//! A plan is made first (that is the preview). Removing then re-checks every
//! file under the blob lock: a file that was replaced or downloaded since the
//! plan was made stays.

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;

use super::{Repo, Service};
use crate::config::{CleanupPolicy, RepoKind};
use crate::db::{now_unix, CleanupRow};
use crate::jobs::Handle;

const PAGE: i64 = 1000;
/// Files removed per hold of the repository lock (uploads wait at most this long).
const BATCH: usize = 200;
/// Paths listed in a preview.
const SAMPLE: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Reason {
    Unused,
    Snapshots,
    MaxSize,
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Tally {
    pub files: u64,
    pub bytes: u64,
}

impl Tally {
    fn add(&mut self, size: i64) {
        self.files += 1;
        self.bytes += size.max(0) as u64;
    }
}

#[derive(Debug, Clone)]
struct Candidate {
    id: i64,
    path: String,
    sha256: String,
    size: i64,
    reason: Reason,
    /// Removed only if not used since the plan (`last_accessed_at` below this).
    used_before: Option<i64>,
}

/// What a policy would remove from one repository.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPlan {
    pub repo: String,
    pub policy: CleanupPolicy,
    /// The repository before cleanup.
    pub stored: Tally,
    /// What goes, in total and by rule (a file counts for the first rule that picks it).
    pub remove: Tally,
    pub unused: Tally,
    pub snapshots: Tally,
    pub max_size: Tally,
    /// The first paths that would go.
    pub sample: Vec<String>,
    #[serde(skip)]
    candidates: Vec<Candidate>,
}

impl CleanupPlan {
    pub fn files(&self) -> u64 {
        self.candidates.len() as u64
    }

    /// sha256 of the files the plan removes; equal for equal plans.
    pub fn fingerprint(&self) -> String {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        for c in &self.candidates {
            h.update(format!("{}\t{}\t{}\n", c.id, c.path, c.sha256));
        }
        hex::encode(h.finalize())
    }

    fn pick(&mut self, row: CleanupRow, reason: Reason, used_before: Option<i64>) {
        self.remove.add(row.size);
        match reason {
            Reason::Unused => self.unused.add(row.size),
            Reason::Snapshots => self.snapshots.add(row.size),
            Reason::MaxSize => self.max_size.add(row.size),
        }
        if self.sample.len() < SAMPLE {
            self.sample.push(row.path.clone());
        }
        self.candidates.push(Candidate {
            id: row.id,
            path: row.path,
            sha256: row.blob_sha256,
            size: row.size,
            reason,
            used_before,
        });
    }
}

/// What a cleanup run did.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupReport {
    pub repo: String,
    pub removed: u64,
    pub bytes: u64,
    /// Planned files left alone: downloaded, replaced or deleted meanwhile.
    pub skipped: u64,
    pub unused: Tally,
    pub snapshots: Tally,
    pub max_size: Tally,
    pub cancelled: bool,
}

/// Whether `p` may be applied to a repository of `kind`. Hosted files are the
/// only copy (npm packuments and Cargo index files cannot be rebuilt), so the
/// age and size rules are for proxy caches; snapshot builds may go anywhere.
pub fn check_policy(kind: RepoKind, p: &CleanupPolicy) -> Result<(), String> {
    p.check()?;
    match kind {
        RepoKind::Group => Err("a group stores no files; set cleanup on its members".into()),
        RepoKind::Hosted if p.unused_days > 0 || !p.max_size.trim().is_empty() => Err(
            "unusedDays and maxSize are for proxy caches; hosted repositories take keepSnapshots"
                .into(),
        ),
        _ => Ok(()),
    }
}

impl Service {
    /// Writes collected download times to the database.
    pub async fn flush_access(&self) {
        let times = self.maintenance.access.take();
        if times.is_empty() {
            return;
        }
        if let Err(e) = self.db.mark_accessed(&times).await {
            tracing::warn!(err = %e, files = times.len(), "writing download times");
            self.maintenance.access.restore(times);
        }
    }

    /// Works out what `policy` would remove from `r` now.
    pub async fn plan_cleanup(
        &self,
        r: &Repo,
        policy: &CleanupPolicy,
    ) -> anyhow::Result<CleanupPlan> {
        check_policy(r.kind, policy).map_err(anyhow::Error::msg)?;
        // Decisions use download times, so write the pending ones first.
        self.flush_access().await;
        let stats = self.db.cache_stats(r.id).await?;
        let mut plan = CleanupPlan {
            repo: r.name.clone(),
            policy: policy.clone(),
            stored: Tally {
                files: stats.assets as u64,
                bytes: stats.bytes.max(0) as u64,
            },
            remove: Tally::default(),
            unused: Tally::default(),
            snapshots: Tally::default(),
            max_size: Tally::default(),
            sample: Vec::new(),
            candidates: Vec::new(),
        };
        let mut picked: HashMap<i64, ()> = HashMap::new();

        if policy.keep_snapshots > 0 {
            // series → build → files
            let mut series: BTreeMap<String, BTreeMap<String, Vec<CleanupRow>>> = BTreeMap::new();
            let mut after = 0;
            loop {
                let page = self.db.assets_page(r.id, after, PAGE).await?;
                let Some(last) = page.last() else { break };
                after = last.id;
                for row in page {
                    if let Some(b) = r.format.snapshot_build(&row.path) {
                        series
                            .entry(b.series)
                            .or_default()
                            .entry(b.build)
                            .or_default()
                            .push(row);
                    }
                }
            }
            for builds in series.into_values() {
                let old = builds.len().saturating_sub(policy.keep_snapshots as usize);
                for rows in builds.into_values().take(old) {
                    for row in rows {
                        picked.insert(row.id, ());
                        plan.pick(row, Reason::Snapshots, None);
                    }
                }
            }
        }

        if policy.unused_days > 0 {
            let cutoff = now_unix() - i64::from(policy.unused_days) * 86_400;
            let mut after = 0;
            loop {
                let page = self.db.unused_assets(r.id, cutoff, after, PAGE).await?;
                let Some(last) = page.last() else { break };
                after = last.id;
                for row in page {
                    if picked.insert(row.id, ()).is_none() {
                        let used = row.last_accessed_at + 1;
                        plan.pick(row, Reason::Unused, Some(used));
                    }
                }
            }
        }

        if let Some(max) = policy.max_bytes().map_err(anyhow::Error::msg)? {
            let mut left = plan.stored.bytes.saturating_sub(plan.remove.bytes);
            let mut cursor = (i64::MIN, i64::MIN);
            'scan: while left > max {
                let page = self.db.assets_by_access(r.id, cursor, PAGE).await?;
                let Some(last) = page.last() else { break };
                cursor = (last.last_accessed_at, last.id);
                for row in page {
                    if left <= max {
                        break 'scan;
                    }
                    if picked.insert(row.id, ()).is_none() {
                        left = left.saturating_sub(row.size.max(0) as u64);
                        let used = row.last_accessed_at + 1;
                        plan.pick(row, Reason::MaxSize, Some(used));
                    }
                }
            }
        }
        Ok(plan)
    }

    /// Removes what `plan` picked. Hosted repositories then rebuild their
    /// metadata once per artifact folder (`Format::on_changed`), also when
    /// cancelled midway.
    pub async fn run_cleanup(
        &self,
        r: &std::sync::Arc<Repo>,
        plan: CleanupPlan,
        h: Option<&Handle>,
    ) -> anyhow::Result<CleanupReport> {
        let total = plan.files();
        let mut rep = CleanupReport {
            repo: r.name.clone(),
            ..Default::default()
        };
        let mut removed_paths: Vec<String> = Vec::new();
        let mut done = 0u64;
        for batch in plan.candidates.chunks(BATCH) {
            if h.is_some_and(Handle::cancelled) {
                rep.cancelled = true;
                break;
            }
            let lock = self.repo_locks.get(&r.id.to_string());
            let _guard = lock.lock().await;
            for c in batch {
                done += 1;
                // Downloaded since the times were flushed: it is in use.
                if c.used_before.is_some() && self.maintenance.access.pending(c.id) {
                    rep.skipped += 1;
                    continue;
                }
                let gone = {
                    let _g = self.blob_lock.lock().await;
                    match self
                        .db
                        .delete_asset_if(r.id, &c.path, &c.sha256, c.used_before)
                        .await?
                    {
                        Some(orphan) => {
                            self.drop_blob(r, orphan).await;
                            true
                        }
                        None => false,
                    }
                };
                if !gone {
                    rep.skipped += 1;
                    continue;
                }
                rep.removed += 1;
                rep.bytes += c.size.max(0) as u64;
                match c.reason {
                    Reason::Unused => rep.unused.add(c.size),
                    Reason::Snapshots => rep.snapshots.add(c.size),
                    Reason::MaxSize => rep.max_size.add(c.size),
                }
                removed_paths.push(c.path.clone());
            }
            if let Some(h) = h {
                h.progress(done, total);
            }
        }
        if r.kind == RepoKind::Hosted && !removed_paths.is_empty() {
            // The hook runs once per folder with the first path it sees there;
            // a checksum path would make Maven skip the folder.
            removed_paths.sort_by_key(|p| is_checksum(p));
            let lock = self.repo_locks.get(&r.id.to_string());
            let _guard = lock.lock().await;
            self.run_hooks(r, &removed_paths).await?;
        }
        Ok(rep)
    }
}

fn is_checksum(p: &str) -> bool {
    [".sha1", ".md5", ".sha256", ".sha512", ".asc"]
        .iter()
        .any(|e| p.ends_with(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies_fit_the_repository_kind() {
        let snaps = CleanupPolicy {
            keep_snapshots: 2,
            ..Default::default()
        };
        let age = CleanupPolicy {
            unused_days: 30,
            ..Default::default()
        };
        assert!(check_policy(RepoKind::Hosted, &snaps).is_ok());
        assert!(check_policy(RepoKind::Proxy, &snaps).is_ok());
        assert!(check_policy(RepoKind::Proxy, &age).is_ok());
        assert!(check_policy(RepoKind::Hosted, &age).is_err());
        assert!(check_policy(RepoKind::Group, &snaps).is_err());
        assert!(check_policy(RepoKind::Proxy, &CleanupPolicy::default()).is_err());
    }
}
