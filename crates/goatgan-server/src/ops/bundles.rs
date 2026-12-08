//! Bundle export and import as jobs, and the bundle folder on the server
//! (`<data>/bundles`): list, download, upload, delete.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

use super::{bad, conflict, not_found, OpError, OpResult};
use crate::bundle::export::{self, ExportOptions};
use crate::bundle::import::{self, ImportOptions};
use crate::bundle::{parse_size, valid_file_name};
use crate::db::now_unix;
use crate::service::Service;

/// Download path of a bundle file, below the server's base URL.
pub fn download_path(file: &str) -> String {
    format!("/api/admin/bundles/{file}")
}

/// `bundle.export` arguments (console and REST). `since` and `splitSize`
/// take a number or a string (`"7d"`, `"2026-11-01"`, `"4G"`).
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExportArgs {
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub prefix: String,
    pub since: Option<Value>,
    pub split_size: Option<Value>,
    pub name: Option<String>,
}

impl ExportArgs {
    pub fn options(self, now: i64) -> OpResult<ExportOptions> {
        let since = super::audit::time_arg(self.since, now, "since")?;
        let split_size = match self.split_size {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => Some(
                n.as_u64()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| bad("invalid splitSize"))?,
            ),
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => Some(parse_size(&s).map_err(bad)?),
            Some(_) => return Err(bad("splitSize must be a number or a string")),
        };
        Ok(ExportOptions {
            repos: self.repos,
            prefix: self.prefix,
            since,
            split_size,
            name: self.name,
        })
    }
}

/// `bundle.import` arguments: a bundle in the server's bundle folder
/// (`file`) or anywhere on the server (`path`, absolute).
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImportArgs {
    pub file: Option<String>,
    pub path: Option<String>,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub map: BTreeMap<String, String>,
    #[serde(default)]
    pub create: bool,
}

pub fn bundle_dir(svc: &Service) -> OpResult<PathBuf> {
    let site = svc
        .site()
        .ok_or_else(|| OpError::new(super::Code::Unavailable, "no data directory configured"))?;
    Ok(crate::bundle::dir(&site.data_dir))
}

/// A file in the bundle folder, by name.
pub fn bundle_file(svc: &Service, file: &str) -> OpResult<PathBuf> {
    if !valid_file_name(file) {
        return Err(bad(
            "invalid bundle file name (letters, digits, '.', '_', '-'; ends in .tar)",
        ));
    }
    Ok(bundle_dir(svc)?.join(file))
}

fn url(svc: &Service, file: &str) -> String {
    format!("{}{}", svc.endpoint.base_url(), download_path(file))
}

/// Marks a part as uploaded: an import removes such a part once it is used.
/// The name does not end in `.tar`, so it is never listed or served.
fn upload_mark(part: &Path) -> PathBuf {
    let mut p = part.as_os_str().to_owned();
    p.push(".uploaded");
    p.into()
}

/// Removes the uploaded parts among `parts` and returns their names.
async fn remove_uploaded(svc: &Service, who: &str, parts: &[PathBuf]) -> Vec<String> {
    let mut removed = Vec::new();
    for part in parts {
        let mark = upload_mark(part);
        if !mark.is_file() {
            continue;
        }
        if let Err(e) = tokio::fs::remove_file(part).await {
            tracing::warn!(part = %part.display(), err = %e, "removing an uploaded bundle part");
            continue;
        }
        let _ = tokio::fs::remove_file(mark).await;
        let name = part.file_name().unwrap_or_default().to_string_lossy();
        svc.audit(who, "bundle.delete", &name).await;
        removed.push(name.into_owned());
    }
    removed
}

/// Starts writing a bundle into the bundle folder. The job's result lists
/// the part files with their download URLs.
pub async fn export(svc: &Arc<Service>, who: &str, args: ExportArgs) -> OpResult<u64> {
    let now = now_unix();
    let opts = args.options(now)?;
    let out = bundle_dir(svc)?;
    let source = svc.endpoint.base_url();
    let plan = export::plan(svc, opts, &source, &out, now).await?;
    for file in plan.part_files() {
        // A mark left by a file removed by hand must not claim this export.
        let _ = tokio::fs::remove_file(upload_mark(&out.join(file))).await;
    }
    let detail = plan.part_files().join(", ");
    svc.audit(
        who,
        "bundle.export",
        &format!("{}: {}", plan.base(), plan.repos().join(", ")),
    )
    .await;
    let h = svc.jobs.start(
        "bundle.export",
        &plan.repos().join(","),
        &detail,
        who,
        plan.files(),
    );
    let id = h.id;
    let svc = svc.clone();
    let rt = tokio::runtime::Handle::current();
    tokio::spawn(async move {
        let run = tokio::task::spawn_blocking(move || {
            let res = export::write(&rt, &plan, &out, &h);
            (res, h, svc, plan)
        });
        let Ok((res, h, svc, plan)) = run.await else {
            tracing::error!("bundle export task panicked");
            return;
        };
        match res {
            Ok(Some(mut r)) => {
                for p in &mut r.parts {
                    p.url = Some(url(&svc, &p.file));
                }
                h.finish(r.files, Ok(serde_json::to_value(&r).unwrap_or_default()));
            }
            Ok(None) => h.finish(0, Ok(json!({ "name": plan.base() }))),
            Err(e) => {
                tracing::error!(err = %format!("{e:#}"), "bundle export");
                h.finish(0, Err(format!("{e:#}")));
            }
        }
    });
    Ok(id)
}

/// Starts importing a bundle. Repository checks happen before the job
/// starts, so a bad mapping is answered at once.
pub async fn import(svc: &Arc<Service>, who: &str, args: ImportArgs) -> OpResult<u64> {
    let path = match (args.file.as_deref(), args.path.as_deref()) {
        (Some(f), None) => bundle_file(svc, f.trim())?,
        (None, Some(p)) => {
            let p = PathBuf::from(p.trim());
            if !p.is_absolute() {
                return Err(bad("path must be an absolute file on the server"));
            }
            p
        }
        _ => return Err(bad("give either file or path")),
    };
    if !path.is_file() {
        return Err(not_found(format!("no bundle file {}", path.display())));
    }
    let opts = ImportOptions {
        repos: args.repos,
        map: args.map,
        create: args.create,
    };
    let mut prep = import::prepare(svc, who, &path, opts).await?;
    let m = prep.manifest();
    let repos: Vec<String> = prep.summary.repos.keys().cloned().collect();
    svc.audit(
        who,
        "bundle.import",
        &format!(
            "{} from {} → {}",
            path.display(),
            m.source.server,
            repos.join(", ")
        ),
    )
    .await;
    let detail = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let h = svc.jobs.start(
        "bundle.import",
        &repos.join(","),
        &detail,
        who,
        prep.total(),
    );
    let id = h.id;
    let svc = svc.clone();
    let rt = tokio::runtime::Handle::current();
    let who = who.to_string();
    tokio::spawn(async move {
        let run = tokio::task::spawn_blocking(move || {
            import::run(&rt, &svc, &mut prep, &h);
            (prep, h, svc)
        });
        let Ok((mut prep, h, svc)) = run.await else {
            tracing::error!("bundle import task panicked");
            return;
        };
        import::finish(&svc, &mut prep).await;
        if let Some(parts) = prep.used_up().filter(|_| !h.cancelled()) {
            prep.summary.removed = remove_uploaded(&svc, &who, parts).await;
        }
        let done = prep.summary.processed();
        h.finish(
            done,
            Ok(serde_json::to_value(&prep.summary).unwrap_or_default()),
        );
    });
    Ok(id)
}

/// Bundle files in the bundle folder, newest first.
pub async fn list(svc: &Service) -> OpResult<Vec<Value>> {
    let dir = bundle_dir(svc)?;
    let mut out = Vec::new();
    let mut rd = match tokio::fs::read_dir(&dir).await {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(anyhow::Error::from(e).into()),
    };
    while let Some(e) = rd.next_entry().await.map_err(anyhow::Error::from)? {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(meta) = e.metadata().await else {
            continue;
        };
        if !meta.is_file() || !valid_file_name(&name) {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        out.push(json!({
            "file": name, "size": meta.len(), "modifiedAt": modified, "url": url(svc, &name),
        }));
    }
    out.sort_by(|a, b| {
        (b["modifiedAt"].as_i64(), a["file"].as_str())
            .cmp(&(a["modifiedAt"].as_i64(), b["file"].as_str()))
    });
    Ok(out)
}

pub async fn delete(svc: &Service, who: &str, file: &str) -> OpResult<()> {
    let path = bundle_file(svc, file)?;
    match tokio::fs::remove_file(&path).await {
        Ok(()) => {
            let _ = tokio::fs::remove_file(upload_mark(&path)).await;
            svc.audit(who, "bundle.delete", file).await;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(not_found(format!("no bundle file {file}")))
        }
        Err(e) => Err(anyhow::Error::from(e).into()),
    }
}

/// Receives a bundle part into the bundle folder (for `bundle.import` with
/// `file`). An existing file of the same name is not replaced.
pub async fn receive<S, E>(svc: &Service, who: &str, file: &str, mut body: S) -> OpResult<u64>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Into<anyhow::Error>,
{
    let path = bundle_file(svc, file)?;
    if path.exists() {
        return Err(conflict(format!("bundle file {file} already exists")));
    }
    let dir = bundle_dir(svc)?;
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(anyhow::Error::from)?;
    let tmp = tempfile::Builder::new()
        .prefix(".upload-")
        .tempfile_in(&dir)
        .map_err(anyhow::Error::from)?
        .into_temp_path();
    let mut f = tokio::fs::File::create(&tmp)
        .await
        .map_err(anyhow::Error::from)?;
    let mut size = 0u64;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| bad(format!("reading body: {}", e.into())))?;
        size += chunk.len() as u64;
        f.write_all(&chunk).await.map_err(anyhow::Error::from)?;
    }
    f.flush().await.map_err(anyhow::Error::from)?;
    f.sync_all().await.map_err(anyhow::Error::from)?;
    drop(f);
    if path.exists() {
        return Err(conflict(format!("bundle file {file} already exists")));
    }
    tmp.persist(&path)
        .map_err(|e| anyhow::Error::from(e.error))?;
    tokio::fs::write(upload_mark(&path), b"")
        .await
        .map_err(anyhow::Error::from)?;
    svc.audit(who, "bundle.upload", file).await;
    Ok(size)
}
