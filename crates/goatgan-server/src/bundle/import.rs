//! Reading a bundle into this server: map each source repository to a local
//! one, skip what is already here, verify every blob, store the rest and
//! rebuild format metadata.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{read_manifest, Manifest, Progress, BLOB_DIR, MANIFEST_NAME};
use crate::config::{RepoKind, RepoSettings};
use crate::ops::{bad, OpResult};
use crate::service::{Error, Repo, Service, Spooled};

#[derive(Debug, Default, Clone)]
pub struct ImportOptions {
    /// Source repositories to take; empty = all in the bundle.
    pub repos: Vec<String>,
    /// Source repository → local repository, when the names differ.
    pub map: BTreeMap<String, String>,
    /// Create missing local repositories as hosted repositories.
    pub create: bool,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoCounts {
    /// The repository's name in the bundle.
    pub from: String,
    /// `hosted` (stored as uploads, metadata rebuilt) or `proxy` (cache).
    pub kind: String,
    pub imported: u64,
    pub unchanged: u64,
    pub denied: u64,
    pub regenerated: u64,
    pub failed: u64,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSummary {
    pub bundle: String,
    pub source: String,
    pub created_at: i64,
    pub files: u64,
    pub imported: u64,
    /// Already here with the same content.
    pub unchanged: u64,
    /// Here with other content and the repository's rules forbid replacing it.
    pub denied: u64,
    /// Metadata a hosted target builds itself (left out; rebuilt afterwards).
    pub regenerated: u64,
    pub failed: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub created: Vec<String>,
    /// Counts per local repository.
    pub repos: BTreeMap<String, RepoCounts>,
    /// Uploaded part files deleted from the bundle folder afterwards.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
    /// The first few failures.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    /// Stored paths per local repository, for the format hooks.
    #[serde(skip)]
    paths: HashMap<String, Vec<String>>,
}

const MAX_ERRORS: usize = 20;

enum Outcome {
    Imported,
    Unchanged,
    Denied,
    Regenerated,
    Failed(String),
}

impl ImportSummary {
    pub fn processed(&self) -> u64 {
        self.imported + self.unchanged + self.denied + self.regenerated + self.failed
    }

    fn add(&mut self, repo: &str, path: &str, o: Outcome) {
        let c = self.repos.entry(repo.to_string()).or_default();
        match o {
            Outcome::Imported => {
                self.imported += 1;
                c.imported += 1;
                self.paths
                    .entry(repo.to_string())
                    .or_default()
                    .push(path.to_string());
            }
            Outcome::Unchanged => {
                self.unchanged += 1;
                c.unchanged += 1;
            }
            Outcome::Denied => {
                self.denied += 1;
                c.denied += 1;
            }
            Outcome::Regenerated => {
                self.regenerated += 1;
                c.regenerated += 1;
            }
            Outcome::Failed(e) => {
                self.failed += 1;
                c.failed += 1;
                if self.errors.len() < MAX_ERRORS {
                    self.errors.push(format!("{repo}/{path}: {e}"));
                }
            }
        }
    }
}

/// A checked bundle with its targets resolved, ready for [`run`].
pub struct Prepared {
    manifest: Manifest,
    parts: Vec<PathBuf>,
    /// Source repository → local repository.
    targets: HashMap<String, Arc<Repo>>,
    /// Content still to store → the files (manifest indexes) that use it.
    pending: HashMap<String, Vec<usize>>,
    total: u64,
    pub summary: ImportSummary,
}

impl Prepared {
    /// The part files, when nothing in them is left to import: every
    /// repository of the bundle was taken and nothing failed.
    pub fn used_up(&self) -> Option<&[PathBuf]> {
        let all = self
            .manifest
            .repositories
            .iter()
            .all(|r| self.targets.contains_key(&r.name));
        let clean = self.summary.failed == 0 && self.summary.errors.is_empty();
        (all && clean).then_some(&self.parts)
    }
    pub fn total(&self) -> u64 {
        self.total
    }
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

/// Reads the manifest of `path` (any part), finds the other parts next to it,
/// maps repositories (creating them when asked) and works out what is new.
pub async fn prepare(
    svc: &Service,
    who: &str,
    path: &Path,
    o: ImportOptions,
) -> OpResult<Prepared> {
    let p = path.to_path_buf();
    let manifest = tokio::task::spawn_blocking(move || read_manifest(&p))
        .await
        .map_err(anyhow::Error::from)?
        .map_err(|e| bad(format!("{}: {e}", path.display())))?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut parts = Vec::new();
    for (i, part) in manifest.parts.iter().enumerate() {
        let pp = dir.join(&part.file);
        if !pp.is_file() {
            return Err(bad(format!(
                "part {} of {} ({}) is not next to {}",
                i + 1,
                manifest.parts.len(),
                part.file,
                path.display()
            )));
        }
        parts.push(pp);
    }

    let known: Vec<&str> = manifest
        .repositories
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    for name in o.repos.iter().chain(o.map.keys()) {
        if !known.contains(&name.as_str()) {
            return Err(bad(format!(
                "the bundle has no repository {name:?} (it has: {})",
                known.join(", ")
            )));
        }
    }

    let mut summary = ImportSummary {
        bundle: manifest.id.clone(),
        source: manifest.source.server.clone(),
        created_at: manifest.created_at,
        ..Default::default()
    };
    let mut targets = HashMap::new();
    let mut absent = Vec::new();
    let mut to_create = Vec::new();
    for src in &manifest.repositories {
        if !o.repos.is_empty() && !o.repos.contains(&src.name) {
            continue;
        }
        let dst = o.map.get(&src.name).unwrap_or(&src.name);
        match svc.repo(dst) {
            Some(r) => {
                if r.kind == RepoKind::Group {
                    return Err(bad(format!(
                        "{dst} is a group; import {} into a hosted or proxy repository",
                        src.name
                    )));
                }
                crate::ops::repo_active::require_active(&r)?;
                if r.format.name() != src.format {
                    return Err(bad(format!(
                        "{dst} is a {} repository but {} in the bundle is {}",
                        r.format.name(),
                        src.name,
                        src.format
                    )));
                }
                targets.insert(src.name.clone(), r);
            }
            None if o.create => to_create.push((src.name.clone(), dst.clone(), src.format.clone())),
            None => absent.push(dst.clone()),
        }
    }
    if !absent.is_empty() {
        return Err(bad(format!(
            "no repository {} on this server: create it, map the name, or import with create",
            absent.join(", ")
        )));
    }
    // Only once every check passed, so a refused import creates nothing.
    for (src, dst, format) in to_create {
        let r = match svc.repo(&dst) {
            Some(r) if summary.created.contains(&dst) => r, // two sources, one target
            _ => {
                let n = crate::ops::repos::NewRepo {
                    name: dst,
                    format,
                    kind: RepoKind::Hosted,
                    storage: None,
                    settings: RepoSettings::default(),
                };
                let r = crate::ops::repos::create(svc, who, n).await?;
                summary.created.push(r.name.clone());
                r
            }
        };
        targets.insert(src, r);
    }
    for (src, r) in &targets {
        summary.repos.insert(
            r.name.clone(),
            RepoCounts {
                from: src.clone(),
                kind: r.kind.as_str().into(),
                ..Default::default()
            },
        );
    }

    let mut pending: HashMap<String, Vec<usize>> = HashMap::new();
    let mut total = 0;
    for (i, f) in manifest.files.iter().enumerate() {
        let Some(r) = targets.get(&f.repo) else {
            continue;
        };
        total += 1;
        if r.kind == RepoKind::Hosted && r.format.regenerated(&f.path) {
            summary.add(&r.name, &f.path, Outcome::Regenerated);
            continue;
        }
        let here = svc.db.get_asset(r.id, &f.path).await?;
        if here.is_some_and(|a| a.blob_sha256 == f.sha256) {
            summary.add(&r.name, &f.path, Outcome::Unchanged);
        } else {
            pending.entry(f.sha256.clone()).or_default().push(i);
        }
    }
    summary.files = total;
    Ok(Prepared {
        manifest,
        parts,
        targets,
        pending,
        total,
        summary,
    })
}

/// Just enough of a part's manifest to tell which bundle it belongs to.
#[derive(Deserialize)]
struct PartHead {
    id: String,
    part: u32,
}

/// Stores the pending files. Runs on a blocking thread; stops between blobs
/// when cancelled. Call [`finish`] afterwards, also after a cancel.
pub fn run(rt: &tokio::runtime::Handle, svc: &Service, prep: &mut Prepared, p: &dyn Progress) {
    p.progress(prep.summary.processed(), prep.total);
    let parts = prep.parts.clone();
    for (i, path) in parts.iter().enumerate() {
        if p.cancelled() {
            return;
        }
        if let Err(e) = read_part(rt, svc, prep, path, i as u32 + 1, p) {
            // What this part still owed is reported as missing below.
            tracing::warn!(part = %path.display(), err = %e, "bundle part");
            let msg = format!("{}: {e}", path.display());
            if prep.summary.errors.len() < MAX_ERRORS {
                prep.summary.errors.push(msg);
            }
        }
    }
    if p.cancelled() {
        return;
    }
    let left: Vec<usize> = prep.pending.drain().flat_map(|(_, v)| v).collect();
    for i in left {
        let f = &prep.manifest.files[i];
        let repo = prep.targets[&f.repo].name.clone();
        let msg = format!("content not found in part {}", f.part);
        prep.summary.add(&repo, &f.path, Outcome::Failed(msg));
    }
    p.progress(prep.summary.processed(), prep.total);
}

fn read_part(
    rt: &tokio::runtime::Handle,
    svc: &Service,
    prep: &mut Prepared,
    path: &Path,
    part: u32,
    p: &dyn Progress,
) -> anyhow::Result<()> {
    let mut ar = tar::Archive::new(std::io::BufReader::with_capacity(
        1 << 20,
        std::fs::File::open(path)?,
    ));
    let mut entries = ar.entries()?;
    let first = entries
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty part"))??;
    anyhow::ensure!(
        first.path()?.as_os_str() == MANIFEST_NAME,
        "not a Goatgan bundle part"
    );
    let head: PartHead = serde_json::from_reader(first)?;
    anyhow::ensure!(
        head.id == prep.manifest.id && head.part == part,
        "this file is not part {part} of bundle {}",
        prep.manifest.id
    );
    for entry in entries {
        if p.cancelled() {
            return Ok(());
        }
        let mut entry = entry?;
        let name = entry.path()?.to_string_lossy().into_owned();
        let Some(sha) = name.strip_prefix(BLOB_DIR) else {
            continue;
        };
        let Some(refs) = prep.pending.remove(sha) else {
            continue; // nothing new needs it
        };
        let size = prep.manifest.files[refs[0]].size;
        let spooled = svc.spool_sync(&mut entry);
        let checked = match spooled {
            Ok(s) if s.sha256() == sha && s.size() == size => Ok(s),
            Ok(_) => Err("content does not match its sha256 (damaged bundle?)".to_string()),
            Err(e) => Err(format!("reading the bundle: {e}")),
        };
        match checked {
            Ok(s) => store_all(rt, svc, prep, &refs, s),
            Err(msg) => {
                for &i in &refs {
                    let f = &prep.manifest.files[i];
                    let repo = prep.targets[&f.repo].name.clone();
                    prep.summary
                        .add(&repo, &f.path, Outcome::Failed(msg.clone()));
                }
            }
        }
        p.progress(prep.summary.processed(), prep.total);
    }
    Ok(())
}

/// Stores one verified content under every path that uses it.
fn store_all(
    rt: &tokio::runtime::Handle,
    svc: &Service,
    prep: &mut Prepared,
    refs: &[usize],
    s: Spooled,
) {
    let mut bodies = Vec::with_capacity(refs.len());
    for _ in 1..refs.len() {
        bodies.push(
            s.reopen()
                .map_err(anyhow::Error::from)
                .and_then(|mut f| svc.spool_sync(&mut f)),
        );
    }
    bodies.push(Ok(s));
    for (&i, body) in refs.iter().zip(bodies) {
        let f = &prep.manifest.files[i];
        let r = prep.targets[&f.repo].clone();
        let outcome = match body {
            Err(e) => Outcome::Failed(e.to_string()),
            Ok(body) => {
                let res = match r.kind {
                    RepoKind::Proxy => {
                        rt.block_on(svc.put_cached(&r, &f.path, body, &f.etag, &f.last_modified))
                    }
                    _ => rt.block_on(svc.put_spooled(&r, &f.path, body, "import")),
                };
                match res {
                    Ok(()) => Outcome::Imported,
                    Err(Error::RedeployDenied) => Outcome::Denied,
                    Err(Error::Internal(e)) => {
                        tracing::error!(repo = %r.name, path = %f.path, err = %e, "bundle import");
                        Outcome::Failed("internal error".into())
                    }
                    Err(e) => Outcome::Failed(e.to_string()),
                }
            }
        };
        let path = f.path.clone();
        prep.summary.add(&r.name, &path, outcome);
    }
}

/// Rebuilds format metadata (maven-metadata.xml, ...) in hosted targets for
/// what was stored, and tells consoles the repositories changed.
pub async fn finish(svc: &Service, prep: &mut Prepared) {
    let mut done = Vec::new();
    for r in prep.targets.values() {
        if done.contains(&r.id) {
            continue;
        }
        done.push(r.id);
        if let Some(paths) = prep.summary.paths.get(&r.name) {
            if let Err(e) = svc.after_bulk(r, paths).await {
                tracing::error!(repo = %r.name, err = %e, "format hooks after bundle import");
                if prep.summary.errors.len() < MAX_ERRORS {
                    prep.summary
                        .errors
                        .push(format!("{}: rebuilding metadata failed", r.name));
                }
            }
        }
        crate::ops::repos::publish_upsert(svc, r).await;
    }
}
