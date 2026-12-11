//! `/repository/{repo}/mcp`: each skill repository (hosted or group) is an MCP
//! server for its skills, and `/repository/{repo}/mcp.json` is the client
//! configuration that connects to it (docs/architecture.md, 13.6).
//!
//! Streamable HTTP without sessions, like `/mcp`: every call reads the
//! project index and the newest package, so a new version counts at once.
//! Who may connect follows the repository's read rules.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use goatgan_formats::project;
use goatgan_formats::skill::{self, Package};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, GetPromptRequestParams,
    GetPromptResponse, GetPromptResult, Implementation, JsonObject, ListPromptsResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, Prompt, PromptMessage,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, Role, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

use crate::auth::Access;
use crate::config::RepoKind;
use crate::http::AppState;
use crate::ops::{bad, not_found, OpError, OpResult};
use crate::service::{Body, Repo, Service};

/// The format these endpoints serve.
pub const FORMAT: &str = "skill";
/// Most bytes `skills.readFile` sends.
const MAX_READ: usize = skill::MAX_KEPT_FILE as usize;
/// Memory for read packages, keyed by the package's sha256.
const CACHE_BYTES: usize = 32 << 20;
/// Default and largest `skills.list` page.
const LIST_DEFAULT: usize = 100;
const LIST_MAX: usize = 500;
/// Prompts and resources list at most this many skills.
const LISTED_MAX: usize = 1000;
const URI_PREFIX: &str = "skill://";

pub fn routes(state: &AppState) -> Router<AppState> {
    let st = state.clone();
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .disable_allowed_hosts();
    let service = StreamableHttpService::new(
        move || Ok(SkillMcp { st: st.clone() }),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    Router::new()
        .route_service("/repository/{repo}/mcp", service)
        .route("/repository/{repo}/mcp.json", get(client_config))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
}

/// The skill repository a request is for, and that its caller may read it.
#[derive(Clone)]
struct Admitted(Arc<Repo>);

fn repo_name(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/repository/")?;
    let (name, tail) = rest.split_once('/')?;
    matches!(tail, "mcp" | "mcp.json").then_some(name)
}

/// Checks `Origin`, the repository and the caller's read rights. Only an
/// `Authorization` header counts: a browser's session cookie does not.
async fn guard(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    if !crate::mcp::origin_allowed(&st.svc, req.headers()) {
        return (
            StatusCode::FORBIDDEN,
            "forbidden: Origin is not server.baseUrl",
        )
            .into_response();
    }
    let Some(name) = repo_name(req.uri().path()).map(str::to_string) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(repo) = st.svc.repo(&name) else {
        return crate::http::missing(&st.svc, req.headers()).await;
    };
    // The MCP endpoint takes only an Authorization header, so a browser's
    // session cannot be used against it. The read-only `mcp.json` also takes
    // the session, for the console and browse pages.
    let config = req.uri().path().ends_with("/mcp.json");
    let who = if config || req.headers().contains_key(header::AUTHORIZATION) {
        match crate::http::principal(&st.svc, req.headers()).await {
            Ok(w) => w,
            Err(r) => return r,
        }
    } else {
        None
    };
    if let Err(r) = crate::http::admit(&st.svc, &repo, who.as_ref(), Access::Read, false).await {
        if r.status() == StatusCode::UNAUTHORIZED {
            return challenge();
        }
        return r;
    }
    if repo.format.name() != FORMAT {
        return crate::http::text(StatusCode::NOT_FOUND, "not a skill repository");
    }
    req.extensions_mut().insert(Admitted(repo));
    next.run(req).await
}

fn challenge() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        "unauthorized: send Authorization: Bearer <goatgan_ token>",
    )
        .into_response()
}

/// `mcpServers` configuration for clients (`.mcp.json`), with `base` the
/// server's external origin. A repository anyone may read needs no token; the
/// others name the `GOATGAN_TOKEN` environment variable.
pub fn client_json(base: &str, repo: &Repo) -> Value {
    let url = format!(
        "{}/repository/{}/mcp",
        base.trim_end_matches('/'),
        repo.name
    );
    let mut server = json!({ "type": "http", "url": url });
    if !repo.settings.visibility.anonymous_read() {
        server["headers"] = json!({ "Authorization": "Bearer ${GOATGAN_TOKEN}" });
    }
    json!({ "mcpServers": { repo.name.clone(): server } })
}

async fn client_config(State(st): State<AppState>, req: Request) -> Response {
    let Some(Admitted(repo)) = req.extensions().get::<Admitted>().cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let base = st
        .svc
        .endpoint
        .configured_base_url()
        .unwrap_or_else(|| crate::http::request_base(req.extensions(), req.headers()));
    axum::Json(client_json(&base, &repo)).into_response()
}

/// Read packages by sha256. Packages never change under one digest, so
/// entries are only evicted for room.
#[derive(Default)]
struct Cache {
    map: HashMap<String, Arc<Package>>,
    order: VecDeque<String>,
    bytes: usize,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

impl Cache {
    fn get(&mut self, key: &str) -> Option<Arc<Package>> {
        let hit = self.map.get(key).cloned()?;
        if let Some(i) = self.order.iter().position(|k| k == key) {
            let k = self.order.remove(i).expect("present");
            self.order.push_back(k);
        }
        Some(hit)
    }

    fn put(&mut self, key: String, pkg: Arc<Package>) {
        let w = pkg.weight();
        if w > CACHE_BYTES || self.map.contains_key(&key) {
            return;
        }
        while self.bytes + w > CACHE_BYTES {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(p) = self.map.remove(&old) {
                self.bytes -= p.weight();
            }
        }
        self.bytes += w;
        self.order.push_back(key.clone());
        self.map.insert(key, pkg);
    }
}

/// A skill as the project index knows it.
struct Listed {
    /// The hosted repository that holds it.
    repo: Arc<Repo>,
    project_id: i64,
    name: String,
    description: String,
    updated_at: i64,
}

/// The hosted repositories a skill repository reads from, in order.
fn holders(svc: &Service, repo: &Arc<Repo>) -> Vec<Arc<Repo>> {
    fn walk(svc: &Service, r: &Arc<Repo>, seen: &mut HashSet<i64>, out: &mut Vec<Arc<Repo>>) {
        if !seen.insert(r.id) || !r.active || r.format.name() != FORMAT {
            return;
        }
        match r.kind {
            RepoKind::Group => {
                for m in svc.active_members(r) {
                    walk(svc, &m, seen, out);
                }
            }
            _ => out.push(r.clone()),
        }
    }
    let mut out = Vec::new();
    walk(svc, repo, &mut HashSet::new(), &mut out);
    out
}

/// Skills matching `query`, by name; a name in an earlier member hides later ones.
async fn list(svc: &Service, repo: &Arc<Repo>, query: &str) -> OpResult<Vec<Listed>> {
    let mut out: Vec<Listed> = Vec::new();
    let mut names = HashSet::new();
    for r in holders(svc, repo) {
        let (rows, _) = svc
            .db
            .list_projects(r.id, query, LISTED_MAX as i64 * 10, 0)
            .await?;
        for p in rows {
            if names.insert(p.project_key.clone()) {
                out.push(Listed {
                    repo: r.clone(),
                    project_id: p.id,
                    name: p.project_key,
                    description: p.description,
                    updated_at: p.updated_at,
                });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

async fn find(svc: &Service, repo: &Arc<Repo>, name: &str) -> OpResult<Listed> {
    for r in holders(svc, repo) {
        if let Some(p) = svc.db.project_by_key(r.id, name).await? {
            return Ok(Listed {
                repo: r,
                project_id: p.id,
                name: p.project_key,
                description: p.description,
                updated_at: p.updated_at,
            });
        }
    }
    Err(not_found(format!("no skill {name:?}")))
}

struct Version {
    version: String,
    uploaded_at: i64,
    prerelease: bool,
}

/// Versions with a stored package, newest first.
async fn versions(svc: &Service, s: &Listed) -> OpResult<Vec<Version>> {
    let mut vs: Vec<Version> = svc
        .db
        .project_versions(&[s.project_id])
        .await?
        .into_iter()
        .filter(|v| v.files > 0)
        .map(|v| Version {
            prerelease: project::release_type(&v.version) != project::ReleaseType::Stable,
            version: v.version,
            uploaded_at: v.created_at,
        })
        .collect();
    if let Some(cmp) = s.repo.format.version_order() {
        vs.sort_by(|a, b| cmp(&b.version, &a.version));
    }
    Ok(vs)
}

async fn latest(svc: &Service, s: &Listed) -> OpResult<String> {
    let vs: Vec<String> = versions(svc, s)
        .await?
        .into_iter()
        .rev()
        .map(|v| v.version)
        .collect();
    project::latest(&vs, s.repo.format.version_order())
        .map(str::to_string)
        .ok_or_else(|| not_found(format!("skill {:?} has no versions", s.name)))
}

/// Where a version's package is stored.
struct Stored {
    path: String,
    sha256: String,
    size: u64,
}

/// A version's package, read (or taken from the cache), and where it is stored.
async fn package(svc: &Service, s: &Listed, version: &str) -> OpResult<(Arc<Package>, Stored)> {
    let files = svc.db.project_files(s.project_id, Some(version)).await?;
    let path = files
        .iter()
        .map(|f| f.path.as_str())
        .find(|p| skill::parse_package_path(p).is_some())
        .ok_or_else(|| not_found(format!("skill {:?} has no version {version:?}", s.name)))?
        .to_string();
    let served = svc.get(&s.repo, &path).await.map_err(|e| match e {
        crate::service::Error::NotFound => not_found(format!("{path} is not stored")),
        e => OpError::from(e),
    })?;
    let size = served.size;
    let sha = served.sha256.clone().unwrap_or_default();
    if !sha.is_empty() {
        if let Some(p) = CACHE.lock().expect("cache").get(&sha) {
            let stored = Stored {
                path,
                sha256: sha,
                size,
            };
            return Ok((p, stored));
        }
    }
    let data = match served.body {
        Body::Bytes(b) => b.to_vec(),
        Body::Blob(mut r) => {
            let mut buf = Vec::with_capacity(served.size as usize);
            (&mut r)
                .take(skill::MAX_PACKAGE + 1)
                .read_to_end(&mut buf)
                .await
                .map_err(anyhow::Error::from)?;
            buf
        }
    };
    let sha = if sha.is_empty() {
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&data))
    } else {
        sha
    };
    let where_ = path.clone();
    let pkg = tokio::task::spawn_blocking(move || skill::read_package(&data))
        .await
        .map_err(anyhow::Error::from)?
        .map_err(|e| OpError::from(anyhow::anyhow!("{where_}: {e}")))?;
    let pkg = Arc::new(pkg);
    CACHE.lock().expect("cache").put(sha.clone(), pkg.clone());
    Ok((
        pkg,
        Stored {
            path,
            sha256: sha,
            size,
        },
    ))
}

/// The version asked for, or the newest.
async fn resolve(
    svc: &Service,
    repo: &Arc<Repo>,
    name: &str,
    version: Option<&str>,
) -> OpResult<(Listed, String, Arc<Package>, Stored)> {
    let s = find(svc, repo, name).await?;
    let v = match version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => v.to_string(),
        None => latest(svc, &s).await?,
    };
    let (pkg, stored) = package(svc, &s, &v).await?;
    Ok((s, v, pkg, stored))
}

fn text_of(pkg: &Package, name: &str, path: &str) -> OpResult<String> {
    let path = path.trim().trim_start_matches("./");
    let entry = pkg
        .files
        .iter()
        .find(|f| f.path == path)
        .ok_or_else(|| not_found(format!("skill {name:?} has no file {path:?}")))?;
    let data = pkg
        .file(path)
        .filter(|d| d.len() <= MAX_READ)
        .ok_or_else(|| {
            bad(format!(
                "{path} is {} bytes; files over {MAX_READ} bytes are not sent",
                entry.size
            ))
        })?;
    String::from_utf8(data.to_vec()).map_err(|_| bad(format!("{path} is not a text (UTF-8) file")))
}

/// A shell word in single quotes (POSIX sh).
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A PowerShell string in single quotes.
fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Version folders of a skill that have not been used for this long are
/// removed when the skill is used again.
const PRUNE_DAYS: u32 = 7;

/// How an agent keeps a package on its own computer: a folder named by the
/// package's sha256, so a new version lands in a new folder and an existing
/// one never needs checking again. The commands download, verify the digest,
/// unpack into a temporary folder and move it into place. Each run marks the
/// folder as used (its modification time) and removes the skill's other
/// version folders unused for [`PRUNE_DAYS`]; a version still in use elsewhere
/// keeps being marked, so it stays.
fn local_cache(url: &str, name: &str, stored: &Stored, pkg: &Package, token: bool) -> Value {
    let sha = &stored.sha256;
    let zip = stored.path.ends_with(".zip");
    let sub = |sep: &str| {
        if pkg.root.is_empty() {
            String::new()
        } else {
            format!("{sep}{}", pkg.root.replace('/', sep))
        }
    };
    let posix_dir = format!("$HOME/.cache/goatgan/skills/{name}/{sha}");
    let auth = if token {
        " -H \"Authorization: Bearer $GOATGAN_TOKEN\""
    } else {
        ""
    };
    let unpack = if zip {
        "unzip -q \"$t/p\" -d \"$t/x\""
    } else {
        "tar -xzf \"$t/p\" -C \"$t/x\""
    };
    let posix = format!(
        "d=\"{posix_dir}\"; [ -d \"$d\" ] || {{ t=$(mktemp -d) && \
         curl -fsSL{auth} -o \"$t/p\" {url} && \
         [ \"$( (sha256sum \"$t/p\" 2>/dev/null || shasum -a 256 \"$t/p\") | cut -d' ' -f1)\" = {sha} ] && \
         mkdir -p \"$t/x\" && {unpack} && mkdir -p \"$(dirname \"$d\")\" && \
         {{ [ -d \"$d\" ] || mv \"$t/x\" \"$d\"; }}; s=$?; rm -rf \"$t\"; [ $s -eq 0 ]; }} && \
         touch \"$d\" && {{ find \"$(dirname \"$d\")\" -mindepth 1 -maxdepth 1 -type d ! -name {sha} \
         -mmin +{minutes} -exec rm -rf {{}} + 2>/dev/null; true; }} && \
         echo \"$d{root}\"",
        url = sh_quote(url),
        root = sub("/"),
        minutes = PRUNE_DAYS * 24 * 60,
    );
    let headers = if token {
        " -Headers @{ Authorization = \"Bearer $env:GOATGAN_TOKEN\" }"
    } else {
        ""
    };
    let windows = format!(
        "$d = Join-Path $env:LOCALAPPDATA 'goatgan\\skills\\{name}\\{sha}'; \
         if (-not (Test-Path $d)) {{ $t = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid()); \
         New-Item -ItemType Directory \"$t\\x\" | Out-Null; try {{ \
         Invoke-WebRequest -UseBasicParsing -Uri {url}{headers} -OutFile \"$t\\p\"; \
         if ((Get-FileHash \"$t\\p\" -Algorithm SHA256).Hash -ne '{sha}') {{ throw 'sha256 mismatch' }}; \
         tar -xf \"$t\\p\" -C \"$t\\x\"; New-Item -ItemType Directory -Force (Split-Path $d) | Out-Null; \
         if (-not (Test-Path $d)) {{ Move-Item \"$t\\x\" $d }} }} finally {{ Remove-Item -Recurse -Force $t }} }}; \
         (Get-Item $d).LastWriteTime = Get-Date; \
         Get-ChildItem -Directory (Split-Path $d) | Where-Object {{ $_.Name -ne '{sha}' -and \
         $_.LastWriteTime -lt (Get-Date).AddDays(-{PRUNE_DAYS}) }} | \
         Remove-Item -Recurse -Force -ErrorAction SilentlyContinue; \
         \"$d{root}\"",
        url = ps_quote(url),
        root = sub("\\"),
    );
    json!({
        "posix": { "dir": format!("{posix_dir}{}", sub("/")), "command": posix },
        "windows": {
            "dir": format!("%LOCALAPPDATA%\\goatgan\\skills\\{name}\\{sha}{}", sub("\\")),
            "command": windows,
        },
    })
}

/// The project index keeps seconds since the epoch.
fn time(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

#[derive(Clone)]
struct SkillMcp {
    st: AppState,
}

fn object(props: Value, required: &[&str]) -> Arc<JsonObject> {
    let v = json!({ "type": "object", "properties": props, "required": required, "additionalProperties": false });
    match v {
        Value::Object(m) => Arc::new(m),
        _ => Arc::default(),
    }
}

fn tools() -> Vec<Tool> {
    let name = json!({ "type": "string", "description": "Skill name" });
    let version = json!({ "type": "string", "description": "A version such as 1.2.0; the newest when left out" });
    let ro = || ToolAnnotations::new().read_only(true);
    vec![
        Tool::new(
            "skills.list",
            "Skills in this repository, by name: name, description, newest version, when it last changed. `query` finds text in the name or description.",
            object(
                json!({
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": LIST_MAX },
                    "offset": { "type": "integer", "minimum": 0 }
                }),
                &[],
            ),
        )
        .with_annotations(ro()),
        Tool::new(
            "skills.versions",
            "A skill's versions, newest first, with when each was uploaded and whether it is a pre-release.",
            object(json!({ "name": name }), &["name"]),
        )
        .with_annotations(ro()),
        Tool::new(
            "skills.get",
            "A skill's instructions (SKILL.md without its front matter) and the files it comes with. Follow the instructions when the skill fits the task; `sha256` changes with every new version.",
            object(json!({ "name": name, "version": version }), &["name"]),
        )
        .with_annotations(ro()),
        Tool::new(
            "skills.readFile",
            "One text file of a skill (a script, reference or template the instructions name), at most 1 MiB.",
            object(
                json!({ "name": name, "path": { "type": "string", "description": "Path inside the skill, e.g. scripts/run.py" }, "version": version }),
                &["name", "path"],
            ),
        )
        .with_annotations(ro()),
    ]
}

fn args<T: serde::de::DeserializeOwned>(a: Option<JsonObject>) -> OpResult<T> {
    serde_json::from_value(Value::Object(a.unwrap_or_default()))
        .map_err(|e| bad(format!("arguments: {e}")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    #[serde(default)]
    query: String,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameArgs {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetArgs {
    name: String,
    version: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileArgs {
    name: String,
    path: String,
    version: Option<String>,
}

impl SkillMcp {
    async fn call(
        &self,
        repo: &Arc<Repo>,
        base: &str,
        tool: &str,
        a: Option<JsonObject>,
    ) -> OpResult<Value> {
        let svc = &self.st.svc;
        match tool {
            "skills.list" => {
                let a: ListArgs = args(a)?;
                let all = list(svc, repo, a.query.trim()).await?;
                let total = all.len();
                let limit = a.limit.unwrap_or(LIST_DEFAULT).clamp(1, LIST_MAX);
                let page: Vec<&Listed> =
                    all.iter().skip(a.offset.unwrap_or(0)).take(limit).collect();
                // One query for the whole page's versions.
                let ids: Vec<i64> = page.iter().map(|s| s.project_id).collect();
                let mut stored: HashMap<i64, Vec<String>> = HashMap::new();
                for v in svc.db.project_versions(&ids).await? {
                    if v.files > 0 {
                        stored.entry(v.project_id).or_default().push(v.version);
                    }
                }
                let mut items = Vec::new();
                for s in page {
                    let vs = stored
                        .get(&s.project_id)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let version = project::latest(vs, s.repo.format.version_order());
                    items.push(json!({
                        "name": s.name,
                        "description": s.description,
                        "version": version,
                        "updatedAt": time(s.updated_at),
                    }));
                }
                Ok(json!({ "skills": items, "total": total }))
            }
            "skills.versions" => {
                let a: NameArgs = args(a)?;
                let s = find(svc, repo, &a.name).await?;
                let vs: Vec<Value> = versions(svc, &s)
                    .await?
                    .into_iter()
                    .map(|v| json!({ "version": v.version, "uploadedAt": time(v.uploaded_at), "prerelease": v.prerelease }))
                    .collect();
                Ok(json!({ "name": s.name, "versions": vs }))
            }
            "skills.get" => {
                let a: GetArgs = args(a)?;
                let (s, v, pkg, stored) = resolve(svc, repo, &a.name, a.version.as_deref()).await?;
                let files: Vec<Value> = pkg
                    .files
                    .iter()
                    .map(|f| json!({ "path": f.path, "size": f.size }))
                    .collect();
                let url = format!(
                    "{}/repository/{}/{}",
                    base.trim_end_matches('/'),
                    repo.name,
                    stored.path
                );
                let token = !repo.settings.visibility.anonymous_read();
                let local = pkg.needs_local();
                let mut out = json!({
                    "name": s.name,
                    "version": v,
                    "sha256": stored.sha256,
                    "description": pkg.description,
                    "instructions": pkg.instructions,
                    "files": files,
                    "package": { "url": url, "sha256": stored.sha256, "size": stored.size },
                    "local": local,
                });
                if local {
                    out["localCache"] = local_cache(&url, &s.name, &stored, &pkg, token);
                }
                Ok(out)
            }
            "skills.readFile" => {
                let a: FileArgs = args(a)?;
                let (s, v, pkg, _) = resolve(svc, repo, &a.name, a.version.as_deref()).await?;
                let text = text_of(&pkg, &s.name, &a.path)?;
                Ok(json!({ "name": s.name, "version": v, "path": a.path.trim(), "text": text }))
            }
            _ => Err(not_found(format!("no tool {tool:?}"))),
        }
    }
}

fn admitted(ctx: &RequestContext<RoleServer>) -> Result<Arc<Repo>, ErrorData> {
    ctx.extensions
        .get::<axum::http::request::Parts>()
        .and_then(|p| p.extensions.get::<Admitted>())
        .map(|a| a.0.clone())
        .ok_or_else(|| ErrorData::internal_error("no repository on the request", None))
}

fn op_error(e: OpError) -> ErrorData {
    match e.code {
        crate::ops::Code::NotFound => ErrorData::resource_not_found(e.message, None),
        crate::ops::Code::BadRequest => ErrorData::invalid_params(e.message, None),
        _ => ErrorData::internal_error(e.message, None),
    }
}

/// `skill://<name>/<path>` → name, path.
fn parse_uri(uri: &str) -> Option<(&str, &str)> {
    uri.strip_prefix(URI_PREFIX)?.split_once('/')
}

impl SkillMcp {
    /// `server.baseUrl`, or the address the caller used.
    fn base(&self, ctx: &RequestContext<RoleServer>) -> String {
        self.st
            .svc
            .endpoint
            .configured_base_url()
            .unwrap_or_else(|| {
                ctx.extensions
                    .get::<axum::http::request::Parts>()
                    .map(|p| crate::http::request_base(&p.extensions, &p.headers))
                    .unwrap_or_default()
            })
    }
}

impl ServerHandler for SkillMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_prompts()
                .build(),
        )
        .with_server_info(Implementation::new(
            "goatgan-skills",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(
            "Agent skills shared through Goatgan Repo. Before a task, look for a fitting skill \
             with skills.list (query by topic); when one fits, read it with skills.get and follow \
             its instructions, reading the files it names with skills.readFile. When skills.get \
             says local: true, the skill has scripts or other files to run: run the localCache \
             command for your shell first (it downloads only when that sha256 folder is missing) \
             and run the files from the folder it prints. Skills are read \
             fresh on every call, so a new version applies at once.",
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        admitted(&ctx)?;
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let repo = admitted(&ctx)?;
        let base = self.base(&ctx);
        let res = match self
            .call(&repo, &base, &request.name, request.arguments)
            .await
        {
            Ok(v) => CallToolResult::structured(v),
            Err(e) => CallToolResult::structured_error(
                json!({ "error": e.message, "code": e.code.as_str() }),
            ),
        };
        Ok(res.into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let repo = admitted(&ctx)?;
        let all = list(&self.st.svc, &repo, "").await.map_err(op_error)?;
        let out = all
            .into_iter()
            .take(LISTED_MAX)
            .map(|s| {
                Resource::new(
                    format!("{URI_PREFIX}{}/{}", s.name, skill::SKILL_MD),
                    s.name.clone(),
                )
                .with_description(s.description)
                .with_mime_type("text/markdown")
            })
            .collect();
        Ok(ListResourcesResult::with_all_items(out))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let repo = admitted(&ctx)?;
        let uri = request.uri.as_str();
        let (name, path) = parse_uri(uri)
            .ok_or_else(|| ErrorData::resource_not_found(format!("no resource {uri}"), None))?;
        let (s, _, pkg, _) = resolve(&self.st.svc, &repo, name, None)
            .await
            .map_err(op_error)?;
        let text = text_of(&pkg, &s.name, path).map_err(op_error)?;
        let mime = if path.ends_with(".md") {
            "text/markdown"
        } else {
            "text/plain"
        };
        let contents = ResourceContents::TextResourceContents {
            uri: uri.to_string(),
            mime_type: Some(mime.into()),
            text,
            meta: None,
        };
        Ok(ReadResourceResult::new(vec![contents]).into())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let repo = admitted(&ctx)?;
        let all = list(&self.st.svc, &repo, "").await.map_err(op_error)?;
        let out = all
            .into_iter()
            .take(LISTED_MAX)
            .map(|s| Prompt::new(s.name, Some(s.description), None))
            .collect();
        Ok(ListPromptsResult::with_all_items(out))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let repo = admitted(&ctx)?;
        let (s, v, pkg, _) = resolve(&self.st.svc, &repo, &request.name, None)
            .await
            .map_err(op_error)?;
        let text = format!(
            "Use the skill \"{}\" ({v}) for this task. Its instructions follow; read the files they \
             name with the skills.readFile tool.\n\n{}",
            s.name, pkg.instructions
        );
        Ok(
            GetPromptResult::new(vec![PromptMessage::new_text(Role::User, text)])
                .with_description(pkg.description.clone())
                .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_paths() {
        assert_eq!(repo_name("/repository/skills/mcp"), Some("skills"));
        assert_eq!(repo_name("/repository/skills/mcp.json"), Some("skills"));
        assert_eq!(repo_name("/repository/skills/pdf/mcp"), None);
        assert_eq!(parse_uri("skill://pdf/SKILL.md"), Some(("pdf", "SKILL.md")));
        assert_eq!(
            parse_uri("skill://pdf/scripts/a.py"),
            Some(("pdf", "scripts/a.py"))
        );
    }
}
