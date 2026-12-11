//! Work that runs as a job: cache invalidation and imports.

use goatgan_formats::npm::{semver, tarball};
use tokio_util::io::ReaderStream;

use crate::auth::Principal;
use crate::service::Incoming;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;

use super::repo_active::require_active;
use super::repos::{get, publish_upsert};
use super::{bad, conflict, not_found, OpResult};
use crate::config::RepoKind;
use crate::importer::{self, Source, Stored};
use crate::jobs::{Handle, Job};
use crate::service::{Error, Repo, Service};

const EXPIRE_BATCH: i64 = 500;

/// Marks a proxy's cached files under `prefix` as expired, so the next
/// request revalidates them upstream. Blobs stay.
pub async fn cache_invalidate(
    svc: &Arc<Service>,
    who: &str,
    repo: &str,
    prefix: &str,
) -> OpResult<u64> {
    let r = get(svc, repo)?;
    if r.kind != RepoKind::Proxy {
        return Err(bad("only proxy repositories have a cache"));
    }
    require_active(&r)?;
    let prefix = prefix.trim().trim_start_matches('/').to_string();
    let total = svc.db.count_assets(r.id, &prefix).await? as u64;
    if total == 0 {
        return Err(not_found(format!("nothing cached under {prefix:?}")));
    }
    svc.audit(who, "cache.invalidate", &format!("{repo}/{prefix}"))
        .await;
    let h = svc
        .jobs
        .start("cache.invalidate", repo, &prefix, who, total);
    let id = h.id;
    let svc = svc.clone();
    tokio::spawn(async move {
        let mut done = 0;
        let mut after = 0;
        let outcome = loop {
            if h.cancelled() {
                break Ok(());
            }
            match svc.expire_batch(&r, &prefix, after, EXPIRE_BATCH).await {
                Ok((n, Some(last))) => {
                    done += n;
                    after = last;
                    h.progress(done, total);
                }
                Ok((_, None)) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        match outcome {
            Ok(()) => h.finish(done, Ok(json!({ "expired": done }))),
            Err(e) => {
                tracing::error!(repo = %r.name, err = %e, "cache invalidation");
                h.finish(done, Err("internal error".into()));
            }
        }
    });
    Ok(id)
}

/// Imports a folder on the server into a hosted repository.
pub async fn import_dir(
    svc: &Arc<Service>,
    who: &str,
    repo: &str,
    dir: &str,
    strip: usize,
) -> OpResult<u64> {
    let r = hosted(svc, repo)?;
    let path = PathBuf::from(dir.trim());
    if !path.is_absolute() {
        return Err(bad("dir must be an absolute folder on the server"));
    }
    match tokio::fs::metadata(&path).await {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(bad(format!("{} is not a folder", path.display()))),
        Err(_) => return Err(not_found(format!("no folder {}", path.display()))),
    }
    svc.audit(who, "import.dir", &format!("{repo}: {}", path.display()))
        .await;
    let detail = path.display().to_string();
    Ok(start_import(
        svc,
        who,
        r,
        "import.dir",
        &detail,
        Source::Dir(path),
        strip,
        None,
    ))
}

pub(super) fn hosted(svc: &Service, repo: &str) -> OpResult<Arc<Repo>> {
    let r = get(svc, repo)?;
    if r.kind != RepoKind::Hosted {
        return Err(bad("only hosted repositories accept imports"));
    }
    require_active(&r)?;
    Ok(r)
}

/// Runs an import as a job on a blocking thread. `cleanup` is removed when
/// the job ends (an uploaded archive).
#[allow(clippy::too_many_arguments)]
pub(super) fn start_import(
    svc: &Arc<Service>,
    who: &str,
    r: Arc<Repo>,
    name: &str,
    detail: &str,
    src: Source,
    strip: usize,
    cleanup: Option<tempfile::TempPath>,
) -> u64 {
    let h = svc.jobs.start(name, &r.name, detail, who, 0);
    let id = h.id;
    let svc = svc.clone();
    let rt = tokio::runtime::Handle::current();
    tokio::spawn(async move {
        let run = {
            let (svc, r) = (svc.clone(), r.clone());
            tokio::task::spawn_blocking(move || {
                let res = import_blocking(&rt, &svc, &r, &src, strip, &h);
                (res, h)
            })
        };
        let (res, h) = match run.await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(err = %e, "import task panicked");
                return;
            }
        };
        drop(cleanup);
        match res {
            Ok(sum) => {
                // Metadata for what made it in, even when cancelled midway.
                if let Err(e) = svc.after_bulk(&r, &sum.paths).await {
                    tracing::error!(repo = %r.name, err = %e, "format hooks after import");
                }
                publish_upsert(&svc, &r).await;
                let done = sum.processed();
                h.finish(done, Ok(serde_json::to_value(&sum).unwrap_or_default()));
            }
            Err(e) => h.finish(0, Err(e.to_string())),
        }
    });
    id
}

fn import_blocking(
    rt: &tokio::runtime::Handle,
    svc: &Service,
    r: &Arc<Repo>,
    src: &Source,
    strip: usize,
    h: &Handle,
) -> std::io::Result<importer::Summary> {
    let total = importer::count(src)?;
    h.progress(0, total);
    let mut sink = |p: &str, body: &mut dyn std::io::Read| -> Stored {
        let spooled = match svc.spool_sync(body) {
            Ok(s) => s,
            Err(e) => return Stored::Failed(e.to_string()),
        };
        match rt.block_on(svc.put_spooled(r, p, spooled, "import")) {
            Ok(()) => Stored::Imported,
            Err(Error::RedeployDenied) => Stored::Skipped,
            Err(Error::Internal(e)) => {
                tracing::error!(repo = %r.name, path = p, err = %e, "import");
                Stored::Failed("internal error".into())
            }
            Err(e) => Stored::Failed(e.to_string()),
        }
    };
    let mut tick = |s: &importer::Summary| {
        h.progress(s.processed(), total);
        !h.cancelled()
    };
    importer::run(src, strip, &mut sink, &mut tick)
}

/// Imports an archive received by `POST /api/admin/uploads`. The upload is
/// used up, whatever the outcome.
pub async fn import_archive(
    svc: &Arc<Service>,
    who: &str,
    repo: &str,
    upload_id: &str,
    strip: usize,
) -> OpResult<u64> {
    let r = hosted(svc, repo)?;
    let up = svc
        .uploads
        .take(upload_id.trim())
        .ok_or_else(|| not_found("no such upload (it may have expired or been imported)"))?;
    let Some(kind) = up.kind else {
        svc.uploads.restore(upload_id.trim(), up);
        return Err(bad("the upload is neither a zip nor a tar.gz archive"));
    };
    let detail = if up.name.is_empty() {
        format!("{} upload", kind.as_str())
    } else {
        up.name.clone()
    };
    svc.audit(who, "import.archive", &format!("{repo}: {detail}"))
        .await;
    let src = Source::Archive(up.path.to_path_buf(), kind);
    Ok(start_import(
        svc,
        who,
        r,
        "import.archive",
        &detail,
        src,
        strip,
        Some(up.path),
    ))
}

/// How [`register`] places an uploaded file.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(tag = "as", rename_all = "lowercase")]
pub enum Placement {
    /// Publish an npm package tarball.
    Npm,
    /// Place by Maven coordinates.
    Maven {
        #[serde(flatten)]
        coords: MavenCoords,
    },
    /// Store at a path in the repository.
    Path { path: String },
    /// Store a skill package (zip or tar.gz with a `SKILL.md`) as
    /// `<name>/<version>/<name>-<version>.<zip|tar.gz>`. `version` is needed
    /// when `SKILL.md` names none, and must match it when it does.
    Skill {
        #[serde(default)]
        version: Option<String>,
    },
    /// Store a Python wheel or source distribution as `twine upload` does.
    /// The upload must keep its file name, which names the project and version.
    Pypi,
    /// Store a Go module zip (every file below `<module>@<version>/`) with
    /// the `.mod` and `.info` the server writes for it.
    Go,
    /// Store a Helm chart archive as `charts/<name>-<version>.tgz` and add it
    /// to `index.yaml`.
    Helm,
    /// Store an MCP `server.json` as `servers/<name>/<version>/server.json`
    /// and add it to the catalog.
    Mcp,
}

async fn place_mcp(
    svc: &Arc<Service>,
    who: &str,
    r: &Arc<Repo>,
    file: &std::path::Path,
) -> OpResult<Vec<String>> {
    if r.format.name() != "mcp-registry" {
        return Err(bad(
            "MCP server descriptions go to mcp-registry repositories",
        ));
    }
    match svc.mcp_publish(r, file).await? {
        Ok(p) => {
            svc.audit(who, "asset.put", &format!("{}/{}", r.name, p.path))
                .await;
            publish_upsert(svc, r).await;
            Ok(vec![
                p.path,
                goatgan_formats::mcp_registry::CATALOG.to_string(),
            ])
        }
        Err((409, msg)) => Err(conflict(msg)),
        Err((_, msg)) => Err(bad(msg)),
    }
}

async fn place_helm(
    svc: &Arc<Service>,
    who: &str,
    r: &Arc<Repo>,
    file: &std::path::Path,
) -> OpResult<Vec<String>> {
    if r.format.name() != "helm" {
        return Err(bad("Helm charts go to helm repositories"));
    }
    match svc.helm_publish(r, file).await? {
        Ok(p) => {
            svc.audit(who, "asset.put", &format!("{}/{}", r.name, p.path))
                .await;
            publish_upsert(svc, r).await;
            Ok(vec![p.path, goatgan_formats::helm::INDEX.to_string()])
        }
        Err((409, msg)) => Err(conflict(msg)),
        Err((_, msg)) => Err(bad(msg)),
    }
}

async fn place_go(
    svc: &Arc<Service>,
    who: &str,
    r: &Arc<Repo>,
    file: &std::path::Path,
) -> OpResult<Vec<String>> {
    if r.format.name() != "go" {
        return Err(bad("Go modules go to go repositories"));
    }
    match svc.go_publish(r, file).await? {
        Ok(p) => {
            let first = p.paths.first().cloned().unwrap_or_default();
            svc.audit(who, "asset.put", &format!("{}/{first}", r.name))
                .await;
            publish_upsert(svc, r).await;
            Ok(p.paths)
        }
        Err((409, msg)) => Err(conflict(msg)),
        Err((_, msg)) => Err(bad(msg)),
    }
}

async fn place_pypi(
    svc: &Arc<Service>,
    who: &str,
    r: &Arc<Repo>,
    file: &std::path::Path,
    filename: &str,
) -> OpResult<Vec<String>> {
    if r.format.name() != "pypi" {
        return Err(bad("Python packages go to pypi repositories"));
    }
    match svc.pypi_publish(r, file, filename).await? {
        Ok(p) => {
            let first = p.paths.first().cloned().unwrap_or_default();
            svc.audit(who, "asset.put", &format!("{}/{first}", r.name))
                .await;
            publish_upsert(svc, r).await;
            Ok(p.paths)
        }
        Err((409, msg)) => Err(conflict(msg)),
        Err((_, msg)) => Err(bad(msg)),
    }
}

async fn place_skill(
    svc: &Arc<Service>,
    who: &str,
    r: &Arc<Repo>,
    file: &std::path::Path,
    version: Option<String>,
) -> OpResult<Vec<String>> {
    use goatgan_formats::skill;
    if r.format.name() != crate::skill_mcp::FORMAT {
        return Err(bad("skill packages go to skill repositories"));
    }
    let f = file.to_path_buf();
    let (pkg, packing) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let mut head = [0u8; 4];
        let n = std::io::Read::read(
            &mut std::fs::File::open(&f).map_err(|e| e.to_string())?,
            &mut head,
        )
        .map_err(|e| e.to_string())?;
        let packing = skill::Packing::sniff(&head[..n]).ok_or("not a zip or tar.gz file")?;
        Ok((skill::read_package_file(&f)?, packing))
    })
    .await
    .map_err(anyhow::Error::from)?
    .map_err(bad)?;
    let given = version
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let version = match (pkg.version.as_deref(), given) {
        (Some(a), Some(b)) if a != b => {
            return Err(bad(format!("SKILL.md says version {a:?}, not {b:?}")))
        }
        (Some(a), _) => a.to_string(),
        (None, Some(b)) => b,
        (None, None) => return Err(bad("SKILL.md names no version: give one")),
    };
    if !skill::valid_version(&version) {
        return Err(bad(format!(
            "version {version:?} is not a semantic version such as 1.0.0"
        )));
    }
    let path = skill::package_path(&pkg.name, &version, packing);
    let body = ReaderStream::new(
        tokio::fs::File::open(file)
            .await
            .map_err(anyhow::Error::from)?,
    );
    svc.put(r, &path, body, "upload").await?;
    svc.audit(who, "asset.put", &format!("{}/{path}", r.name))
        .await;
    publish_upsert(svc, r).await;
    Ok(vec![path])
}

/// Registers one uploaded file into a hosted repository and returns what was
/// stored. The upload is used up only when this succeeds.
pub async fn register(
    svc: &Arc<Service>,
    user: &Principal,
    repo: &str,
    upload_id: &str,
    placement: Placement,
) -> OpResult<Vec<String>> {
    let r = hosted(svc, repo)?;
    let id = upload_id.trim();
    let up = svc
        .uploads
        .take(id)
        .ok_or_else(|| not_found("no such upload (it may have expired or been used)"))?;
    let done = place(svc, user, &r, &up.path, &up.name, placement).await;
    if done.is_err() {
        svc.uploads.restore(id, up);
    }
    done
}

async fn place(
    svc: &Arc<Service>,
    user: &Principal,
    r: &Arc<Repo>,
    file: &std::path::Path,
    filename: &str,
    placement: Placement,
) -> OpResult<Vec<String>> {
    let who = user.username.as_str();
    let open = || async {
        let f = tokio::fs::File::open(file)
            .await
            .map_err(anyhow::Error::from)?;
        Ok::<_, Error>(ReaderStream::new(f))
    };
    match placement {
        Placement::Npm => publish_npm(svc, user, r, file).await,
        Placement::Maven { coords } => upload_maven(svc, who, &r.name, coords, open().await?).await,
        Placement::Skill { version } => place_skill(svc, who, r, file, version).await,
        Placement::Pypi => place_pypi(svc, who, r, file, filename).await,
        Placement::Go => place_go(svc, who, r, file).await,
        Placement::Helm => place_helm(svc, who, r, file).await,
        Placement::Mcp => place_mcp(svc, who, r, file).await,
        Placement::Path { path } => {
            let path = path.trim().trim_start_matches('/').to_string();
            if path.is_empty() || path.split('/').any(|p| matches!(p, "" | "." | "..")) {
                return Err(bad("invalid path"));
            }
            svc.put(r, &path, open().await?, "upload").await?;
            svc.audit(who, "asset.put", &format!("{}/{path}", r.name))
                .await;
            publish_upsert(svc, r).await;
            Ok(vec![path])
        }
    }
}

/// Publishes a package tarball the way `npm publish` does.
async fn publish_npm(
    svc: &Arc<Service>,
    user: &Principal,
    r: &Arc<Repo>,
    file: &std::path::Path,
) -> OpResult<Vec<String>> {
    if r.format.name() != "npm" {
        return Err(bad("not an npm repository"));
    }
    let source = file.to_path_buf();
    let manifest = tokio::task::spawn_blocking(move || tarball::manifest(&source))
        .await
        .map_err(anyhow::Error::from)?
        .ok_or_else(|| bad("not an npm package tarball"))?;
    // `latest` moves only forward, and never to a prerelease.
    let current = match svc
        .get(r, &format!("{}/packument.json", manifest.name))
        .await
    {
        Ok(found) => serde_json::from_slice::<serde_json::Value>(&found.into_bytes().await?)
            .ok()
            .and_then(|d| d["dist-tags"]["latest"].as_str().map(String::from)),
        Err(Error::NotFound) => None,
        Err(e) => return Err(e.into()),
    };
    let latest = !semver::is_prerelease(&manifest.version)
        && current.is_none_or(|c| semver::compare(&manifest.version, &c).is_gt());

    let doc = tempfile::NamedTempFile::new_in(svc.spool_dir()).map_err(anyhow::Error::from)?;
    let (name, version) = (manifest.name.clone(), manifest.version.clone());
    let (source, mut out) = (
        file.to_path_buf(),
        doc.reopen().map_err(anyhow::Error::from)?,
    );
    tokio::task::spawn_blocking(move || {
        tarball::publish_document(&manifest, &source, latest, &mut out)
    })
    .await
    .map_err(anyhow::Error::from)?
    .map_err(anyhow::Error::from)?;
    let body = tokio::fs::File::open(doc.path())
        .await
        .map_err(anyhow::Error::from)?;
    let incoming = Incoming {
        method: "PUT",
        path: &name,
        query: "",
        headers: Vec::new(),
        base_url: "",
        username: &user.username,
        user: Some(user),
    };
    let answer = svc
        .intercept(r, &incoming, ReaderStream::new(body))
        .await?
        .map(|(resp, _)| resp);
    match answer {
        Some(resp) if resp.status < 300 => {}
        Some(resp) => {
            let why = serde_json::from_slice::<serde_json::Value>(&resp.body)
                .ok()
                .and_then(|v| v["error"].as_str().map(String::from))
                .unwrap_or_else(|| format!("publish failed ({})", resp.status));
            return Err(bad(why));
        }
        None => return Err(bad("not an npm repository")),
    }
    svc.audit(
        &user.username,
        "asset.put",
        &format!("{}/{name}@{version}", r.name),
    )
    .await;
    publish_upsert(svc, r).await;
    Ok(vec![format!("{name}@{version}")])
}

/// Most paths one [`prefetch`] takes.
pub const PREFETCH_MAX: usize = 1000;

/// Has a proxy fetch `paths` from its upstream into the cache, as a
/// `cache.prefetch` job. Its result lists what was fetched, what the upstream
/// does not have, and what failed.
pub async fn prefetch(
    svc: &Arc<Service>,
    who: &str,
    repo: &str,
    paths: Vec<String>,
) -> OpResult<u64> {
    let r = get(svc, repo)?;
    if r.kind != RepoKind::Proxy {
        return Err(bad("only proxy repositories fetch from an upstream"));
    }
    require_active(&r)?;
    if svc.net.offline() {
        return Err(super::OpError::new(
            super::Code::Unavailable,
            "the server is offline; nothing can be fetched",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let mut list = Vec::new();
    for p in paths {
        let p = p.trim().trim_start_matches('/').to_string();
        if !crate::service::valid_path(&p) {
            return Err(bad(format!("invalid path {p:?}")));
        }
        if seen.insert(p.clone()) {
            list.push(p);
        }
    }
    if list.is_empty() {
        return Err(bad("give at least one path"));
    }
    if list.len() > PREFETCH_MAX {
        return Err(bad(format!("at most {PREFETCH_MAX} paths at a time")));
    }
    let total = list.len() as u64;
    svc.audit(who, "cache.prefetch", &format!("{repo}: {total} paths"))
        .await;
    let h = svc.jobs.start("cache.prefetch", repo, "", who, total);
    let id = h.id;
    let svc = svc.clone();
    tokio::spawn(async move {
        let mut done = 0;
        let (mut fetched, mut missing, mut failed) = (0u64, Vec::new(), Vec::new());
        for p in list {
            if h.cancelled() {
                break;
            }
            // A proxy stores the file before serving it, so the body can go.
            match svc.get(&r, &p).await {
                Ok(_) => fetched += 1,
                Err(Error::NotFound) => missing.push(p),
                Err(e) => failed.push(json!({ "path": p, "error": e.to_string() })),
            }
            done += 1;
            h.progress(done, total);
        }
        publish_upsert(&svc, &r).await;
        h.finish(
            done,
            Ok(json!({ "fetched": fetched, "missing": missing, "failed": failed })),
        );
    });
    Ok(id)
}

/// Maven coordinates for [`upload_maven`].
#[derive(Debug, Default, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct MavenCoords {
    pub group_id: String,
    pub artifact_id: String,
    pub version: String,
    #[serde(default)]
    pub packaging: String,
    #[serde(default)]
    pub classifier: String,
    /// Also store a minimal pom when the version has none.
    #[serde(default)]
    pub generate_pom: bool,
}

/// `^[A-Za-z0-9_][A-Za-z0-9_.-]*$`.
fn coord_ok(s: &str) -> bool {
    let mut c = s.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_alphanumeric() || f == '_')
        && c.all(|x| x.is_ascii_alphanumeric() || matches!(x, '_' | '.' | '-'))
}

/// `^[A-Za-z0-9][A-Za-z0-9.]*$`.
fn packaging_ok(s: &str) -> bool {
    let mut c = s.chars();
    c.next().is_some_and(|f| f.is_ascii_alphanumeric())
        && c.all(|x| x.is_ascii_alphanumeric() || x == '.')
}

/// Places one file by Maven coordinates and, when
/// asked, a minimal pom if the version has none. Returns the stored paths.
pub async fn upload_maven<S, E>(
    svc: &Service,
    who: &str,
    repo: &str,
    mut c: MavenCoords,
    body: S,
) -> OpResult<Vec<String>>
where
    S: futures::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
    E: Into<anyhow::Error>,
{
    let r = hosted(svc, repo)?;
    if r.format.name() != "maven2" {
        return Err(bad("not a maven2 repository"));
    }
    if c.packaging.is_empty() {
        c.packaging = "jar".into();
    }
    for (name, v) in [
        ("groupId", &c.group_id),
        ("artifactId", &c.artifact_id),
        ("version", &c.version),
    ] {
        if !coord_ok(v) {
            return Err(bad(format!("invalid {name}")));
        }
    }
    if !packaging_ok(&c.packaging) || (!c.classifier.is_empty() && !coord_ok(&c.classifier)) {
        return Err(bad("invalid packaging or classifier"));
    }
    let dir = format!(
        "{}/{}/{}/",
        c.group_id.replace('.', "/"),
        c.artifact_id,
        c.version
    );
    let base = format!("{}-{}", c.artifact_id, c.version);
    let file = if c.classifier.is_empty() {
        base.clone()
    } else {
        format!("{base}-{}", c.classifier)
    };
    let main = format!("{dir}{file}.{}", c.packaging);
    svc.put(&r, &main, body, "upload").await?;
    svc.audit(who, "asset.put", &format!("{repo}/{main}")).await;
    let mut stored = vec![main];

    let pom_path = format!("{dir}{base}.pom");
    if c.generate_pom
        && c.packaging != "pom"
        && c.classifier.is_empty()
        && svc.db.get_asset(r.id, &pom_path).await?.is_none()
    {
        let pom = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>{}</groupId>
  <artifactId>{}</artifactId>
  <version>{}</version>
  <packaging>{}</packaging>
  <description>Uploaded via the Goatgan Repo console</description>
</project>
"#,
            c.group_id, c.artifact_id, c.version, c.packaging
        );
        let body = futures::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(pom))]);
        match svc.put(&r, &pom_path, body, "upload").await {
            Ok(()) => {
                svc.audit(who, "asset.put", &format!("{repo}/{pom_path}"))
                    .await;
                stored.push(pom_path);
            }
            Err(Error::RedeployDenied) => {} // a pom arrived meanwhile; keep it
            Err(e) => return Err(e.into()),
        }
    }
    publish_upsert(svc, &r).await;
    Ok(stored)
}

/// Stops a running job (audit `job.cancel`).
pub async fn cancel_job(svc: &Service, who: &str, id: u64) -> OpResult<Job> {
    let (job, stopped) = svc
        .jobs
        .cancel(id)
        .ok_or_else(|| not_found(format!("no job {id}")))?;
    if stopped {
        svc.audit(who, "job.cancel", &format!("{} {}", job.name, job.repo))
            .await;
    }
    Ok(job)
}
