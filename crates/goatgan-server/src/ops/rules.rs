//! `rules.reload`: reads the user rule sets in `formats.extraDir` again and
//! re-applies every repository's rules and `ruleOverrides`, without a restart.
//!
//! All or nothing: when a rule set does not parse, a repository's overrides no
//! longer apply, or a format still in use would disappear, nothing changes.
//! Requests already running keep the repository definition they started with.

use std::collections::HashMap;
use std::sync::Arc;

use goatgan_formats::Format;
use serde::Serialize;

use super::{bad, conflict, OpResult};
use crate::service::{Repo, Service};

/// The audit user for reloads that no person asked for (SIGHUP).
pub const SYSTEM: &str = "system";

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Reloaded {
    /// Every loaded format, sorted.
    pub formats: Vec<String>,
    /// Rule sets read from `formats.extraDir`, in file name order.
    pub custom: Vec<String>,
    /// Repositories now served with the new rules.
    pub repos: usize,
    /// Repositories that had been disabled for an unknown format and now run.
    pub enabled: Vec<String>,
}

pub async fn reload(svc: &Service, who: &str) -> OpResult<Reloaded> {
    // Repository create/update/delete validate against the loaded formats.
    let _g = svc.admin_lock.lock().await;
    let dir = svc.site().and_then(|s| s.formats_dir.clone());
    let custom: Vec<String> = match &dir {
        Some(d) => crate::read_extra_rules(d)
            .map_err(|e| bad(format!("{e:#}")))?
            .into_iter()
            .map(|rs| rs.name)
            .collect(),
        None => Vec::new(),
    };
    let formats = crate::load_formats_from(dir.as_deref()).map_err(|e| bad(format!("{e:#}")))?;

    let current = svc.repos();
    let gone: Vec<String> = current
        .iter()
        .filter(|r| !formats.contains_key(r.format.name()))
        .map(|r| format!("{} ({})", r.name, r.format.name()))
        .collect();
    if !gone.is_empty() {
        return Err(conflict(format!(
            "rule sets still in use are missing: {}",
            gone.join(", ")
        )));
    }
    let mut repos = Vec::with_capacity(current.len());
    for r in &current {
        repos.push(rebuild(r, &formats)?);
    }
    // Stored repositories skipped at start (or by an earlier reload) for an
    // unknown format come back once their rule set exists.
    let mut enabled = Vec::new();
    for row in svc.db.list_repos().await? {
        if svc.repo(&row.name).is_some() {
            continue;
        }
        let Some(f) = formats.get(&row.format) else {
            continue;
        };
        let name = row.name.clone();
        repos.push(crate::repo_from_row(row, f.clone()).map_err(|e| bad(format!("{e:#}")))?);
        enabled.push(name);
    }

    let mut names: Vec<String> = formats.keys().cloned().collect();
    names.sort();
    svc.set_formats(formats);
    svc.set_repos(repos);
    tracing::info!(formats = ?names, custom = ?custom, enabled = ?enabled, "rule sets reloaded");
    svc.audit(who, "rules.reload", &custom.join(",")).await;
    let now = svc.repos();
    for r in &now {
        super::repos::publish_upsert(svc, r).await;
    }
    Ok(Reloaded {
        formats: names,
        custom,
        repos: now.len(),
        enabled,
    })
}

fn rebuild(r: &Repo, formats: &HashMap<String, Arc<dyn Format>>) -> OpResult<Repo> {
    let f = formats[r.format.name()].clone();
    Repo::new(
        r.id,
        r.name.clone(),
        r.kind,
        r.storage.clone(),
        f,
        r.settings.clone(),
        r.created_at,
        r.active,
    )
    .map_err(|e| bad(format!("repository {}: {e:#}", r.name)))
}
