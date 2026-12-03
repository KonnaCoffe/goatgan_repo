//! Cleanup policies, blob GC and blob verification, for the console, the
//! REST API and the scheduler.

use std::sync::Arc;

use serde_json::Value;

use super::repo_active::require_active;
use super::repos::{get, publish_upsert};
use super::{bad, conflict, OpResult};
use crate::config::CleanupPolicy;
use crate::service::{cleanup_check, GcOptions, Repo, Service};

/// The policy to apply: the one given, else the repository's own.
fn policy_of(r: &Repo, given: Option<CleanupPolicy>) -> OpResult<CleanupPolicy> {
    let p = given
        .or_else(|| r.settings.cleanup.clone())
        .ok_or_else(|| bad(format!("repository {:?} has no cleanup policy", r.name)))?;
    cleanup_check(r.kind, &p).map_err(bad)?;
    Ok(p)
}

/// What a cleanup would remove now, without removing anything.
pub async fn preview(svc: &Service, repo: &str, policy: Option<CleanupPolicy>) -> OpResult<Value> {
    let r = get(svc, repo)?;
    require_active(&r)?;
    let p = policy_of(&r, policy)?;
    let plan = svc.plan_cleanup(&r, &p).await?;
    Ok(serde_json::to_value(plan).map_err(anyhow::Error::from)?)
}

/// Starts a cleanup job (audit `cleanup.run`, target the repository).
/// [`preview`] with the plan's [`fingerprint`](crate::service::CleanupPlan::fingerprint).
pub async fn preview_fingerprint(
    svc: &Service,
    repo: &str,
    policy: Option<CleanupPolicy>,
) -> OpResult<(Value, String)> {
    let r = get(svc, repo)?;
    require_active(&r)?;
    let p = policy_of(&r, policy)?;
    let plan = svc.plan_cleanup(&r, &p).await?;
    let fp = plan.fingerprint();
    Ok((serde_json::to_value(plan).map_err(anyhow::Error::from)?, fp))
}

pub async fn run(
    svc: &Arc<Service>,
    who: &str,
    repo: &str,
    policy: Option<CleanupPolicy>,
) -> OpResult<u64> {
    let r = get(svc, repo)?;
    require_active(&r)?;
    let p = policy_of(&r, policy)?;
    if !svc.maintenance.begin_cleanup(&r.name) {
        return Err(conflict(format!(
            "a cleanup of {repo:?} is already running"
        )));
    }
    svc.audit(who, "cleanup.run", &r.name).await;
    let h = svc.jobs.start("cleanup.run", &r.name, &summary(&p), who, 0);
    let id = h.id;
    let svc = svc.clone();
    tokio::spawn(async move {
        let res = async {
            let plan = svc.plan_cleanup(&r, &p).await?;
            h.progress(0, plan.files());
            svc.run_cleanup(&r, plan, Some(&h)).await
        }
        .await;
        match res {
            Ok(rep) => {
                svc.maintenance.end_cleanup(&r.name, Some(rep.clone()));
                if rep.removed > 0 {
                    publish_upsert(&svc, &r).await;
                }
                let done = rep.removed + rep.skipped;
                h.finish(done, Ok(serde_json::to_value(&rep).unwrap_or_default()));
            }
            Err(e) => {
                svc.maintenance.end_cleanup(&r.name, None);
                tracing::error!(repo = %r.name, err = %format!("{e:#}"), "cleanup");
                h.finish(0, Err("internal error".into()));
            }
        }
    });
    Ok(id)
}

/// Starts blob GC as a job (audit `gc.run`; target `dry-run` for a dry run).
pub async fn gc(svc: &Arc<Service>, who: &str, dry_run: bool) -> OpResult<u64> {
    if !svc.maintenance.begin_gc() {
        return Err(conflict("gc is already running"));
    }
    let cfg = svc.maintenance.gc_config();
    let o = GcOptions {
        dry_run,
        min_age: cfg.min_age,
        spool_max_age: cfg.spool_max_age,
    };
    svc.audit(who, "gc.run", if dry_run { "dry-run" } else { "" })
        .await;
    let detail = if dry_run { "dry run" } else { "" };
    let h = svc.jobs.start("gc", "", detail, who, 0);
    let id = h.id;
    let svc = svc.clone();
    tokio::spawn(async move {
        match svc.gc(&o, Some(&h)).await {
            Ok(rep) => {
                svc.maintenance.end_gc(Some(rep.clone()));
                if !dry_run && rep.unreferenced + rep.stray > 0 {
                    tracing::info!(
                        unreferenced = rep.unreferenced,
                        stray = rep.stray,
                        bytes = rep.reclaimed_bytes,
                        "gc reclaimed storage"
                    );
                }
                let done = rep.scanned;
                h.finish(done, Ok(serde_json::to_value(&rep).unwrap_or_default()));
            }
            Err(e) => {
                svc.maintenance.end_gc(None);
                tracing::error!(err = %format!("{e:#}"), "gc");
                h.finish(0, Err("internal error".into()));
            }
        }
    });
    Ok(id)
}

/// Starts blob verification as a job (audit `blobs.verify`). It reads every
/// blob back and reports content that no longer matches its sha256; it
/// changes nothing.
pub async fn verify(svc: &Arc<Service>, who: &str) -> OpResult<u64> {
    if !svc.maintenance.begin_verify() {
        return Err(conflict("blob verification is already running"));
    }
    svc.audit(who, "blobs.verify", "").await;
    let h = svc.jobs.start("blobs.verify", "", "", who, 0);
    let id = h.id;
    let svc = svc.clone();
    tokio::spawn(async move {
        let res = svc.verify_blobs(Some(&h)).await;
        svc.maintenance.end_verify();
        match res {
            Ok(rep) => {
                if rep.corrupt + rep.missing > 0 {
                    tracing::error!(
                        corrupt = rep.corrupt,
                        missing = rep.missing,
                        "blob verification found damaged content"
                    );
                }
                let done = rep.scanned;
                h.finish(done, Ok(serde_json::to_value(&rep).unwrap_or_default()));
            }
            Err(e) => {
                tracing::error!(err = %format!("{e:#}"), "blob verification");
                h.finish(0, Err("internal error".into()));
            }
        }
    });
    Ok(id)
}

/// The job's detail line: `unused 90d, keep 3 snapshots, max 50G`.
fn summary(p: &CleanupPolicy) -> String {
    let mut parts = Vec::new();
    if p.unused_days > 0 {
        parts.push(format!("unused {}d", p.unused_days));
    }
    if p.keep_snapshots > 0 {
        parts.push(format!("keep {} snapshots", p.keep_snapshots));
    }
    if !p.max_size.trim().is_empty() {
        parts.push(format!("max {}", p.max_size.trim()));
    }
    parts.join(", ")
}
