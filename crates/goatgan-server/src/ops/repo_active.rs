//! Enabling and disabling repositories.

use std::sync::Arc;

use super::repos::{get, publish_upsert};
use super::{conflict, OpResult};
use crate::service::{Repo, Service};

/// Turns a repository on or off (audit `repo.enable` / `repo.disable`). Asking
/// for the state it already has changes and records nothing. Work already
/// running keeps the definition it started with, as with settings changes.
pub async fn set_active(svc: &Service, who: &str, name: &str, active: bool) -> OpResult<Arc<Repo>> {
    let _g = svc.admin_lock.lock().await;
    let old = get(svc, name)?;
    if old.active == active {
        return Ok(old);
    }
    let new = Repo::new(
        old.id,
        old.name.clone(),
        old.kind,
        old.storage.clone(),
        old.format.clone(),
        old.settings.clone(),
        old.created_at,
        active,
    )?;
    svc.db.set_repo_active(old.id, active).await?;
    let r = svc.put_repo(new);
    let action = if active {
        "repo.enable"
    } else {
        "repo.disable"
    };
    svc.audit(who, action, &r.name).await;
    publish_upsert(svc, &r).await;
    Ok(r)
}

/// Refuses work that reads or adds content while the repository is disabled.
/// Managing it (settings, deleting files, deleting it) stays possible.
pub fn require_active(r: &Repo) -> OpResult<()> {
    if r.active {
        Ok(())
    } else {
        Err(conflict(format!("repository {:?} is disabled", r.name)))
    }
}
