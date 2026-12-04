//! Remote update from the console (docs/architecture.md, 14.5): take an
//! update package, check it, show what it would do, and hand the apply to the
//! update helper. The helper replaces the files; the server never does.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use super::{bad, conflict, not_found, Code, OpError, OpResult};
use crate::config::UpdateConfig;
use crate::host::update as host;
use crate::service::Service;
use crate::update::remote::{self, Dirs, Outcome, Request};
use crate::update::{self, package, Manifest};

/// Packages nobody applies are removed after this long.
pub const KEEP_STAGED_SECS: i64 = 24 * 3600;

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Staged {
    pub version: String,
    pub notes: String,
    /// Migrations the new version applies to this database.
    pub new_migrations: Vec<String>,
    /// The release file the helper will install.
    pub file: String,
    pub uploaded_at: i64,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub current: String,
    /// `update.remote` is on.
    pub remote: bool,
    /// The update helper is set up on this machine.
    pub helper: bool,
    pub install_kind: String,
    /// An OS service runs the server.
    pub service: bool,
    pub staged: Option<Staged>,
    #[schema(value_type = Option<Object>)]
    pub scheduled: Option<Request>,
    /// An apply handed to the helper and not finished.
    #[schema(value_type = Option<Object>)]
    pub applying: Option<Request>,
    #[schema(value_type = Option<Object>)]
    pub last: Option<Outcome>,
    /// The newest release the daily check saw (`update.check`).
    pub latest: Option<String>,
    /// The metadata is on a database server, which the update cannot copy:
    /// an update that migrates it needs `dbBackedUp`.
    pub database_server: bool,
}

fn settings(svc: &Service) -> OpResult<(PathBuf, UpdateConfig, Option<PathBuf>)> {
    let site = svc
        .site()
        .ok_or_else(|| OpError::new(Code::Unavailable, "no data directory configured"))?;
    Ok((
        site.data_dir.clone(),
        site.update.clone(),
        site.config_path.clone(),
    ))
}

fn exe() -> PathBuf {
    std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .unwrap_or_default()
}

/// `latest.json`: what the daily check found.
#[derive(Debug, Serialize, Deserialize)]
struct Latest {
    version: String,
    at: i64,
}

fn latest_file(d: &Dirs) -> PathBuf {
    d.root.join("latest.json")
}

pub async fn status(svc: &Service) -> OpResult<Status> {
    let (data, cfg, _) = settings(svc)?;
    let d = Dirs::new(&data);
    let staged = match remote::staged_version(&d) {
        Some(v) => staged_view(svc, &d, &v).await.ok(),
        None => None,
    };
    let latest = remote::read_json::<Latest>(&latest_file(&d))
        .map(|l| l.version)
        .filter(|v| semver::Version::parse(v).is_ok_and(|v| v > update::current_version()));
    Ok(Status {
        current: env!("CARGO_PKG_VERSION").into(),
        remote: cfg.remote,
        helper: host::helper_ready(),
        install_kind: host::detect(&exe()).as_str().into(),
        service: host::service_installed(),
        staged,
        scheduled: remote::read_json(&d.schedule()),
        applying: remote::read_json(&d.request()),
        last: remote::read_json(&d.result()).or_else(|| remote::read_json(&d.last_result())),
        latest,
        database_server: !svc.db.is_file(),
    })
}

async fn staged_view(svc: &Service, d: &Dirs, version: &str) -> anyhow::Result<Staged> {
    let dir = d.staged_version(version);
    let m: Manifest = remote::read_json(&dir.join(update::MANIFEST))
        .ok_or_else(|| anyhow::anyhow!("no manifest"))?;
    let applied = svc.db.applied_migrations().await?;
    let new_migrations = update::new_migrations(&m.migrations, svc.db.dialect(), &applied);
    let kind = host::detect(&exe());
    let file = std::fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .find(|n| kind.takes(n, &m.version))
        .unwrap_or_default();
    let uploaded_at = std::fs::metadata(&dir)?
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    Ok(Staged {
        version: m.version,
        notes: m.notes,
        new_migrations,
        file,
        uploaded_at,
    })
}

fn refuse(code: &str, message: impl Into<String>) -> OpError {
    bad(format!("{code}: {}", message.into()))
}

/// Receives an update package, checks it and keeps it as the one staged
/// package (replacing any earlier one).
pub async fn receive<S, E>(svc: &Arc<Service>, who: &str, name: &str, body: S) -> OpResult<Staged>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    let (data, cfg, _) = settings(svc)?;
    if !cfg.remote {
        return Err(OpError::new(
            Code::Unavailable,
            "remote update is off (update.remote in the configuration)",
        ));
    }
    let d = Dirs::new(&data);
    if d.request().exists() {
        return Err(conflict("an update is being applied"));
    }
    let _g = svc.admin_lock.lock().await;
    std::fs::create_dir_all(d.incoming())?;
    let tmp = tempfile::Builder::new()
        .suffix(".update")
        .tempfile_in(d.incoming())
        .map_err(anyhow::Error::from)?;
    let mut out = tokio::fs::File::create(tmp.path()).await?;
    let mut size = 0u64;
    let mut body = body;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| bad(format!("reading body: {e}")))?;
        size += chunk.len() as u64;
        if size > package::MAX_BYTES {
            return Err(refuse(
                "bad_package",
                format!("larger than {} MiB", package::MAX_BYTES >> 20),
            ));
        }
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    drop(out);

    let keys =
        update::release_keys().map_err(|e| OpError::new(Code::Unavailable, e.to_string()))?;
    let unpack = d.staged().join(format!(".new-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&unpack);
    std::fs::create_dir_all(d.staged())?;
    let path = tmp.path().to_path_buf();
    let keys2 = keys.clone();
    let unpack2 = unpack.clone();
    let pkg = tokio::task::spawn_blocking(move || package::open(&path, &unpack2, &keys2))
        .await
        .map_err(anyhow::Error::from)?
        .map_err(|e| match e {
            package::OpenError::Refused(r) => refuse(r.code(), r.to_string()),
            package::OpenError::Io(e) => e.into(),
        })?;
    let checked = update::check_upgrade(&pkg.manifest, &update::current_version(), false)
        .map_err(|e| refuse(e.code(), e.to_string()))
        .and_then(|_| {
            let kind = host::detect(&exe());
            pkg.file_for(kind)
                .map(|_| ())
                .map_err(|e| refuse("wrong_install", e.to_string()))
        });
    if let Err(e) = checked {
        let _ = std::fs::remove_dir_all(&unpack);
        return Err(e);
    }
    // One staged package at a time.
    if let Ok(rd) = std::fs::read_dir(d.staged()) {
        for e in rd.flatten() {
            if e.path() != unpack {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    let _ = std::fs::remove_file(d.schedule());
    let version = pkg.manifest.version.clone();
    std::fs::rename(&unpack, d.staged_version(&version))?;
    let detail = if name.is_empty() {
        version.clone()
    } else {
        format!("{version} ({name})")
    };
    svc.audit(who, "update.upload", &detail).await;
    let view = staged_view(svc, &d, &version).await?;
    Ok(view)
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Apply {
    /// The staged version, as a check that the right package goes.
    pub version: String,
    /// Unix seconds to apply at; absent or past = now.
    pub at: Option<i64>,
    /// The caller's own password again.
    pub password: String,
    /// The caller backed up the database. Needed when the database is a
    /// server (it cannot be copied like the SQLite file) and the update
    /// migrates it.
    #[serde(default)]
    pub db_backed_up: bool,
}

/// Hands the staged package to the helper now, or schedules it.
pub async fn apply(svc: &Arc<Service>, who: &crate::auth::Principal, a: Apply) -> OpResult<Status> {
    let (data, cfg, config_path) = settings(svc)?;
    if !cfg.remote {
        return Err(OpError::new(
            Code::Unavailable,
            "remote update is off (update.remote)",
        ));
    }
    if !host::helper_ready() {
        return Err(OpError::new(
            Code::Unavailable,
            "the update helper is not set up on this machine (systemctl enable --now goatgan-update.path)",
        ));
    }
    let client = crate::client_addr::current();
    match crate::auth::password_login(&svc.db, &svc.logins, &client, &who.username, &a.password)
        .await?
    {
        Ok(_) => {}
        Err(crate::auth::Denied::Invalid) => return Err(super::forbidden("the password is wrong")),
        Err(crate::auth::Denied::Throttled(_)) => {
            return Err(super::forbidden("too many wrong passwords; wait a moment"))
        }
    }
    let d = Dirs::new(&data);
    if d.request().exists() {
        return Err(conflict("an update is being applied"));
    }
    if remote::staged_version(&d).as_deref() != Some(a.version.as_str()) {
        return Err(not_found(format!(
            "{} is not the staged package",
            a.version
        )));
    }
    if !svc.db.is_file() && !a.db_backed_up {
        let view = staged_view(svc, &d, &a.version).await?;
        if !view.new_migrations.is_empty() {
            return Err(refuse(
                "db_backup_required",
                format!(
                    "{} changes the database ({}); back it up, then apply with dbBackedUp",
                    a.version,
                    view.new_migrations.join(", ")
                ),
            ));
        }
    }
    let now = crate::db::now_unix();
    let req = Request {
        version: a.version.clone(),
        requested_by: who.username.clone(),
        at: now,
        not_before: a.at.filter(|t| *t > now),
        db_backed_up: a.db_backed_up,
    };
    if req.not_before.is_some() {
        remote::write_json(&d.schedule(), &req)?;
        svc.audit(&who.username, "update.schedule", &a.version)
            .await;
    } else {
        start(svc, &data, config_path.as_deref(), &req).await?;
    }
    status(svc).await
}

async fn start(svc: &Service, data: &Path, config: Option<&Path>, req: &Request) -> OpResult<()> {
    let d = Dirs::new(data);
    if !svc
        .jobs
        .list()
        .iter()
        .all(|j| j.state != crate::jobs::State::Running)
    {
        return Err(conflict(
            "jobs are running; wait for them or cancel them first",
        ));
    }
    let _ = std::fs::remove_file(d.schedule());
    let _ = std::fs::remove_file(d.result());
    remote::write_json(&d.request(), req)?;
    svc.audit(&req.requested_by, "update.request", &req.version)
        .await;
    if let Err(e) = host::wake_helper(data, config) {
        let _ = std::fs::remove_file(d.request());
        return Err(OpError::new(
            Code::Internal,
            format!("starting the update helper: {e:#}"),
        ));
    }
    Ok(())
}

/// Cancels a schedule and removes the staged package.
pub async fn cancel(svc: &Service, who: &str) -> OpResult<Status> {
    let (data, _, _) = settings(svc)?;
    let d = Dirs::new(&data);
    if d.request().exists() {
        return Err(conflict("the update is already being applied"));
    }
    let had = remote::staged_version(&d);
    let _ = std::fs::remove_file(d.schedule());
    let _ = std::fs::remove_dir_all(d.staged());
    if let Some(v) = had {
        svc.audit(who, "update.cancel", &v).await;
    }
    status(svc).await
}

/// At startup: records the helper's outcome once, and drops what is stale.
pub async fn report_outcome(svc: &Service) {
    let Ok((data, _, _)) = settings(svc) else {
        return;
    };
    let d = Dirs::new(&data);
    record_result(svc, &d).await;
    let _ = std::fs::remove_dir_all(d.incoming());
}

/// Audits the helper's outcome and moves it to `last-result.json`. The
/// helper writes it after the new server answered, so the running server
/// also looks for it in [`run_background`].
async fn record_result(svc: &Service, d: &Dirs) {
    if let Some(o) = remote::read_json::<Outcome>(&d.result()) {
        let action = match (o.ok, o.rolled_back) {
            (true, _) => "update.applied",
            (false, true) => "update.rolledBack",
            (false, false) => "update.failed",
        };
        let who = if o.requested_by.is_empty() {
            "system"
        } else {
            o.requested_by.as_str()
        };
        svc.audit(
            who,
            action,
            &format!("{} → {}: {}", o.from, o.to, o.message),
        )
        .await;
        let _ = std::fs::rename(d.result(), d.last_result());
    }
}

/// Background work while the server runs: starts a scheduled apply when it is
/// due, removes staged packages after a day, and (with `update.check`) looks
/// for a new release once a day while online.
pub async fn run_background(svc: Arc<Service>, stop: tokio_util::sync::CancellationToken) {
    let Ok((data, cfg, config_path)) = settings(&svc) else {
        return;
    };
    let d = Dirs::new(&data);
    let mut last_check = 0i64;
    loop {
        let now = crate::db::now_unix();
        record_result(&svc, &d).await;
        if let Some(req) = remote::read_json::<Request>(&d.schedule()) {
            if req.not_before.is_none_or(|t| t <= now) && !d.request().exists() {
                if let Err(e) = start(&svc, &data, config_path.as_deref(), &req).await {
                    tracing::warn!(err = %e.message, "scheduled update");
                }
            }
        } else if let Some(v) = remote::staged_version(&d) {
            let age = std::fs::metadata(d.staged_version(&v))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .map_or(0, |e| e.as_secs() as i64);
            if age > KEEP_STAGED_SECS && !d.request().exists() {
                let _ = std::fs::remove_dir_all(d.staged());
            }
        }
        if cfg.check && !svc.net.offline() && now - last_check > 24 * 3600 {
            last_check = now;
            match update::release_keys() {
                Ok(keys) => match update::source::release(&cfg.source, None, &keys).await {
                    Ok(r) => {
                        let _ = remote::write_json(
                            &latest_file(&d),
                            &Latest {
                                version: r.version.to_string(),
                                at: now,
                            },
                        );
                    }
                    Err(e) => tracing::info!(err = %e, "update check"),
                },
                Err(e) => tracing::debug!(err = %e, "update check"),
            }
        }
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
        }
    }
}
