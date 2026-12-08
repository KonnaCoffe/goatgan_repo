//! What the console sees: snapshots per topic. Secrets never leave here:
//! no upstream passwords or tokens, no token hashes.

use std::collections::HashMap;

use serde_json::{json, Value};

use super::Console;
use crate::config::RepoKind;
use crate::db::TokenRow;
use crate::events::Topic;
use crate::service::{Repo, Service};
use crate::visibility::Visibility;

const AUDIT_SNAPSHOT: i64 = 300;

pub(super) async fn snapshot(console: &Console, topic: Topic) -> anyhow::Result<Value> {
    let svc = &console.svc;
    Ok(match topic {
        Topic::Service => serde_json::to_value(console.service_status())?,
        Topic::Network => serde_json::to_value(svc.net.status())?,
        Topic::Repos => repos(svc).await?,
        Topic::Requests => json!({
            "recent": svc.events.recent_requests(),
            "total": svc.events.total_stats(),
        }),
        Topic::Jobs => serde_json::to_value(svc.jobs.list())?,
        Topic::Users => users(svc).await?,
        Topic::Tokens => tokens(svc).await?,
        Topic::Audit => json!({ "recent": svc.db.recent_audit(AUDIT_SNAPSHOT).await? }),
    })
}

/// Repository settings without credentials.
pub(crate) fn settings(r: &Repo) -> Value {
    let s = &r.settings;
    // Shown as stored, so what a client reads can be sent back as it is.
    let mut v = json!({ "anonymousRead": s.visibility.anonymous_read() });
    if s.visibility == Visibility::Hidden {
        v["visibility"] = json!(s.visibility);
    }
    if let Some(p) = &s.proxy {
        v["proxy"] = json!({
            "url": p.url,
            "username": p.username,
            "hasPassword": !p.password.is_empty() || !p.token.is_empty(),
        });
    }
    if let Some(g) = &s.group {
        v["group"] = json!({ "members": g.members });
    }
    if !s.rule_overrides.is_empty() {
        v["ruleOverrides"] = json!(s.rule_overrides);
    }
    if let Some(c) = &s.cleanup {
        v["cleanup"] = json!(c);
    }
    if let Some(d) = &s.docker {
        v["docker"] = json!(d);
    }
    if !s.page.is_empty() {
        v["page"] = json!(s.page);
    }
    v
}

pub(crate) async fn repo_view(svc: &Service, r: &Repo) -> anyhow::Result<Value> {
    let mut v = json!({
        "name": r.name,
        "format": r.format.name(),
        "kind": r.kind,
        "createdAt": r.created_at,
        "active": r.active,
        "configured": svc.site().is_some_and(|s| s.config_repos.contains(&r.name)),
        "settings": settings(r),
        "stats": svc.events.stats(&r.name),
        "cache": cache(svc, r).await?,
    });
    // A group stores nothing itself.
    if r.kind != RepoKind::Group {
        v["storage"] = json!(r.storage);
    }
    Ok(v)
}

async fn cache(svc: &Service, r: &Repo) -> anyhow::Result<Value> {
    // A group stores nothing itself.
    if r.kind == RepoKind::Group {
        return Ok(json!({ "assets": 0, "bytes": 0, "negative": 0 }));
    }
    Ok(serde_json::to_value(svc.db.cache_stats(r.id).await?)?)
}

async fn repos(svc: &Service) -> anyhow::Result<Value> {
    let mut out = Vec::new();
    for r in svc.repos() {
        out.push(repo_view(svc, &r).await?);
    }
    Ok(Value::Array(out))
}

/// The two-second `repos` update: counts and storage only. `total` counts
/// each request once; a request to a group is also in its member's counts.
pub(super) async fn repo_stats(svc: &Service) -> anyhow::Result<Value> {
    let mut out = Vec::new();
    for r in svc.repos() {
        out.push(json!({
            "name": r.name,
            "stats": svc.events.stats(&r.name),
            "cache": cache(svc, &r).await?,
        }));
    }
    Ok(Value::Array(out))
}

/// One user as the `users` topic shows it, or `None` if there is no such user.
pub(crate) async fn user_view(svc: &Service, username: &str) -> anyhow::Result<Option<Value>> {
    let Value::Array(all) = users(svc).await? else {
        return Ok(None);
    };
    Ok(all.into_iter().find(|u| u["username"] == username))
}

pub(crate) async fn users(svc: &Service) -> anyhow::Result<Value> {
    let mut perms: HashMap<i64, Vec<Value>> = HashMap::new();
    for p in svc.db.list_permissions().await? {
        perms
            .entry(p.user_id)
            .or_default()
            .push(json!({ "repo": p.repo, "perm": p.perm }));
    }
    Ok(Value::Array(
        svc.db
            .list_users()
            .await?
            .into_iter()
            .map(|u| {
                json!({
                    "username": u.username,
                    "role": u.role,
                    "createdAt": u.created_at,
                    "displayName": u.display_name,
                    "email": u.email,
                    "perms": perms.remove(&u.id).unwrap_or_default(),
                })
            })
            .collect(),
    ))
}

/// Repository names by id, for the names in repository scopes.
pub(crate) fn repo_names(svc: &Service) -> HashMap<i64, String> {
    svc.repos().iter().map(|r| (r.id, r.name.clone())).collect()
}

async fn tokens(svc: &Service) -> anyhow::Result<Value> {
    let repos = repo_names(svc);
    Ok(Value::Array(
        svc.db
            .list_tokens()
            .await?
            .iter()
            .map(|t| token_view(t, &repos))
            .collect(),
    ))
}

/// A token without its value or hash.
pub(crate) fn token_view(t: &TokenRow, repos: &HashMap<i64, String>) -> Value {
    let scopes = crate::permissions::display(&t.scopes, repos);
    json!({
        "id": t.id,
        "username": t.username,
        "name": t.name,
        "scopes": scopes,
        "createdAt": t.created_at,
        "expiresAt": t.expires_at,
        "lastUsedAt": t.last_used_at,
        "kept": t.kept,
    })
}
