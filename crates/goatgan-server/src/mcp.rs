//! `/mcp`: the Model Context Protocol endpoint for agents (docs/architecture.md, 13).
//!
//! Streamable HTTP without sessions. Only `Authorization: Bearer goatgan_…`
//! tokens get in; the tools call `crate::ops` like the console and REST do, so
//! permissions, audit records and console events are the same.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, JsonObject,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ServerCapabilities,
    ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Digest;

use crate::auth::{Access, Principal, TOKEN_PREFIX};
use crate::config::{CleanupPolicy, RepoKind};
use crate::http::AppState;
use crate::ops::{self, bad, conflict, forbidden, not_found, OpError, OpResult};
use crate::permissions::{Permission, RepoAction, Scope};
use crate::service::Service;

/// Most files one `libraries.delete` call removes.
const DELETE_MAX: usize = 1000;

pub fn routes(state: &AppState) -> Router<AppState> {
    let st = state.clone();
    // Host checks are for servers bound to loopback; this one answers on its
    // configured addresses and checks `Origin` against `server.baseUrl` instead.
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .disable_allowed_hosts();
    let service = StreamableHttpService::new(
        move || Ok(Mcp { st: st.clone() }),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    Router::new()
        .route_service("/mcp", service)
        .layer(middleware::from_fn_with_state(state.clone(), guard))
}

/// Admits token requests from no browser or from the server's own origin,
/// and hands the caller to the tools.
async fn guard(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    if !origin_allowed(&st.svc, req.headers()) {
        return (
            StatusCode::FORBIDDEN,
            "forbidden: Origin is not server.baseUrl",
        )
            .into_response();
    }
    if !bearer_token(req.headers()) {
        return challenge();
    }
    match crate::http::principal(&st.svc, req.headers()).await {
        Ok(Some(who)) => {
            req.extensions_mut().insert(who);
            next.run(req).await
        }
        Ok(None) => challenge(),
        Err(r) => r,
    }
}

/// No `Origin` (CLI clients) or the origin of `server.baseUrl` (DNS rebinding defence).
pub(crate) fn origin_allowed(svc: &Service, h: &HeaderMap) -> bool {
    let Some(origin) = h.get(header::ORIGIN) else {
        return true;
    };
    let want = crate::console::origin_of(&svc.endpoint.base_url());
    let got = origin.to_str().unwrap_or_default().trim_end_matches('/');
    got.eq_ignore_ascii_case(&want)
}

fn bearer_token(h: &HeaderMap) -> bool {
    h.get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| t.trim().starts_with(TOKEN_PREFIX))
}

fn challenge() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        "unauthorized: send Authorization: Bearer <goatgan_ token>",
    )
        .into_response()
}

#[derive(Clone)]
struct Mcp {
    st: AppState,
}

/// What a tool does, for its annotations and whether `mcp.destructive` hides it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Effect {
    Read,
    Change,
    Delete,
}

/// Who a tool is listed for. The call checks the named repository again.
#[derive(Clone, Copy)]
enum Gate {
    Anyone,
    SystemRead,
    SystemEdit,
    /// `system:read`, or `repo:edit` somewhere.
    Viewer,
    /// `repo:edit` somewhere.
    Editor,
    /// `repo:edit` and `write` somewhere.
    ContentEditor,
}

struct Def {
    name: &'static str,
    description: &'static str,
    effect: Effect,
    gate: Gate,
    schema: Value,
}

fn wait_prop() -> Value {
    json!({ "type": "boolean", "description": "Answer once the job has ended (at most 10 minutes) instead of with its jobId" })
}

fn policy_prop() -> Value {
    json!({ "type": "object", "description": "A cleanup policy to use instead of the repository's own settings.cleanup" })
}

fn object(props: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": required, "additionalProperties": false })
}

fn defs() -> Vec<Def> {
    use Effect::*;
    use Gate::*;
    let repo = json!({ "type": "string", "description": "Repository name" });
    vec![
        Def {
            name: "repos.list",
            description: "Repositories this token may list: name, format, kind (hosted, proxy, group), active.",
            effect: Read,
            gate: Anyone,
            schema: object(json!({}), &[]),
        },
        Def {
            name: "repos.get",
            description: "One repository's settings and storage figures.",
            effect: Read,
            gate: Viewer,
            schema: object(json!({ "name": repo }), &["name"]),
        },
        Def {
            name: "search",
            description: "Package versions in the repositories this token may list, newest change first. `query` uses the search language (e.g. `name:junit AND version:5*`); `text` is plain text in key, name or description.",
            effect: Read,
            gate: Anyone,
            schema: object(
                json!({
                    "query": { "type": "string" },
                    "text": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "offset": { "type": "integer", "minimum": 0 }
                }),
                &[],
            ),
        },
        Def {
            name: "assets.list",
            description: "One folder level of a hosted or proxy repository: sub-folders with file count and size, then files.",
            effect: Read,
            gate: Anyone,
            schema: object(
                json!({ "repo": repo, "prefix": { "type": "string", "description": "Folder such as com/acme/; empty for the top" } }),
                &["repo"],
            ),
        },
        Def {
            name: "jobs.list",
            description: "Running jobs and the last finished ones.",
            effect: Read,
            gate: SystemRead,
            schema: object(json!({}), &[]),
        },
        Def {
            name: "jobs.get",
            description: "One job; with wait, once it has ended (at most 10 minutes).",
            effect: Read,
            gate: SystemRead,
            schema: object(json!({ "jobId": { "type": "integer" }, "wait": wait_prop() }), &["jobId"]),
        },
        Def {
            name: "audit.query",
            description: "Audit records, newest first. Filters: user, actions (prefixes such as repo.), target text, since/until (Unix seconds, 2026-11-01 or an age like 7d). Page back with next as before.",
            effect: Read,
            gate: SystemRead,
            schema: object(
                json!({
                    "before": { "type": "integer" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                    "user": { "type": "string" },
                    "actions": { "type": "array", "items": { "type": "string" } },
                    "target": { "type": "string" },
                    "since": { "type": ["string", "integer"] },
                    "until": { "type": ["string", "integer"] }
                }),
                &[],
            ),
        },
        Def {
            name: "network.status",
            description: "Network mode (online, offline, auto), whether the server is offline now, and the last upstream probe.",
            effect: Read,
            gate: SystemRead,
            schema: object(json!({}), &[]),
        },
        Def {
            name: "cleanup.preview",
            description: "What a cleanup policy would remove from a repository. Removes nothing.",
            effect: Read,
            gate: ContentEditor,
            schema: object(json!({ "repo": repo, "policy": policy_prop() }), &["repo"]),
        },
        Def {
            name: "cache.invalidate",
            description: "Marks a proxy's cached files under a prefix as expired, so the next request revalidates them upstream. Starts a job.",
            effect: Change,
            gate: Editor,
            schema: object(json!({ "repo": repo, "prefix": { "type": "string" }, "wait": wait_prop() }), &["repo"]),
        },
        Def {
            name: "negativeCache.clear",
            description: "Forgets the upstream misses a proxy (or a group's proxy members) remembers.",
            effect: Change,
            gate: Editor,
            schema: object(json!({ "repo": repo }), &["repo"]),
        },
        Def {
            name: "network.probe",
            description: "Checks the upstream now and answers the network status.",
            effect: Change,
            gate: SystemEdit,
            schema: object(json!({}), &[]),
        },
        Def {
            name: "repo.setActive",
            description: "Disables (active false) or enables a repository. Files stay.",
            effect: Change,
            gate: Editor,
            schema: object(json!({ "name": repo, "active": { "type": "boolean" } }), &["name", "active"]),
        },
        Def {
            name: "rules.reload",
            description: "Reads the user rule sets in formats.extraDir again and re-applies every repository's rules.",
            effect: Change,
            gate: SystemEdit,
            schema: object(json!({}), &[]),
        },
        Def {
            name: "libraries.importArchive",
            description: "Imports a zip or tar.gz sent with REST POST /api/admin/uploads into a hosted repository. Starts a job.",
            effect: Change,
            gate: ContentEditor,
            schema: object(
                json!({ "repo": repo, "uploadId": { "type": "string" }, "strip": { "type": "integer", "minimum": 0 }, "wait": wait_prop() }),
                &["repo", "uploadId"],
            ),
        },
        Def {
            name: "libraries.importBundle",
            description: "Imports an air-gap bundle from the server's bundle folder. Starts a job.",
            effect: Change,
            gate: SystemEdit,
            schema: object(
                json!({
                    "file": { "type": "string", "description": "A part file name in the bundle folder" },
                    "repos": { "type": "array", "items": { "type": "string" } },
                    "map": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Source repository → target repository" },
                    "create": { "type": "boolean", "description": "Create missing repositories as hosted" },
                    "wait": wait_prop()
                }),
                &["file"],
            ),
        },
        Def {
            name: "libraries.prefetch",
            description: "Has a proxy fetch paths from its upstream into the cache, e.g. a dependency list ahead of time. At most 1000 paths. Starts a job.",
            effect: Change,
            gate: Editor,
            schema: object(
                json!({ "repo": repo, "paths": { "type": "array", "items": { "type": "string" }, "maxItems": 1000 }, "wait": wait_prop() }),
                &["repo", "paths"],
            ),
        },
        Def {
            name: "libraries.delete",
            description: "Deletes files in two calls. Without confirm it removes nothing and answers the files, count, bytes and a confirm value; call again with the same arguments and that confirm to delete. At most 1000 files.",
            effect: Delete,
            gate: ContentEditor,
            schema: object(
                json!({
                    "repo": repo,
                    "paths": { "type": "array", "items": { "type": "string" }, "maxItems": 1000 },
                    "prefix": { "type": "string", "description": "A folder such as com/acme/old/" },
                    "confirm": { "type": "string" }
                }),
                &["repo"],
            ),
        },
        Def {
            name: "libraries.cleanup",
            description: "Runs a cleanup policy in two calls. Without confirm it answers the plan and a confirm value; call again with that confirm to start the cleanup job.",
            effect: Delete,
            gate: ContentEditor,
            schema: object(
                json!({ "repo": repo, "policy": policy_prop(), "confirm": { "type": "string" }, "wait": wait_prop() }),
                &["repo"],
            ),
        },
    ]
}

fn tool(d: &Def) -> Tool {
    let schema: JsonObject = match &d.schema {
        Value::Object(m) => m.clone(),
        _ => JsonObject::new(),
    };
    let ann = match d.effect {
        Effect::Read => ToolAnnotations::new().read_only(true),
        Effect::Change => ToolAnnotations::new().read_only(false).destructive(false),
        Effect::Delete => ToolAnnotations::new().read_only(false).destructive(true),
    };
    Tool::new(d.name, d.description, Arc::new(schema)).with_annotations(ann)
}

fn editable_somewhere(svc: &Service, who: &Principal, write: bool) -> bool {
    let ok = |id: Option<i64>| who.may_edit(id) && (!write || who.holds_in(id, RepoAction::Write));
    ok(None) || svc.repos().iter().any(|r| ok(Some(r.id)))
}

fn listed(svc: &Service, who: &Principal, gate: Gate) -> bool {
    match gate {
        Gate::Anyone => true,
        Gate::SystemRead => who.may(Permission::SystemRead),
        Gate::SystemEdit => who.may(Permission::SystemEdit),
        Gate::Viewer => who.may(Permission::SystemRead) || editable_somewhere(svc, who, false),
        Gate::Editor => editable_somewhere(svc, who, false),
        Gate::ContentEditor => editable_somewhere(svc, who, true),
    }
}

fn need(ok: bool, what: &str) -> OpResult<()> {
    if ok {
        Ok(())
    } else {
        Err(forbidden(format!("forbidden: this needs {what}")))
    }
}

/// The repository's id; a name nobody has passes only callers with the right everywhere.
fn repo_id(svc: &Service, name: &str) -> Option<i64> {
    svc.repo(name).map(|r| r.id)
}

fn viewer(svc: &Service, who: &Principal, name: &str) -> OpResult<()> {
    need(
        who.may(Permission::SystemRead) || who.may_edit(repo_id(svc, name)),
        "the system:read or repo:edit permission",
    )
}

fn editor(svc: &Service, who: &Principal, name: &str) -> OpResult<()> {
    need(who.may_edit(repo_id(svc, name)), "the repo:edit permission")
}

fn content_editor(svc: &Service, who: &Principal, name: &str) -> OpResult<()> {
    editor(svc, who, name)?;
    need(
        who.holds_in(repo_id(svc, name), RepoAction::Write),
        "the write scope",
    )
}

/// Reads the repository's files, as a client download would.
async fn reader(svc: &Service, who: &Principal, name: &str) -> OpResult<()> {
    let ok = match svc.repo(name) {
        Some(r) => who.can(&svc.db, r.id, Access::Read).await?,
        None => who.holds_in(None, RepoAction::Read),
    };
    need(ok, "read access to the repository")
}

fn permitted(who: &Principal, p: Permission) -> OpResult<()> {
    need(who.may(p), &format!("the {} permission", p.name()))
}

fn args<T: DeserializeOwned>(a: Option<JsonObject>) -> OpResult<T> {
    serde_json::from_value(Value::Object(a.unwrap_or_default()))
        .map_err(|e| bad(format!("arguments: {e}")))
}

fn to_value<T: serde::Serialize>(v: T) -> OpResult<Value> {
    Ok(serde_json::to_value(v).map_err(anyhow::Error::from)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoArg {
    repo: String,
}

impl Mcp {
    fn destructive(&self) -> bool {
        self.st.mcp_destructive
    }

    fn offered(&self, who: &Principal, d: &Def) -> bool {
        (d.effect != Effect::Delete || self.destructive()) && listed(&self.st.svc, who, d.gate)
    }

    async fn started(&self, id: u64, wait: bool) -> OpResult<Value> {
        if !wait {
            return Ok(json!({ "jobId": id }));
        }
        match crate::admin_api::wait_for_job(&self.st, id).await {
            Ok(job) => to_value(job),
            Err(_) => Err(not_found(format!("no job {id}"))),
        }
    }

    async fn call(&self, who: &Principal, name: &str, a: Option<JsonObject>) -> OpResult<Value> {
        let Some(def) = defs().into_iter().find(|d| d.name == name) else {
            return Err(bad(format!("unknown tool {name:?}")));
        };
        if def.effect == Effect::Delete && !self.destructive() {
            return Err(forbidden(
                "forbidden: mcp.destructive is off on this server",
            ));
        }
        let svc = &self.st.svc;
        let me = who.username.as_str();
        match name {
            "repos.list" => {
                let _: Empty = args(a)?;
                let repos: Vec<Value> = crate::browse::listed_repos(&self.st, Some(who))
                    .await?
                    .iter()
                    .map(|r| {
                        json!({ "name": r.name, "format": r.format.name(), "kind": r.kind, "active": r.active })
                    })
                    .collect();
                Ok(json!({ "repos": repos }))
            }
            "repos.get" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct A {
                    name: String,
                }
                let A { name } = args(a)?;
                viewer(svc, who, &name)?;
                let r = ops::repos::get(svc, &name)?;
                to_value(crate::console::views::repo_view(svc, &r).await?)
            }
            "search" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct A {
                    #[serde(default)]
                    query: String,
                    #[serde(default)]
                    text: String,
                    limit: Option<i64>,
                    #[serde(default)]
                    offset: i64,
                }
                let q: A = args(a)?;
                let (limit, offset) = crate::browse::page_bounds(q.limit, q.offset);
                match crate::browse::search(&self.st, Some(who), &q.query, &q.text, limit, offset)
                    .await?
                {
                    Ok(found) => to_value(found),
                    Err(e) => Err(bad(format!(
                        "query: {} (characters {}..{})",
                        e.error, e.start, e.end
                    ))),
                }
            }
            "assets.list" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct A {
                    repo: String,
                    #[serde(default)]
                    prefix: String,
                }
                let A { repo, prefix } = args(a)?;
                reader(svc, who, &repo).await?;
                // A client read, so a disabled repository refuses it.
                if let Some(r) = svc.repo(&repo) {
                    ops::repo_active::require_active(&r)?;
                }
                ops::repos::list_folder(svc, &repo, &prefix).await
            }
            "jobs.list" => {
                let _: Empty = args(a)?;
                permitted(who, Permission::SystemRead)?;
                Ok(json!({ "jobs": svc.jobs.list() }))
            }
            "jobs.get" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields, rename_all = "camelCase")]
                struct A {
                    job_id: u64,
                    #[serde(default)]
                    wait: bool,
                }
                let A { job_id, wait } = args(a)?;
                permitted(who, Permission::SystemRead)?;
                if !wait {
                    return to_value(
                        svc.jobs
                            .get(job_id)
                            .ok_or_else(|| not_found(format!("no job {job_id}")))?,
                    );
                }
                self.started(job_id, true).await
            }
            "audit.query" => {
                permitted(who, Permission::SystemRead)?;
                to_value(ops::audit::query(svc, args(a)?).await?)
            }
            "network.status" => {
                let _: Empty = args(a)?;
                permitted(who, Permission::SystemRead)?;
                to_value(svc.net.status())
            }
            "cleanup.preview" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct A {
                    repo: String,
                    policy: Option<CleanupPolicy>,
                }
                let A { repo, policy } = args(a)?;
                content_editor(svc, who, &repo)?;
                ops::cleanup::preview(svc, &repo, policy).await
            }
            "cache.invalidate" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct A {
                    repo: String,
                    #[serde(default)]
                    prefix: String,
                    #[serde(default)]
                    wait: bool,
                }
                let A { repo, prefix, wait } = args(a)?;
                editor(svc, who, &repo)?;
                let id = ops::imports::cache_invalidate(svc, me, &repo, &prefix).await?;
                self.started(id, wait).await
            }
            "negativeCache.clear" => {
                let RepoArg { repo } = args(a)?;
                editor(svc, who, &repo)?;
                let removed = ops::repos::clear_negative(svc, me, &repo).await?;
                Ok(json!({ "removed": removed }))
            }
            "network.probe" => {
                let _: Empty = args(a)?;
                permitted(who, Permission::SystemEdit)?;
                svc.net.probe().await;
                to_value(svc.net.status())
            }
            "repo.setActive" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct A {
                    name: String,
                    active: bool,
                }
                let A { name, active } = args(a)?;
                editor(svc, who, &name)?;
                ops::repo_active::set_active(svc, me, &name, active).await?;
                Ok(json!({ "name": name, "active": active }))
            }
            "rules.reload" => {
                let _: Empty = args(a)?;
                permitted(who, Permission::SystemEdit)?;
                to_value(ops::rules::reload(svc, me).await?)
            }
            "libraries.importArchive" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields, rename_all = "camelCase")]
                struct A {
                    repo: String,
                    upload_id: String,
                    #[serde(default)]
                    strip: usize,
                    #[serde(default)]
                    wait: bool,
                }
                let A {
                    repo,
                    upload_id,
                    strip,
                    wait,
                } = args(a)?;
                content_editor(svc, who, &repo)?;
                let id = ops::imports::import_archive(svc, me, &repo, &upload_id, strip).await?;
                self.started(id, wait).await
            }
            "libraries.importBundle" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct A {
                    file: String,
                    #[serde(default)]
                    repos: Vec<String>,
                    #[serde(default)]
                    map: std::collections::BTreeMap<String, String>,
                    #[serde(default)]
                    create: bool,
                    #[serde(default)]
                    wait: bool,
                }
                let A {
                    file,
                    repos,
                    map,
                    create,
                    wait,
                } = args(a)?;
                permitted(who, Permission::SystemEdit)?;
                need(who.holds(Scope::Write), "the write scope")?;
                if create {
                    permitted(who, Permission::RepoCreate)?;
                }
                // Only files in the bundle folder: a server path reaches its configuration.
                let id = ops::bundles::import(
                    svc,
                    me,
                    ops::bundles::ImportArgs {
                        file: Some(file),
                        path: None,
                        repos,
                        map,
                        create,
                    },
                )
                .await?;
                self.started(id, wait).await
            }
            "libraries.prefetch" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct A {
                    repo: String,
                    paths: Vec<String>,
                    #[serde(default)]
                    wait: bool,
                }
                let A { repo, paths, wait } = args(a)?;
                reader(svc, who, &repo).await?;
                editor(svc, who, &repo)?;
                let id = ops::imports::prefetch(svc, me, &repo, paths).await?;
                self.started(id, wait).await
            }
            "libraries.delete" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct A {
                    repo: String,
                    #[serde(default)]
                    paths: Vec<String>,
                    #[serde(default)]
                    prefix: String,
                    confirm: Option<String>,
                }
                let A {
                    repo,
                    paths,
                    prefix,
                    confirm,
                } = args(a)?;
                content_editor(svc, who, &repo)?;
                let targets = delete_targets(svc, &repo, paths, &prefix).await?;
                let fp = fingerprint(&targets);
                let Some(confirm) = confirm else {
                    let bytes: i64 = targets.iter().map(|t| t.size).sum();
                    let files: Vec<Value> = targets
                        .iter()
                        .map(|t| json!({ "path": t.path, "size": t.size }))
                        .collect();
                    return Ok(json!({
                        "repo": repo, "files": files, "count": targets.len(),
                        "bytes": bytes, "confirm": fp,
                    }));
                };
                if confirm.trim() != fp {
                    return Err(conflict(
                        "the files changed since the preview, or the arguments differ; call again without confirm",
                    ));
                }
                let mut removed = 0;
                for t in &targets {
                    removed += ops::repos::delete_assets(svc, me, &repo, &t.path).await?;
                }
                Ok(json!({ "repo": repo, "removed": removed }))
            }
            "libraries.cleanup" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct A {
                    repo: String,
                    policy: Option<CleanupPolicy>,
                    confirm: Option<String>,
                    #[serde(default)]
                    wait: bool,
                }
                let A {
                    repo,
                    policy,
                    confirm,
                    wait,
                } = args(a)?;
                content_editor(svc, who, &repo)?;
                let (plan, fp) =
                    ops::cleanup::preview_fingerprint(svc, &repo, policy.clone()).await?;
                let Some(confirm) = confirm else {
                    return Ok(json!({ "plan": plan, "confirm": fp }));
                };
                if confirm.trim() != fp {
                    return Err(conflict(
                        "the plan changed since the preview, or the arguments differ; call again without confirm",
                    ));
                }
                let id = ops::cleanup::run(svc, me, &repo, policy).await?;
                self.started(id, wait).await
            }
            _ => Err(bad(format!("unknown tool {name:?}"))),
        }
    }
}

struct Target {
    path: String,
    sha256: String,
    size: i64,
}

/// The files `libraries.delete` would remove, sorted by path.
async fn delete_targets(
    svc: &Service,
    repo: &str,
    paths: Vec<String>,
    prefix: &str,
) -> OpResult<Vec<Target>> {
    let r = ops::repos::get(svc, repo)?;
    if r.kind == RepoKind::Group {
        return Err(bad("a group stores no files; delete from its members"));
    }
    let mut out = Vec::new();
    match (paths.is_empty(), prefix.trim().is_empty()) {
        (false, true) => {
            if paths.len() > DELETE_MAX {
                return Err(bad(format!("at most {DELETE_MAX} paths at a time")));
            }
            for p in paths {
                let p = p.trim().trim_start_matches('/').to_string();
                if !crate::service::valid_path(&p) {
                    return Err(bad(format!("invalid path {p:?}")));
                }
                let a = svc
                    .db
                    .get_asset(r.id, &p)
                    .await?
                    .ok_or_else(|| not_found(format!("no file {p:?} in {repo}")))?;
                out.push(Target {
                    path: a.path,
                    sha256: a.blob_sha256,
                    size: a.size,
                });
            }
            out.sort_by(|a, b| a.path.cmp(&b.path));
            out.dedup_by(|a, b| a.path == b.path);
        }
        (true, false) => {
            let folder = ops::repos::folder(prefix)?;
            let found = svc.db.list_assets(r.id, &folder).await?;
            if found.is_empty() {
                return Err(not_found(format!("nothing under {folder:?}")));
            }
            if found.len() > DELETE_MAX {
                return Err(bad(format!(
                    "{} files under {folder:?}; at most {DELETE_MAX} at a time, so narrow the folder",
                    found.len()
                )));
            }
            out = found
                .into_iter()
                .map(|a| Target {
                    path: a.path,
                    sha256: a.blob_sha256,
                    size: a.size,
                })
                .collect();
            out.sort_by(|a, b| a.path.cmp(&b.path));
        }
        _ => return Err(bad("give either paths or a non-empty prefix")),
    }
    Ok(out)
}

fn fingerprint(targets: &[Target]) -> String {
    let mut h = sha2::Sha256::new();
    for t in targets {
        h.update(format!("{}\t{}\n", t.path, t.sha256));
    }
    hex::encode(h.finalize())
}

fn caller(ctx: &RequestContext<RoleServer>) -> Result<Principal, ErrorData> {
    ctx.extensions
        .get::<axum::http::request::Parts>()
        .and_then(|p| p.extensions.get::<Principal>())
        .cloned()
        .ok_or_else(|| ErrorData::internal_error("no caller on the request", None))
}

fn error_result(e: OpError) -> CallToolResult {
    CallToolResult::structured_error(json!({ "error": e.message, "code": e.code.as_str() }))
}

const OPENAPI_URI: &str = "goatgan://openapi.json";
const BUILTIN_PREFIX: &str = "goatgan://formats/builtin/";
const EXTRA_PREFIX: &str = "goatgan://formats/extra/";

/// `(name, yaml)` of the built-in rule sets.
fn builtin_rules() -> Vec<(String, &'static str)> {
    goatgan_formats::BUILTIN_RULES
        .iter()
        .filter_map(|y| {
            let name = y
                .lines()
                .find_map(|l| l.strip_prefix("name:"))?
                .trim()
                .trim_matches('"')
                .to_string();
            Some((name, *y))
        })
        .collect()
}

/// File names of the user rule sets in `formats.extraDir`.
fn extra_rule_files(svc: &Service) -> Vec<String> {
    let Some(dir) = svc.site().and_then(|s| s.formats_dir.clone()) else {
        return Vec::new();
    };
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with(".yaml") || n.ends_with(".yml"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

impl ServerHandler for Mcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new("goatgan", env!("CARGO_PKG_VERSION")))
        .with_instructions(
            "Goatgan Repo artifact repository. Tools mirror the management console; \
             what a token may call follows its owner's role and scopes. Jobs answer a jobId; \
             pass wait to get the finished job. File contents are not sent over MCP.",
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let who = caller(&ctx)?;
        let tools = defs()
            .iter()
            .filter(|d| self.offered(&who, d))
            .map(tool)
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let who = caller(&ctx)?;
        let res = match self.call(&who, &request.name, request.arguments).await {
            Ok(v) => CallToolResult::structured(v),
            Err(e) => error_result(e),
        };
        Ok(res.into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        caller(&ctx)?;
        let mut out = vec![Resource::new(OPENAPI_URI, "openapi.json")
            .with_description("The REST API (OpenAPI 3.1)")
            .with_mime_type("application/json")];
        for (name, _) in builtin_rules() {
            out.push(
                Resource::new(
                    format!("{BUILTIN_PREFIX}{name}.yaml"),
                    format!("{name}.yaml"),
                )
                .with_description("Built-in rule set")
                .with_mime_type("application/yaml"),
            );
        }
        for f in extra_rule_files(&self.st.svc) {
            out.push(
                Resource::new(format!("{EXTRA_PREFIX}{f}"), f)
                    .with_description("User rule set in formats.extraDir")
                    .with_mime_type("application/yaml"),
            );
        }
        Ok(ListResourcesResult::with_all_items(out))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        caller(&ctx)?;
        let uri = request.uri.as_str();
        let (text, mime) = if uri == OPENAPI_URI {
            (crate::openapi::json().to_string(), "application/json")
        } else if let Some(name) = uri
            .strip_prefix(BUILTIN_PREFIX)
            .and_then(|n| n.strip_suffix(".yaml"))
        {
            let yaml = builtin_rules()
                .into_iter()
                .find(|(n, _)| n == name)
                .map(|(_, y)| y.to_string());
            (yaml.ok_or_else(|| not_a_resource(uri))?, "application/yaml")
        } else if let Some(file) = uri.strip_prefix(EXTRA_PREFIX) {
            // Only names the folder listing offers, so no path leaves the folder.
            if !extra_rule_files(&self.st.svc).iter().any(|f| f == file) {
                return Err(not_a_resource(uri));
            }
            let dir = self
                .st
                .svc
                .site()
                .and_then(|s| s.formats_dir.clone())
                .ok_or_else(|| not_a_resource(uri))?;
            let text = std::fs::read_to_string(dir.join(file))
                .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
            (text, "application/yaml")
        } else {
            return Err(not_a_resource(uri));
        };
        let contents = ResourceContents::TextResourceContents {
            uri: uri.to_string(),
            mime_type: Some(mime.into()),
            text,
            meta: None,
        };
        Ok(ReadResourceResult::new(vec![contents]).into())
    }
}

fn not_a_resource(uri: &str) -> ErrorData {
    ErrorData::resource_not_found(format!("no resource {uri}"), None)
}
