//! Writing a bundle: pick the files, assign each distinct content to a part,
//! then stream the blobs out of the blob store into the part tars.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::{
    part_file, valid_base_name, FileEntry, Filter, Manifest, PartInfo, Progress, RepoInfo,
    SourceInfo, BLOB_DIR, FORMAT, MANIFEST_NAME, VERSION,
};
use crate::config::RepoKind;
use crate::ops::{bad, conflict, not_found, OpResult};
use crate::service::{valid_path, Service};
use goatgan_storage::{BlobReader, BlobStore};

#[derive(Debug, Default, Clone)]
pub struct ExportOptions {
    /// Repositories to export; empty = every hosted and proxy repository.
    pub repos: Vec<String>,
    /// Only paths under this folder or prefix.
    pub prefix: String,
    /// Only files received at or after this time (Unix seconds).
    pub since: Option<i64>,
    /// Largest part size in bytes; `None` = one part.
    pub split_size: Option<u64>,
    /// Base file name; default `goatgan-bundle-<UTC time>`.
    pub name: Option<String>,
}

struct Blob {
    sha256: String,
    /// A storage that holds it (of the first file that uses it).
    store: Arc<dyn BlobStore>,
    size: u64,
    part: u32,
    /// How many files use this content (progress counts files).
    files: u64,
}

/// What [`write`] will produce.
pub struct Plan {
    manifest: Manifest,
    base: String,
    blobs: Vec<Blob>,
    /// Files left out because their content is missing from the blob store.
    missing: Vec<String>,
}

impl Plan {
    pub fn base(&self) -> &str {
        &self.base
    }
    pub fn files(&self) -> u64 {
        self.manifest.files.len() as u64
    }
    pub fn part_files(&self) -> Vec<String> {
        self.manifest.parts.iter().map(|p| p.file.clone()).collect()
    }
    pub fn repos(&self) -> Vec<String> {
        self.manifest
            .repositories
            .iter()
            .map(|r| r.name.clone())
            .collect()
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub files: u64,
    pub blobs: u64,
    pub bytes: u64,
    /// Files per repository.
    pub repos: BTreeMap<String, u64>,
    pub parts: Vec<PartOut>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PartOut {
    pub file: String,
    /// Size of the tar file.
    pub size: u64,
    /// sha256 of the whole tar file, to check a copy after transport.
    pub sha256: String,
    /// Download URL, when exported by a running server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Tar bytes a blob entry takes: header plus content padded to 512.
fn entry_cost(size: u64) -> u64 {
    512 + size.div_ceil(512) * 512
}

/// Selects the files and lays out the parts. Nothing is written yet.
pub async fn plan(
    svc: &Service,
    o: ExportOptions,
    source: &str,
    out_dir: &Path,
    now: i64,
) -> OpResult<Plan> {
    let base = match o.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) if valid_base_name(n) => n.to_string(),
        Some(_) => {
            return Err(bad(
                "invalid bundle name (use letters, digits, '.', '_', '-')",
            ))
        }
        None => super::default_base_name(now),
    };
    let prefix = o.prefix.trim().trim_start_matches('/').to_string();
    if !prefix.is_empty() && !valid_path(prefix.trim_end_matches('/')) {
        return Err(bad("invalid prefix"));
    }
    let repos = if o.repos.is_empty() {
        svc.repos()
            .into_iter()
            .filter(|r| r.kind != RepoKind::Group && r.active)
            .collect()
    } else {
        let mut v = Vec::new();
        for name in &o.repos {
            let r = crate::ops::repos::get(svc, name.trim())?;
            if r.kind == RepoKind::Group {
                return Err(bad(format!(
                    "{} is a group and stores no files; export its members",
                    r.name
                )));
            }
            crate::ops::repo_active::require_active(&r)?;
            if !v
                .iter()
                .any(|x: &std::sync::Arc<crate::service::Repo>| x.id == r.id)
            {
                v.push(r);
            }
        }
        v
    };

    let mut files = Vec::new();
    let mut infos = Vec::new();
    // The storage each file's content is in.
    let mut stores: HashMap<String, String> = HashMap::new();
    for r in &repos {
        stores.insert(r.name.clone(), r.storage.clone());
        let mut n = 0;
        for a in svc.db.list_assets(r.id, &prefix).await? {
            if o.since.is_some_and(|s| a.cached_at < s) {
                continue;
            }
            n += 1;
            files.push(FileEntry {
                repo: r.name.clone(),
                path: a.path,
                sha256: a.blob_sha256,
                size: a.size as u64,
                origin: a.origin,
                at: a.cached_at,
                part: 1,
                etag: a.upstream_etag,
                last_modified: a.upstream_last_modified,
            });
        }
        if n > 0 {
            infos.push(RepoInfo {
                name: r.name.clone(),
                format: r.format.name().to_string(),
                kind: r.kind.as_str().to_string(),
            });
        }
    }

    // Each distinct content once, in first-seen order; drop what the store lost.
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut blobs: Vec<Blob> = Vec::new();
    let mut missing = Vec::new();
    let mut gone: HashMap<(String, String), bool> = HashMap::new();
    let mut kept = Vec::with_capacity(files.len());
    for f in files {
        let storage = stores[&f.repo].clone();
        let store = svc.stores.get(&storage);
        let key = (storage, f.sha256.clone());
        let lost = match gone.get(&key) {
            Some(l) => *l,
            None => {
                let l = !store.exists(&f.sha256).await.unwrap_or(false);
                gone.insert(key, l);
                l
            }
        };
        if lost {
            tracing::error!(repo = %f.repo, path = %f.path, sha256 = %f.sha256, "blob missing, left out of bundle");
            missing.push(format!("{}/{}", f.repo, f.path));
            continue;
        }
        match index.get(&f.sha256) {
            Some(&i) => blobs[i].files += 1,
            None => {
                index.insert(f.sha256.clone(), blobs.len());
                blobs.push(Blob {
                    sha256: f.sha256.clone(),
                    store,
                    size: f.size,
                    part: 1,
                    files: 1,
                });
            }
        }
        kept.push(f);
    }
    if kept.is_empty() {
        return Err(not_found(if o.since.is_some() {
            "no files match (nothing received since that time)"
        } else {
            "no files match"
        }));
    }

    let mut manifest = Manifest {
        format: FORMAT.into(),
        version: VERSION,
        id: crate::auth::new_password(),
        created_at: now,
        source: SourceInfo {
            server: source.to_string(),
            goatgan: env!("CARGO_PKG_VERSION").into(),
        },
        filter: Filter {
            repos: o.repos.clone(),
            prefix,
            since: o.since,
        },
        part: 1,
        parts: Vec::new(),
        repositories: infos,
        files: kept,
    };

    // Lay out the parts. The manifest repeats in every part and grows with
    // the number of parts, so settle the count first.
    let mut parts = 1u32;
    for _ in 0..8 {
        let n = assign(&mut blobs, &mut manifest, &base, parts, o.split_size)?;
        if n == parts {
            break;
        }
        parts = n;
    }
    for f in &mut manifest.files {
        f.part = blobs[index[&f.sha256]].part;
    }
    for p in &manifest.parts {
        if out_dir.join(&p.file).exists() {
            return Err(conflict(format!("bundle file {} already exists", p.file)));
        }
    }
    Ok(Plan {
        manifest,
        base,
        blobs,
        missing,
    })
}

/// Assigns blobs to parts assuming `parts` parts; returns how many it took.
fn assign(
    blobs: &mut [Blob],
    m: &mut Manifest,
    base: &str,
    parts: u32,
    limit: Option<u64>,
) -> OpResult<u32> {
    m.parts = (1..=parts)
        .map(|i| PartInfo {
            file: part_file(base, i, parts),
            blobs: u64::MAX,
            bytes: u64::MAX,
        })
        .collect();
    for f in &mut m.files {
        f.part = parts;
    }
    // Manifest entry, end-of-archive blocks and some slack.
    let fixed = entry_cost(serde_json::to_vec(m).map_err(anyhow::Error::from)?.len() as u64) + 2048;
    let mut part = 1u32;
    let mut used = fixed;
    let mut stats = vec![(0u64, 0u64)];
    for b in blobs.iter_mut() {
        let c = entry_cost(b.size);
        if let Some(limit) = limit {
            if fixed >= limit {
                return Err(bad(format!(
                    "split size is too small: the manifest alone needs about {fixed} bytes"
                )));
            }
            if used + c > limit && used > fixed {
                part += 1;
                used = fixed;
                stats.push((0, 0));
            }
        }
        used += c;
        b.part = part;
        let s = stats.last_mut().expect("one part at least");
        s.0 += 1;
        s.1 += b.size;
    }
    m.parts = stats
        .iter()
        .enumerate()
        .map(|(i, (n, bytes))| PartInfo {
            file: part_file(base, i as u32 + 1, part),
            blobs: *n,
            bytes: *bytes,
        })
        .collect();
    Ok(part)
}

/// Reads a blob on a blocking thread, hashing what passes.
struct BlobRead<'a> {
    rt: &'a tokio::runtime::Handle,
    r: BlobReader,
    h: Sha256,
    n: u64,
    limit: u64,
}

impl Read for BlobRead<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let room = (self.limit - self.n).min(buf.len() as u64) as usize;
        if room == 0 {
            return Ok(0);
        }
        let n = self.rt.block_on(self.r.read(&mut buf[..room]))?;
        self.h.update(&buf[..n]);
        self.n += n as u64;
        Ok(n)
    }
}

/// Hashes everything written to a part file.
struct HashWrite<W> {
    w: W,
    h: Sha256,
    n: u64,
}

impl<W: Write> Write for HashWrite<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.w.write(buf)?;
        self.h.update(&buf[..n]);
        self.n += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

fn header(path: &str, size: u64, mtime: i64) -> io::Result<tar::Header> {
    let mut h = tar::Header::new_ustar();
    h.set_path(path)?;
    h.set_size(size);
    h.set_mode(0o644);
    h.set_mtime(mtime.max(0) as u64);
    h.set_entry_type(tar::EntryType::Regular);
    h.set_cksum();
    Ok(h)
}

/// Writes the parts into `out_dir`. Runs on a blocking thread. Returns
/// `Ok(None)` when cancelled; partial files are removed on any early end.
pub fn write(
    rt: &tokio::runtime::Handle,
    plan: &Plan,
    out_dir: &Path,
    p: &dyn Progress,
) -> anyhow::Result<Option<ExportResult>> {
    std::fs::create_dir_all(out_dir)?;
    let mut written: Vec<PathBuf> = Vec::new();
    let res = write_parts(rt, plan, out_dir, p, &mut written);
    match res {
        Ok(Some(parts)) => {
            let mut repos = BTreeMap::new();
            for f in &plan.manifest.files {
                *repos.entry(f.repo.clone()).or_insert(0) += 1;
            }
            Ok(Some(ExportResult {
                id: plan.manifest.id.clone(),
                name: plan.base.clone(),
                created_at: plan.manifest.created_at,
                files: plan.files(),
                blobs: plan.blobs.len() as u64,
                bytes: plan.blobs.iter().map(|b| b.size).sum(),
                repos,
                parts,
                missing: plan.missing.clone(),
            }))
        }
        other => {
            for f in written {
                let _ = std::fs::remove_file(f);
            }
            other.map(|_| None)
        }
    }
}

fn write_parts(
    rt: &tokio::runtime::Handle,
    plan: &Plan,
    out_dir: &Path,
    p: &dyn Progress,
    written: &mut Vec<PathBuf>,
) -> anyhow::Result<Option<Vec<PartOut>>> {
    let total = plan.files();
    let mut done = 0;
    p.progress(0, total);
    let mut finished = Vec::new();
    let mut next = plan.blobs.iter().peekable();
    for info in &plan.manifest.parts {
        let part = finished.len() as u32 + 1;
        let tmp = out_dir.join(format!("{}.partial", info.file));
        written.push(tmp.clone());
        let file = std::fs::File::create(&tmp)?;
        let mut tw = tar::Builder::new(HashWrite {
            w: io::BufWriter::with_capacity(1 << 20, file),
            h: Sha256::new(),
            n: 0,
        });
        let mut m = plan.manifest.clone();
        m.part = part;
        let json = serde_json::to_vec_pretty(&m)?;
        tw.append(
            &header(MANIFEST_NAME, json.len() as u64, m.created_at)?,
            json.as_slice(),
        )?;
        while let Some(b) = next.next_if(|b| b.part == part) {
            if p.cancelled() {
                return Ok(None);
            }
            let reader = rt.block_on(b.store.open(&b.sha256))?;
            let mut src = BlobRead {
                rt,
                r: reader,
                h: Sha256::new(),
                n: 0,
                limit: b.size,
            };
            tw.append(
                &header(&format!("{BLOB_DIR}{}", b.sha256), b.size, m.created_at)?,
                &mut src,
            )?;
            anyhow::ensure!(
                src.n == b.size && hex::encode(src.h.finalize()) == b.sha256,
                "blob {} in the store does not match its sha256 or size; export stopped",
                b.sha256
            );
            done += b.files;
            p.progress(done, total);
        }
        let hw = tw.into_inner()?;
        let (h, n) = (hw.h, hw.n);
        let file = hw.w.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;
        let path = out_dir.join(&info.file);
        std::fs::rename(&tmp, &path)?;
        written.pop();
        written.push(path);
        finished.push(PartOut {
            file: info.file.clone(),
            size: n,
            sha256: hex::encode(h.finalize()),
            url: None,
        });
    }
    p.progress(done, total);
    Ok(Some(finished))
}
