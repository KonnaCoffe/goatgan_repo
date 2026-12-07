//! Cargo registry endpoints that need the database or other repositories,
//! which the format cannot reach: `cargo search` (`GET api/v1/crates`),
//! `cargo owner` (`api/v1/crates/<name>/owners`) and the crate-owner check on
//! publish and yank.
//!
//! A hosted repository is written through the registry API only: a plain
//! upload or delete of an index file or package would pass the owner check by.
//!
//! Owners belong to hosted repositories. A crate's first publisher becomes its
//! owner; once a crate has owners only they (and administrators) may publish,
//! yank or change owners. A crate left without owners (their
//! accounts were deleted) follows write access to the repository.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use goatgan_formats::cargo::{index_path, index_summary, publish_info, valid_name};
use goatgan_formats::Response;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

use super::{Incoming, Repo, Service};
use crate::auth::{Access, Principal};
use crate::config::RepoKind;
use crate::visibility::Visibility;

/// Search results per page when the client asks for none, and at most.
const PER_PAGE: usize = 10;
const MAX_PER_PAGE: usize = 100;

/// A write to a hosted repository outside the registry API. Administrators may
/// still delete files; nobody uploads them.
fn refuse_direct_write(inc: &Incoming<'_>) -> Step {
    if inc.method == "DELETE" && inc.user.is_some_and(Principal::is_admin) {
        return Step::Continue;
    }
    Step::Respond(err(
        405,
        "a hosted cargo repository is written through the registry API",
    ))
}

/// What to do with a Cargo request before the format sees it.
pub(super) enum Step {
    /// Answered here.
    Respond(Response),
    /// A publish the format may store; afterwards record its owner and description.
    Publish(Published),
    /// Nothing to do here.
    Continue,
}

pub(super) struct Published {
    krate: String,
    description: String,
    /// No index file before: the publisher becomes the first owner.
    new: bool,
}

#[derive(Debug, Clone)]
struct Hit {
    name: String,
    max_version: String,
    description: String,
}

fn err(status: u16, msg: impl Into<String>) -> Response {
    Response::json(status, &json!({ "errors": [{ "detail": msg.into() }] }))
}

/// `-` and `_` are interchangeable in crate names, and case does not matter.
fn fold(s: &str) -> String {
    s.to_ascii_lowercase().replace('_', "-")
}

/// The crate name of an index file path (its last segment).
fn index_name(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

fn query_params(query: &str) -> (String, usize) {
    let (mut q, mut per_page) = (String::new(), PER_PAGE);
    if let Ok(u) = reqwest::Url::parse(&format!("http://x/?{query}")) {
        for (k, v) in u.query_pairs() {
            match k.as_ref() {
                "q" => q = v.into_owned(),
                "per_page" => per_page = v.parse().unwrap_or(PER_PAGE),
                _ => {}
            }
        }
    }
    (q.trim().to_string(), per_page.clamp(1, MAX_PER_PAGE))
}

impl Service {
    /// Handles the Cargo endpoints of this module and checks crate owners.
    /// Hosted write requests arrive here under the repository lock with their
    /// body spooled, so owner checks and changes do not race each other.
    pub(super) async fn cargo_step(
        &self,
        r: &Arc<Repo>,
        inc: &Incoming<'_>,
        body: Option<&Path>,
    ) -> anyhow::Result<Step> {
        let p = inc.path.trim_start_matches('/');
        let hosted = r.kind == RepoKind::Hosted;
        let direct_write = hosted && !matches!(inc.method, "GET" | "HEAD");
        let Some(api) = p.strip_prefix("api/v1/crates") else {
            return Ok(if direct_write {
                refuse_direct_write(inc)
            } else {
                Step::Continue
            });
        };
        let parts: Vec<&str> = api.trim_start_matches('/').split('/').collect();
        match (inc.method, parts.as_slice()) {
            ("GET" | "HEAD", [""]) => {
                let (q, per_page) = query_params(inc.query);
                let (hits, total) = self
                    .cargo_search(r.clone(), q, per_page, inc.user, Vec::new())
                    .await?;
                let crates: Vec<Value> = hits
                    .into_iter()
                    .take(per_page)
                    .map(|h| {
                        json!({
                            "name": h.name, "max_version": h.max_version, "description": h.description,
                        })
                    })
                    .collect();
                Ok(Step::Respond(Response::json(
                    200,
                    &json!({ "crates": crates, "meta": { "total": total } }),
                )))
            }
            (method, [name, "owners"]) => {
                if !hosted {
                    return Ok(Step::Respond(err(
                        405,
                        "crate owners are kept by hosted cargo repositories",
                    )));
                }
                let resp = match method {
                    // Owners are account names: not for anonymous callers,
                    // even where the crates are public. `cargo owner` logs in.
                    "GET" | "HEAD" if inc.user.is_none() => {
                        err(401, "listing crate owners needs a login")
                    }
                    "GET" | "HEAD" => self.list_owners(r, name).await?,
                    "PUT" | "DELETE" => {
                        self.change_owners(r, name, method == "PUT", inc.user, body)
                            .await?
                    }
                    _ => err(405, "method not allowed"),
                };
                Ok(Step::Respond(resp))
            }
            ("DELETE", [name, _, "yank"]) | ("PUT", [name, _, "unyank"]) if hosted => {
                Ok(match self.refuse_non_owner(r, name, inc.user).await? {
                    Some(resp) => Step::Respond(resp),
                    None => Step::Continue,
                })
            }
            ("PUT", ["new"]) if hosted => {
                let Some(body) = body else {
                    return Ok(Step::Continue);
                };
                let path = body.to_path_buf();
                let info = tokio::task::spawn_blocking(move || publish_info(&path)).await??;
                // Nothing is stored that the owner check could not read.
                let Some(info) = info.filter(|i| valid_name(&i.name)) else {
                    return Ok(Step::Respond(err(
                        400,
                        "invalid publish metadata or crate name",
                    )));
                };
                if let Some(resp) = self.refuse_non_owner(r, &info.name, inc.user).await? {
                    return Ok(Step::Respond(resp));
                }
                let new = self
                    .db
                    .get_asset(r.id, &index_path(&info.name))
                    .await?
                    .is_none();
                Ok(Step::Publish(Published {
                    krate: info.name.to_ascii_lowercase(),
                    description: info.description.unwrap_or_default(),
                    new,
                }))
            }
            _ if direct_write => Ok(refuse_direct_write(inc)),
            _ => Ok(Step::Continue),
        }
    }

    /// Records the owner and description of a stored publish.
    pub(super) async fn cargo_published(
        &self,
        r: &Repo,
        p: Published,
        user: Option<&Principal>,
    ) -> anyhow::Result<()> {
        if let (true, Some(u)) = (p.new, user) {
            self.db
                .add_crate_owners(r.id, &p.krate, &[u.user_id])
                .await?;
        }
        self.db
            .set_crate_description(r.id, &p.krate, &p.description)
            .await
    }

    /// `None` when the caller may change the crate: it has no owners, or the
    /// caller is one of them or an administrator. Repository write access was
    /// checked before.
    async fn refuse_non_owner(
        &self,
        r: &Repo,
        name: &str,
        user: Option<&Principal>,
    ) -> anyhow::Result<Option<Response>> {
        let owners = self
            .db
            .crate_owners(r.id, &name.to_ascii_lowercase())
            .await?;
        let allowed = owners.is_empty()
            || user.is_some_and(|u| {
                u.is_admin() || owners.iter().any(|o| o.user_id == u.user_id)
            });
        Ok((!allowed).then(|| err(403, format!("you are not an owner of crate `{name}`"))))
    }

    async fn crate_exists(&self, r: &Repo, name: &str) -> anyhow::Result<bool> {
        Ok(valid_name(name) && self.db.get_asset(r.id, &index_path(name)).await?.is_some())
    }

    async fn list_owners(&self, r: &Repo, name: &str) -> anyhow::Result<Response> {
        if !self.crate_exists(r, name).await? {
            return Ok(err(404, format!("crate `{name}` does not exist")));
        }
        let owners = self
            .db
            .crate_owners(r.id, &name.to_ascii_lowercase())
            .await?;
        let users: Vec<Value> = owners
            .into_iter()
            .map(|o| json!({ "id": o.user_id, "login": o.username, "name": null }))
            .collect();
        Ok(Response::json(200, &json!({ "users": users })))
    }

    async fn change_owners(
        &self,
        r: &Repo,
        name: &str,
        add: bool,
        user: Option<&Principal>,
        body: Option<&Path>,
    ) -> anyhow::Result<Response> {
        #[derive(Deserialize)]
        struct Users {
            #[serde(default)]
            users: Vec<String>,
        }
        if !self.crate_exists(r, name).await? {
            return Ok(err(404, format!("crate `{name}` does not exist")));
        }
        if let Some(resp) = self.refuse_non_owner(r, name, user).await? {
            return Ok(resp);
        }
        let data = match body {
            Some(b) => tokio::fs::read(b).await?,
            None => Vec::new(),
        };
        let Ok(Users { users: logins }) = serde_json::from_slice::<Users>(&data) else {
            return Ok(err(400, "expected a JSON body {\"users\": [...]}"));
        };
        if logins.is_empty() {
            return Ok(err(400, "no users given"));
        }
        // Resolve everyone first: an unknown name changes nothing.
        let mut ids = Vec::new();
        for login in &logins {
            match self.db.user_by_name(login).await? {
                Some(u) => ids.push(u.id),
                None => return Ok(err(404, format!("there is no user named `{login}`"))),
            }
        }
        let krate = name.to_ascii_lowercase();
        let names = logins.join(", ");
        if add {
            self.db.add_crate_owners(r.id, &krate, &ids).await?;
            return Ok(Response::json(
                200,
                &json!({ "ok": true, "msg": format!("added {names} to the owners of crate `{name}`") }),
            ));
        }
        let owners = self.db.crate_owners(r.id, &krate).await?;
        let gone: HashSet<i64> = ids.iter().copied().collect();
        if !owners.is_empty() && owners.iter().all(|o| gone.contains(&o.user_id)) {
            // No owners would open the crate to every writer again.
            return Ok(err(
                400,
                format!("cannot remove all owners of crate `{name}`"),
            ));
        }
        self.db.remove_crate_owners(r.id, &krate, &ids).await?;
        Ok(Response::json(
            200,
            &json!({ "ok": true, "msg": format!("removed {names} from the owners of crate `{name}`") }),
        ))
    }

    /// Whether the caller may see a group member's crates. Anonymous callers
    /// of an anonymously readable group read its members, as index files do.
    async fn may_read(
        &self,
        group: &Repo,
        member: &Repo,
        user: Option<&Principal>,
    ) -> anyhow::Result<bool> {
        match user {
            None => Ok(member.settings.visibility.anonymous_read()
                || group.settings.visibility.anonymous_read()),
            Some(u) => u.can(&self.db, member.id, Access::Read).await,
        }
    }

    /// Up to `limit` matches and the total number of matches.
    fn cargo_search<'a>(
        &'a self,
        r: Arc<Repo>,
        q: String,
        limit: usize,
        user: Option<&'a Principal>,
        mut visited: Vec<String>,
    ) -> BoxFuture<'a, anyhow::Result<(Vec<Hit>, u64)>> {
        Box::pin(async move {
            // Anonymous searches leave hidden repositories out; private group
            // members stay as the group lets them (see `may_read`).
            if user.is_none() && r.settings.visibility == Visibility::Hidden {
                return Ok((Vec::new(), 0));
            }
            match r.kind {
                RepoKind::Hosted => self.stored_search(&r, &q, limit).await,
                RepoKind::Proxy => {
                    if !self.net.offline() {
                        match self.upstream_search(&r, &q, limit).await {
                            Ok(found) => return Ok(found),
                            Err(e) => {
                                tracing::warn!(repo = %r.name, err = %e, "cargo search upstream failed; searching the cache")
                            }
                        }
                    }
                    self.stored_search(&r, &q, limit).await
                }
                RepoKind::Group => {
                    if visited.contains(&r.name) {
                        return Ok((Vec::new(), 0));
                    }
                    visited.push(r.name.clone());
                    let (mut hits, mut total) = (Vec::<Hit>::new(), 0u64);
                    let mut seen = HashSet::new();
                    for m in self.active_members(&r) {
                        if !self.may_read(&r, &m, user).await? {
                            continue;
                        }
                        let (found, n) = self
                            .cargo_search(m, q.clone(), limit, user, visited.clone())
                            .await?;
                        total += n;
                        // The first member that has a crate wins, as for index files.
                        for h in found {
                            if seen.insert(fold(&h.name)) {
                                hits.push(h);
                            } else {
                                total = total.saturating_sub(1);
                            }
                        }
                    }
                    hits.truncate(limit);
                    let total = total.max(hits.len() as u64);
                    Ok((hits, total))
                }
            }
        })
    }

    /// Searches the stored (hosted) or cached (proxy) index files: the query
    /// is a case-insensitive part of the name or the description. Exact name
    /// matches come first, then by name.
    async fn stored_search(
        &self,
        r: &Repo,
        q: &str,
        limit: usize,
    ) -> anyhow::Result<(Vec<Hit>, u64)> {
        let want = fold(q);
        let want_desc = q.to_lowercase();
        let descriptions = self.db.crate_descriptions(r.id).await?;
        let mut found: Vec<(String, String)> = self
            .db
            .asset_paths_of_kind(r.id, "index")
            .await?
            .into_iter()
            .filter(|p| {
                let name = index_name(p);
                fold(name).contains(&want)
                    || descriptions
                        .get(name)
                        .is_some_and(|d| d.to_lowercase().contains(&want_desc))
            })
            .map(|p| (index_name(&p).to_string(), p))
            .collect();
        found.sort_by_cached_key(|(name, _)| {
            let f = fold(name);
            (f != want, f)
        });
        let total = found.len() as u64;
        let mut hits = Vec::new();
        for (key, path) in found {
            if hits.len() == limit {
                break;
            }
            let Some(a) = self.db.get_asset(r.id, &path).await? else {
                continue;
            };
            let mut data = Vec::new();
            self.blobs_of(r)
                .open(&a.blob_sha256)
                .await?
                .read_to_end(&mut data)
                .await?;
            if let Some((name, max_version)) = index_summary(&data) {
                hits.push(Hit {
                    name,
                    max_version,
                    description: descriptions.get(&key).cloned().unwrap_or_default(),
                });
            }
        }
        Ok((hits, total))
    }

    /// Asks the upstream registry's web API, found through its `config.json`.
    async fn upstream_search(
        &self,
        r: &Repo,
        q: &str,
        limit: usize,
    ) -> anyhow::Result<(Vec<Hit>, u64)> {
        #[derive(Deserialize)]
        struct Config {
            api: Option<String>,
        }
        #[derive(Deserialize)]
        struct Found {
            name: String,
            #[serde(default)]
            max_version: String,
            #[serde(default)]
            description: Option<String>,
        }
        #[derive(Deserialize)]
        struct Meta {
            total: u64,
        }
        #[derive(Deserialize)]
        struct Results {
            crates: Vec<Found>,
            meta: Meta,
        }
        let up = r
            .settings
            .proxy
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("repository {} has no proxy settings", r.name))?;
        // (where the answer came from, its body)
        let send = |url: reqwest::Url, creds: bool| {
            let mut req = self
                .http
                .get(url)
                .header("User-Agent", concat!("goatgan/", env!("CARGO_PKG_VERSION")))
                .header("Accept", "application/json");
            if creds && !up.token.is_empty() {
                req = req.header("Authorization", &up.token);
            } else if creds && !up.username.is_empty() {
                req = req.basic_auth(&up.username, Some(&up.password));
            }
            async move {
                let resp = req.send().await?.error_for_status()?;
                let from = resp.url().clone();
                let body =
                    super::upstream::read_limited(resp, super::upstream::MAX_DOCUMENT).await?;
                anyhow::Ok((from, body))
            }
        };
        let asked = super::upstream_url(&up.url, "config.json")?;
        let (from, body) = send(asked.clone(), true).await?;
        let cfg: Config = serde_json::from_slice(&body)?;
        let api = cfg
            .api
            .ok_or_else(|| anyhow::anyhow!("the upstream registry has no web API"))?;
        let mut url = super::upstream_url(&api, "api/v1/crates")?;
        url.query_pairs_mut()
            .append_pair("q", q)
            .append_pair("per_page", &limit.to_string());
        // The `api` named by a host the upstream redirected to does not get the password.
        let (_, body) = send(url, from.origin() == asked.origin()).await?;
        let res: Results = serde_json::from_slice(&body)?;
        let hits = res
            .crates
            .into_iter()
            .map(|c| Hit {
                name: c.name,
                max_version: c.max_version,
                description: c.description.unwrap_or_default(),
            })
            .collect();
        Ok((hits, res.meta.total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params() {
        assert_eq!(
            query_params("q=serde+json&per_page=5"),
            ("serde json".into(), 5)
        );
        assert_eq!(query_params(""), (String::new(), PER_PAGE));
        assert_eq!(
            query_params("q=x&per_page=1000"),
            ("x".into(), MAX_PER_PAGE)
        );
        assert_eq!(query_params("per_page=0"), (String::new(), 1));
        assert_eq!(fold("Serde_JSON"), "serde-json");
        assert_eq!(index_name("se/rd/serde"), "serde");
    }
}
