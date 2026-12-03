//! Console commands. Each one runs the same service code as its REST
//! counterpart and writes the same audit action.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use super::Console;
use crate::auth::Principal;
use crate::config::{NetworkMode, RepoKind, RepoSettings};
use crate::ops::{self, bad, forbidden, OpResult};
use crate::service::{valid_path, Repo, Service};

type Result<T> = OpResult<T>;

fn args<T: DeserializeOwned>(v: Value) -> Result<T> {
    let v = if v.is_null() { json!({}) } else { v };
    serde_json::from_value(v).map_err(|e| bad(format!("arguments: {e}")))
}

pub(super) async fn run(console: &Console, who: &Principal, name: &str, a: Value) -> Result<Value> {
    // The connection was admitted as admin; scopes on a token connection
    // were checked then. Role changes close the connection (next step).
    if !who.is_admin() {
        return Err(forbidden("admin only"));
    }
    let svc = &console.svc;
    let me = who.username.as_str();
    match name {
        "repo.create" => {
            let n: ops::repos::NewRepo = args(a)?;
            let r = ops::repos::create(svc, me, n).await?;
            Ok(json!({ "name": r.name }))
        }
        "repo.update" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct A {
                name: String,
                #[serde(default)]
                settings: RepoSettings,
                #[serde(default)]
                clear_secret: bool,
            }
            let A {
                name,
                settings,
                clear_secret,
            } = args(a)?;
            ops::repos::update(svc, me, &name, settings, clear_secret).await?;
            Ok(json!({}))
        }
        "repo.setActive" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct A {
                name: String,
                active: bool,
            }
            let A { name, active } = args(a)?;
            ops::repo_active::set_active(svc, me, &name, active).await?;
            Ok(json!({}))
        }
        "repo.delete" => {
            #[derive(Deserialize)]
            struct A {
                name: String,
            }
            let A { name } = args(a)?;
            ops::repos::delete(svc, me, &name).await?;
            Ok(json!({}))
        }
        "assets.delete" => {
            #[derive(Deserialize)]
            struct A {
                repo: String,
                path: String,
            }
            let A { repo, path } = args(a)?;
            let removed = ops::repos::delete_assets(svc, me, &repo, path.trim()).await?;
            Ok(json!({ "removed": removed }))
        }
        "network.setMode" => {
            #[derive(Deserialize)]
            struct A {
                mode: NetworkMode,
            }
            let A { mode } = args(a)?;
            svc.net.set_mode(mode);
            if mode == NetworkMode::Auto {
                svc.net.probe().await;
            }
            svc.audit(me, "network.mode", mode.as_str()).await;
            Ok(serde_json::to_value(svc.net.status()).map_err(anyhow::Error::from)?)
        }
        "server.setEndpoint" => {
            let s: ops::server::SetEndpoint = args(a)?;
            let cur = ops::server::set_endpoint(svc, me, s).await?;
            console.publish_status();
            Ok(serde_json::to_value(&*cur).map_err(anyhow::Error::from)?)
        }
        "server.firewall" => Ok(
            serde_json::to_value(ops::server::firewall_status(svc).await?)
                .map_err(anyhow::Error::from)?,
        ),
        "server.setFirewall" => {
            let s: ops::server::SetFirewall = args(a)?;
            let st = ops::server::set_firewall(svc, me, s).await?;
            Ok(serde_json::to_value(st).map_err(anyhow::Error::from)?)
        }
        "network.probe" => {
            svc.net.probe().await;
            Ok(serde_json::to_value(svc.net.status()).map_err(anyhow::Error::from)?)
        }
        "cache.invalidate" => {
            #[derive(Deserialize)]
            struct A {
                repo: String,
                #[serde(default)]
                prefix: String,
            }
            let A { repo, prefix } = args(a)?;
            let id = ops::imports::cache_invalidate(svc, me, &repo, &prefix).await?;
            Ok(json!({ "jobId": id }))
        }
        "import.dir" => {
            #[derive(Deserialize)]
            struct A {
                repo: String,
                dir: String,
                #[serde(default)]
                strip: usize,
            }
            let A { repo, dir, strip } = args(a)?;
            let id = ops::imports::import_dir(svc, me, &repo, &dir, strip).await?;
            Ok(json!({ "jobId": id }))
        }
        "import.archive" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct A {
                repo: String,
                upload_id: String,
                #[serde(default)]
                strip: usize,
            }
            let A {
                repo,
                upload_id,
                strip,
            } = args(a)?;
            let id = ops::imports::import_archive(svc, me, &repo, &upload_id, strip).await?;
            Ok(json!({ "jobId": id }))
        }
        "bundle.export" => {
            let id = ops::bundles::export(svc, me, args(a)?).await?;
            Ok(json!({ "jobId": id }))
        }
        "bundle.import" => {
            let id = ops::bundles::import(svc, me, args(a)?).await?;
            Ok(json!({ "jobId": id }))
        }
        "audit.query" => Ok(
            serde_json::to_value(ops::audit::query(svc, args(a)?).await?)
                .map_err(anyhow::Error::from)?,
        ),
        "bundle.list" => Ok(json!({ "bundles": ops::bundles::list(svc).await? })),
        "bundle.delete" => {
            #[derive(Deserialize)]
            struct A {
                file: String,
            }
            let A { file } = args(a)?;
            ops::bundles::delete(svc, me, &file).await?;
            Ok(json!({}))
        }
        "cleanup.preview" | "cleanup.run" => {
            #[derive(Deserialize)]
            struct A {
                repo: String,
                #[serde(default)]
                policy: Option<crate::config::CleanupPolicy>,
            }
            let A { repo, policy } = args(a)?;
            if name == "cleanup.preview" {
                return ops::cleanup::preview(svc, &repo, policy).await;
            }
            let id = ops::cleanup::run(svc, me, &repo, policy).await?;
            Ok(json!({ "jobId": id }))
        }
        "gc.run" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct A {
                #[serde(default)]
                dry_run: bool,
            }
            let A { dry_run } = args(a)?;
            let id = ops::cleanup::gc(svc, me, dry_run).await?;
            Ok(json!({ "jobId": id }))
        }
        "blobs.verify" => {
            let id = ops::cleanup::verify(svc, me).await?;
            Ok(json!({ "jobId": id }))
        }
        "jobs.cancel" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct A {
                job_id: u64,
            }
            let A { job_id } = args(a)?;
            ops::imports::cancel_job(svc, me, job_id).await?;
            Ok(json!({}))
        }
        "users.create" => {
            ops::users::create_user(svc, who, args(a)?).await?;
            Ok(json!({}))
        }
        "users.update" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct A {
                username: String,
                role: Option<String>,
                password: Option<String>,
                #[serde(rename = "displayName")]
                display_name: Option<String>,
                email: Option<String>,
            }
            let A {
                username,
                role,
                password,
                display_name,
                email,
            } = args(a)?;
            let change = ops::users::UserChange {
                role,
                password,
                display_name,
                email,
            };
            ops::users::update_user(svc, who, &username, change).await?;
            Ok(json!({}))
        }
        "users.delete" => {
            #[derive(Deserialize)]
            struct A {
                username: String,
            }
            let A { username } = args(a)?;
            ops::users::delete_user(svc, who, &username).await?;
            Ok(json!({}))
        }
        "perms.set" => {
            #[derive(Deserialize)]
            struct A {
                username: String,
                repo: String,
                perm: String,
            }
            let A {
                username,
                repo,
                perm,
            } = args(a)?;
            ops::users::set_perm(svc, who, &username, &repo, &perm).await?;
            Ok(json!({}))
        }
        "perms.revoke" => {
            #[derive(Deserialize)]
            struct A {
                username: String,
                repo: String,
            }
            let A { username, repo } = args(a)?;
            ops::users::revoke_perm(svc, who, &username, &repo).await?;
            Ok(json!({}))
        }
        "tokens.create" => {
            let t = ops::users::create_token(svc, who, args(a)?).await?;
            Ok(json!({ "id": t.id, "token": t.token }))
        }
        "tokens.reveal" => {
            #[derive(Deserialize)]
            struct A {
                id: i64,
                password: String,
            }
            let A { id, password } = args(a)?;
            let client = crate::client_addr::current();
            let token = ops::users::reveal_token(svc, who, id, &password, &client).await?;
            Ok(json!({ "token": token }))
        }
        "tokens.revoke" => {
            #[derive(Deserialize)]
            struct A {
                id: i64,
            }
            let A { id } = args(a)?;
            ops::users::revoke_token(svc, who, id, None).await?;
            Ok(json!({}))
        }
        "assets.list" => {
            #[derive(Deserialize)]
            struct A {
                repo: String,
                #[serde(default)]
                prefix: String,
            }
            let A { repo, prefix } = args(a)?;
            let r = repo_of(svc, &repo)?;
            if r.kind == RepoKind::Group {
                return Err(bad("a group stores no files; browse its members"));
            }
            let prefix = folder(&prefix)?;
            list(svc, &r, &prefix).await
        }
        "cache.count" => {
            #[derive(Deserialize)]
            struct A {
                repo: String,
                #[serde(default)]
                prefix: String,
            }
            let A { repo, prefix } = args(a)?;
            let r = repo_of(svc, &repo)?;
            if r.kind != RepoKind::Proxy {
                return Err(bad("only proxy repositories have a cache"));
            }
            let n = svc.db.count_assets(r.id, prefix.trim()).await?;
            Ok(json!({ "assets": n }))
        }
        "rules.reload" => {
            let _: Empty = args(a)?;
            Ok(serde_json::to_value(ops::rules::reload(svc, me).await?)
                .map_err(anyhow::Error::from)?)
        }
        "negativeCache.clear" => {
            #[derive(Deserialize)]
            struct A {
                repo: String,
            }
            let A { repo } = args(a)?;
            let r = repo_of(svc, &repo)?;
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
            svc.audit(me, "cache.negative.clear", &r.name).await;
            ops::repos::publish_upsert(svc, &r).await;
            Ok(json!({ "removed": removed }))
        }
        _ => Err(bad(format!("unknown command {name:?}"))),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

fn repo_of(svc: &Service, name: &str) -> Result<Arc<Repo>> {
    ops::repos::get(svc, name)
}

/// `""` or `a/b` or `a/b/` → `""` or `a/b/`.
fn folder(prefix: &str) -> Result<String> {
    let p = prefix.trim().trim_end_matches('/');
    if p.is_empty() {
        return Ok(String::new());
    }
    if !valid_path(p) {
        return Err(bad("invalid folder path"));
    }
    Ok(format!("{p}/"))
}

/// One folder level: sub-folders with their file count and size, then files.
async fn list(svc: &Service, r: &Repo, prefix: &str) -> Result<Value> {
    #[derive(Default)]
    struct Dir {
        count: u64,
        size: i64,
    }
    let mut dirs: BTreeMap<String, Dir> = BTreeMap::new();
    let mut files = Vec::new();
    for a in svc.db.list_assets(r.id, prefix).await? {
        let rest = &a.path[prefix.len()..];
        match rest.split_once('/') {
            Some((d, _)) => {
                let e = dirs.entry(d.to_string()).or_default();
                e.count += 1;
                e.size += a.size;
            }
            None => files.push(json!({
                "name": rest,
                "dir": false,
                "path": a.path,
                "size": a.size,
                "origin": a.origin,
                "at": a.cached_at,
                "expiresAt": a.expires_at,
            })),
        }
    }
    let mut entries: Vec<Value> = dirs
        .into_iter()
        .map(|(name, d)| {
            json!({ "name": name, "dir": true, "path": format!("{prefix}{name}"), "count": d.count, "size": d.size })
        })
        .collect();
    entries.extend(files);
    Ok(json!({ "prefix": prefix, "entries": entries }))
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
}
