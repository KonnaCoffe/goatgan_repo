//! Creating, changing and deleting repositories while the server runs, and
//! deleting files from them.

use std::collections::HashSet;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{json, Value};

use super::{bad, conflict, not_found, OpResult};
use crate::config::{DockerSettings, RepoKind, RepoSettings, DEFAULT_STORAGE};
use crate::console::views;
use crate::events::Topic;
use crate::service::{valid_path, Repo, Service};

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewRepo {
    pub name: String,
    pub format: String,
    pub kind: RepoKind,
    /// A storage under `storages` in the configuration; `default` when absent.
    /// It holds the repository's files for good. A group has none.
    #[serde(default)]
    pub storage: Option<String>,
    #[serde(default)]
    pub settings: RepoSettings,
}

pub fn get(svc: &Service, name: &str) -> OpResult<Arc<Repo>> {
    svc.repo(name)
        .ok_or_else(|| not_found(format!("no repository {name:?}")))
}

/// Letters, digits, `.`, `_`, `-`; at most 64; not starting with a dot.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && !n.starts_with('.')
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub async fn create(svc: &Service, who: &str, n: NewRepo) -> OpResult<Arc<Repo>> {
    let _g = svc.admin_lock.lock().await;
    if !valid_name(&n.name) {
        return Err(bad(
            "invalid repository name (use letters, digits, '.', '_', '-')",
        ));
    }
    if svc.repo(&n.name).is_some() {
        return Err(conflict(format!("repository {:?} already exists", n.name)));
    }
    let format = svc
        .format(&n.format)
        .ok_or_else(|| bad(format!("unknown format {:?}", n.format)))?;
    let storage = match (n.kind, n.storage) {
        (RepoKind::Group, Some(_)) => {
            return Err(bad("a group stores no files, so it takes no storage"))
        }
        (_, Some(s)) if !svc.stores.contains(&s) => {
            let known: Vec<&str> = svc.stores.names().collect();
            return Err(bad(format!(
                "no storage {s:?} (configured: {})",
                known.join(", ")
            )));
        }
        (_, s) => s.unwrap_or_else(|| DEFAULT_STORAGE.to_string()),
    };
    let settings = normalize(svc, &n.name, &n.format, n.kind, n.settings)?;
    let json = serde_json::to_string(&settings).map_err(anyhow::Error::from)?;
    // Validated above, so building cannot fail on the overrides.
    let probe = Repo::new(
        0,
        n.name.clone(),
        n.kind,
        storage.clone(),
        format.clone(),
        settings,
        0,
        true,
    )
    .map_err(|e| bad(e.to_string()))?;
    let (id, created_at) = match svc
        .db
        .create_repo(&n.name, &n.format, n.kind.as_str(), &storage, &json)
        .await
    {
        Ok(v) => v,
        // A repository left in the database whose format is no longer loaded.
        Err(e) if e.to_string().contains("UNIQUE") => {
            return Err(conflict(format!("repository {:?} already exists", n.name)))
        }
        Err(e) => return Err(e.into()),
    };
    let r = svc.put_repo(Repo {
        id,
        created_at,
        ..probe
    });
    let what = format!("{}: {} {}", r.name, r.format.name(), r.kind.as_str());
    svc.audit(who, "repo.create", &what).await;
    publish_upsert(svc, &r).await;
    Ok(r)
}

/// Whether two upstream URLs share scheme, host and port.
fn same_origin(a: &str, b: &str) -> bool {
    match (reqwest::Url::parse(a), reqwest::Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin() == b.origin(),
        _ => false,
    }
}

/// Replaces a repository's settings. Name, format and kind stay. An empty
/// upstream password or token keeps the stored one while the upstream stays on
/// the same origin; `clear_secret` removes them.
pub async fn update(
    svc: &Service,
    who: &str,
    name: &str,
    settings: RepoSettings,
    clear_secret: bool,
) -> OpResult<Arc<Repo>> {
    let _g = svc.admin_lock.lock().await;
    let old = get(svc, name)?;
    let mut settings = normalize(svc, name, old.format.name(), old.kind, settings)?;
    if let (Some(new), Some(prev)) = (settings.proxy.as_mut(), old.settings.proxy.as_ref()) {
        if clear_secret {
            new.password.clear();
            new.token.clear();
        } else if same_origin(&new.url, &prev.url) {
            // A stored secret was given for its host only, never for one the editor names.
            if new.password.is_empty() && new.username == prev.username {
                new.password = prev.password.clone();
            }
            if new.token.is_empty() {
                new.token = prev.token.clone();
            }
        }
    }
    let r = Repo::new(
        old.id,
        old.name.clone(),
        old.kind,
        old.storage.clone(),
        old.format.clone(),
        settings,
        old.created_at,
        old.active,
    )
    .map_err(|e| bad(e.to_string()))?;
    let json = serde_json::to_string(&r.settings).map_err(anyhow::Error::from)?;
    svc.db.update_repo_config(r.id, &json).await?;
    let r = svc.put_repo(r);
    svc.audit(who, "repo.update", &r.name).await;
    publish_upsert(svc, &r).await;
    Ok(r)
}

/// Deletes a repository and everything stored in it. A repository that a
/// group lists as a member is refused unless `detach` takes it out of those
/// groups first. A group is never left without members.
pub async fn delete(svc: &Service, who: &str, name: &str, detach: bool) -> OpResult<()> {
    let _g = svc.admin_lock.lock().await;
    let r = get(svc, name)?;
    let groups: Vec<Arc<Repo>> = svc
        .repos()
        .iter()
        .filter(|g| {
            g.settings
                .group
                .as_ref()
                .is_some_and(|s| s.members.iter().any(|m| m == name))
        })
        .cloned()
        .collect();
    let names = |groups: &[&Arc<Repo>]| {
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        names.join(", ")
    };
    if !detach && !groups.is_empty() {
        return Err(conflict(format!(
            "repository {name:?} is a member of {}",
            names(&groups.iter().collect::<Vec<_>>())
        )));
    }
    let only: Vec<&Arc<Repo>> = groups
        .iter()
        .filter(|g| {
            g.settings
                .group
                .as_ref()
                .is_some_and(|s| s.members.iter().all(|m| m == name))
        })
        .collect();
    if !only.is_empty() {
        return Err(conflict(format!(
            "repository {name:?} is the only member of {}",
            names(&only)
        )));
    }
    let granted = svc.db.users_with_grant(r.id).await?;
    svc.remove_repo(name);
    if let Err(e) = svc.purge_repo(&r).await {
        // Keep serving it rather than leave a half-deleted repository unreachable.
        svc.put_repo(Repo::new(
            r.id,
            r.name.clone(),
            r.kind,
            r.storage.clone(),
            r.format.clone(),
            r.settings.clone(),
            r.created_at,
            r.active,
        )?);
        return Err(e.into());
    }
    for g in &groups {
        let mut settings = g.settings.clone();
        if let Some(s) = settings.group.as_mut() {
            s.members.retain(|m| m != name);
        }
        let next = Repo::new(
            g.id,
            g.name.clone(),
            g.kind,
            g.storage.clone(),
            g.format.clone(),
            settings,
            g.created_at,
            g.active,
        )?;
        let json = serde_json::to_string(&next.settings).map_err(anyhow::Error::from)?;
        svc.db.update_repo_config(g.id, &json).await?;
        let next = svc.put_repo(next);
        svc.audit(who, "repo.update", &next.name).await;
        publish_upsert(svc, &next).await;
    }
    svc.audit(who, "repo.delete", name).await;
    svc.events
        .publish(Topic::Repos, json!({ "op": "delete", "name": name }));
    for u in granted {
        super::publish_user(svc, &u).await;
    }
    Ok(())
}

/// Deletes one file, or a whole folder when `path` ends with `/`. On a proxy
/// this only drops the cached copy (audit `cache.evict`).
pub async fn delete_assets(svc: &Service, who: &str, repo: &str, path: &str) -> OpResult<u64> {
    let r = get(svc, repo)?;
    if r.kind == RepoKind::Group {
        return Err(bad("a group stores no files; delete from its members"));
    }
    let removed = if let Some(folder) = path.strip_suffix('/') {
        if !valid_path(folder) {
            return Err(bad("invalid folder path"));
        }
        let n = svc.delete_prefix(&r, path).await?;
        if n == 0 {
            return Err(not_found(format!("nothing under {path:?}")));
        }
        n
    } else {
        if !valid_path(path) {
            return Err(bad("invalid path"));
        }
        if r.kind == RepoKind::Proxy {
            svc.evict(&r, path).await?;
        } else {
            svc.delete(&r, path).await?;
        }
        1
    };
    let action = if r.kind == RepoKind::Proxy {
        "cache.evict"
    } else {
        "asset.delete"
    };
    svc.audit(who, action, &format!("{repo}/{path}")).await;
    publish_upsert(svc, &r).await;
    Ok(removed)
}

/// Forgets the upstream misses a proxy remembers; for a group, those of its
/// proxy members. Returns how many entries were removed.
pub async fn clear_negative(svc: &Service, who: &str, repo: &str) -> OpResult<u64> {
    let r = get(svc, repo)?;
    let targets: Vec<Arc<Repo>> = match r.kind {
        RepoKind::Proxy => vec![r.clone()],
        // A group remembers nothing itself; its proxy members do.
        RepoKind::Group => r
            .settings
            .group
            .iter()
            .flat_map(|g| &g.members)
            .filter_map(|m| svc.repo(m))
            .filter(|m| m.kind == RepoKind::Proxy)
            .collect(),
        RepoKind::Hosted => return Err(bad("hosted repositories have no negative cache")),
    };
    let mut removed = 0;
    for t in &targets {
        removed += svc.db.clear_negative(t.id).await?;
    }
    svc.audit(who, "cache.negative.clear", &r.name).await;
    publish_upsert(svc, &r).await;
    Ok(removed)
}

/// `""` or `a/b` or `a/b/` → `""` or `a/b/`.
pub fn folder(prefix: &str) -> OpResult<String> {
    let p = prefix.trim().trim_end_matches('/');
    if p.is_empty() {
        return Ok(String::new());
    }
    if !valid_path(p) {
        return Err(bad("invalid folder path"));
    }
    Ok(format!("{p}/"))
}

/// Entries [`list_folder`] returns at most.
pub const FOLDER_LIMIT: usize = 1000;

/// One folder level of a hosted or proxy repository: sub-folders with their
/// file count and size, then files, the first [`FOLDER_LIMIT`] by name.
/// `truncated` says there are more.
pub async fn list_folder(svc: &Service, repo: &str, prefix: &str) -> OpResult<Value> {
    let r = get(svc, repo)?;
    if r.kind == RepoKind::Group {
        return Err(bad("a group stores no files; browse its members"));
    }
    let prefix = folder(prefix)?;
    let mut rows = svc.db.tree(r.id, &prefix, FOLDER_LIMIT as i64 + 1).await?;
    let truncated = rows.len() > FOLDER_LIMIT;
    rows.truncate(FOLDER_LIMIT);
    let mut entries = Vec::with_capacity(rows.len());
    for e in rows {
        if let Some(name) = e.name.strip_suffix('/') {
            entries.push(json!({ "name": name, "dir": true, "path": format!("{prefix}{name}"), "count": e.files, "size": e.size }));
            continue;
        }
        let path = format!("{prefix}{}", e.name);
        let Some(a) = svc.db.get_asset(r.id, &path).await? else {
            continue; // removed since the listing
        };
        entries.push(json!({
            "name": e.name,
            "dir": false,
            "path": a.path,
            "size": a.size,
            "origin": a.origin,
            "at": a.cached_at,
            "expiresAt": a.expires_at,
        }));
    }
    Ok(json!({ "prefix": prefix, "entries": entries, "truncated": truncated }))
}

/// Tells consoles a repository's definition or contents changed.
pub async fn publish_upsert(svc: &Service, r: &Repo) {
    match views::repo_view(svc, r).await {
        Ok(v) => svc
            .events
            .publish(Topic::Repos, json!({ "op": "upsert", "repo": v })),
        Err(e) => tracing::warn!(repo = %r.name, err = %e, "repository view"),
    }
}

/// Checks settings against the kind and drops the parts other kinds use.
fn normalize(
    svc: &Service,
    name: &str,
    format: &str,
    kind: RepoKind,
    mut s: RepoSettings,
) -> OpResult<RepoSettings> {
    match kind {
        RepoKind::Proxy => {
            s.group = None;
            let p = s
                .proxy
                .as_mut()
                .filter(|p| !p.url.trim().is_empty())
                .ok_or_else(|| bad("proxy.url is required"))?;
            p.url = p.url.trim().to_string();
            match reqwest::Url::parse(&p.url) {
                Ok(u) if matches!(u.scheme(), "http" | "https") && u.has_host() => {}
                _ => return Err(bad("proxy.url must be an http(s) URL")),
            }
        }
        RepoKind::Group => {
            s.proxy = None;
            let members = s
                .group
                .as_ref()
                .map(|g| g.members.clone())
                .unwrap_or_default();
            if members.is_empty() {
                return Err(bad("a group needs members"));
            }
            let mut seen = HashSet::new();
            for m in &members {
                if !seen.insert(m) {
                    return Err(bad(format!("member {m:?} is listed twice")));
                }
                if m == name {
                    return Err(bad("a group cannot contain itself"));
                }
                let r = svc
                    .repo(m)
                    .ok_or_else(|| bad(format!("member {m:?} does not exist")))?;
                if r.format.name() != format {
                    return Err(bad(format!(
                        "member {m:?} has format {}, not {format}",
                        r.format.name()
                    )));
                }
                if reaches(svc, m, name) {
                    return Err(bad(format!("member {m:?} would make a cycle")));
                }
            }
        }
        RepoKind::Hosted => {
            s.proxy = None;
            s.group = None;
        }
    }
    if let Some(c) = &s.cleanup {
        crate::service::cleanup_check(kind, c).map_err(|e| bad(format!("cleanup: {e}")))?;
    }
    s.docker = docker_settings(svc, name, format, s.docker.take())?;
    if s.page.len() > crate::config::MAX_PAGE {
        return Err(bad(format!(
            "settings.page is longer than {} KiB",
            crate::config::MAX_PAGE >> 10
        )));
    }
    if s.page.trim().is_empty() {
        s.page.clear();
    }
    let f = svc
        .format(format)
        .ok_or_else(|| bad(format!("unknown format {format:?}")))?;
    let ov = crate::service::parse_overrides(&s).map_err(|e| bad(e.to_string()))?;
    f.rules()
        .with_overrides(&ov)
        .map_err(|e| bad(format!("ruleOverrides: {e}")))?;
    Ok(s)
}

/// Whether group `from` (transitively) lists `target`.
fn reaches(svc: &Service, from: &str, target: &str) -> bool {
    let mut stack = vec![from.to_string()];
    let mut seen = HashSet::new();
    while let Some(n) = stack.pop() {
        if n == target {
            return true;
        }
        if !seen.insert(n.clone()) {
            continue;
        }
        if let Some(g) = svc.repo(&n).and_then(|r| r.settings.group.clone()) {
            stack.extend(g.members);
        }
    }
    false
}

/// Checks `settings.docker`: Docker repositories only, and a domain belongs to
/// one repository. An empty domain drops the block.
fn docker_settings(
    svc: &Service,
    name: &str,
    format: &str,
    d: Option<DockerSettings>,
) -> OpResult<Option<DockerSettings>> {
    let Some(mut d) = d else {
        return Ok(None);
    };
    if format != "docker" {
        return Err(bad("settings.docker is only for docker repositories"));
    }
    d.domain = d.domain.trim().to_ascii_lowercase();
    if d.domain.is_empty() {
        return Ok(None);
    }
    if !crate::oci::valid_domain(&d.domain) {
        return Err(bad(format!(
            "docker.domain {:?} is not a host name (host or host:port)",
            d.domain
        )));
    }
    if let Some(other) = svc.repos().into_iter().find(|r| {
        r.name != name
            && r.settings
                .docker
                .as_ref()
                .is_some_and(|o| o.domain == d.domain)
    }) {
        return Err(conflict(format!(
            "docker.domain {} is already used by {}",
            d.domain, other.name
        )));
    }
    Ok(Some(d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders() {
        assert_eq!(folder("").ok(), Some(String::new()));
        assert_eq!(folder(" com/acme/ ").ok(), Some("com/acme/".into()));
        assert!(folder("../etc").is_err());
        assert!(folder("a//b").is_err());
    }

    #[test]
    fn names() {
        for ok in ["maven-releases", "a", "npm_1.x"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", ".hidden", "a/b", "한글", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
