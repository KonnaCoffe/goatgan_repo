//! HTTP routes: `/repository/{repo}/{path}` for clients, `/api/admin/*` for scripts.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body as AxumBody;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use tokio_util::io::ReaderStream;

use crate::auth::{self, Access, Denied, Principal};
use crate::authz;
use crate::config::{Config, NetworkMode};
use crate::console::Console;
use crate::events::{Outcome, RequestEvent};
use crate::permissions::Permission;
use crate::service::{Body, Error, Incoming, Service, MAX_BODY};
use crate::visibility::DISABLED;

#[derive(Clone)]
pub struct AppState {
    pub svc: Arc<Service>,
    pub console: Arc<Console>,
    pub npm_logins: Arc<crate::npm_api::WebLogins>,
    pub i18n: Arc<crate::i18n::Packs>,
    /// `mcp.destructive`: `/mcp` offers the tools that delete files.
    pub mcp_destructive: bool,
    /// `api.docs`: `/api/docs` shows the API reference page.
    pub api_docs: bool,
}

impl AppState {
    pub fn new(svc: Arc<Service>, cfg: &Config) -> Self {
        let console = Arc::new(Console::new(svc.clone(), &cfg.server));
        let npm_logins = Arc::new(crate::npm_api::WebLogins::default());
        // `crate::build` already refused bad packs; this only falls back if
        // the folder changed in between.
        let i18n = crate::i18n::Packs::load(cfg).unwrap_or_else(|e| {
            tracing::error!(err = %e, "language packs; using the built-in ones");
            crate::i18n::Packs::load_from(None).expect("built-in language packs")
        });
        Self {
            svc,
            console,
            npm_logins,
            i18n: Arc::new(i18n),
            mcp_destructive: cfg.mcp.destructive,
            api_docs: cfg.api.docs,
        }
    }
}

pub fn router(state: AppState) -> Router {
    // The console's WebSocket stays out of the in-flight count: an open console
    // must not hold up a graceful shutdown.
    let counted = Router::new()
        .route("/health", get(health))
        .route(
            "/repository/{repo}/{*path}",
            get(repo_get)
                .put(repo_put)
                .post(repo_post)
                .delete(repo_delete),
        )
        // Upload APIs that post to the repository URL itself (`twine upload`).
        .route(
            "/repository/{repo}/",
            get(repo_get_root).post(repo_post_root),
        )
        .route("/api/admin/repos", get(list_repos))
        .route("/api/admin/network", get(get_network).put(set_network))
        .route("/api/admin/tokens", post(create_token))
        .merge(crate::openapi::routes())
        .merge(crate::api_docs::routes(state.api_docs))
        .merge(crate::admin_api::routes())
        .merge(crate::cleanup_api::routes())
        .merge(crate::repo_active_api::routes())
        .merge(crate::server_api::routes())
        .merge(crate::update_api::routes())
        .merge(crate::console::ticket_routes())
        .merge(crate::oci::routes())
        .merge(crate::console::login::routes())
        .merge(crate::npm_api::routes())
        .merge(crate::account::routes())
        .merge(crate::browse::routes())
        .layer(middleware::from_fn_with_state(state.clone(), track));
    let app = Router::new()
        .merge(counted)
        .merge(crate::console::ws_routes())
        // Outside the in-flight count like the console's WebSocket.
        .merge(crate::mcp::routes(&state))
        .merge(crate::skill_mcp::routes(&state))
        // Outside the in-flight count, so a scrape does not count itself.
        .merge(crate::metrics::routes())
        .merge(crate::console::assets::routes())
        .merge(crate::i18n::routes())
        .fallback(crate::account::not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::account::setup::gate,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::console::login::browser_guard,
        ))
        .layer(middleware::from_fn(sandbox_files))
        .layer(middleware::from_fn_with_state(state.clone(), client_scope))
        .with_state(state);
    crate::compression::apply(app)
}

/// Repository content shares the console's origin: a browser that opens it
/// must not run its scripts with the viewer's session, or guess another type.
/// A page of ours below these paths keeps the policy it sets itself.
async fn sandbox_files(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let content = path.starts_with("/repository/") || path.starts_with("/v2/");
    let mut resp = next.run(req).await;
    if content {
        let h = resp.headers_mut();
        h.entry(header::CONTENT_SECURITY_POLICY)
            .or_insert(HeaderValue::from_static("sandbox"));
        h.entry(header::X_CONTENT_TYPE_OPTIONS)
            .or_insert(HeaderValue::from_static("nosniff"));
    }
    resp
}

/// `ok`, or with `?verbose` `{ status, version }` (an update waits for its version here).
async fn health(axum::extract::RawQuery(q): axum::extract::RawQuery) -> Response {
    let verbose = q.is_some_and(|q| {
        q.split('&')
            .any(|p| p == "verbose" || p.starts_with("verbose="))
    });
    if verbose {
        Json(serde_json::json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }))
            .into_response()
    } else {
        "ok".into_response()
    }
}

/// Makes the request's client address ([`crate::client_addr::current`])
/// available to the handlers, for failed-password throttling.
async fn client_scope(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let from = st.console.client_addr.of(req.extensions(), req.headers());
    if st.console.client_addr.via_trusted_proxy(req.extensions()) {
        req.extensions_mut()
            .insert(crate::client_addr::ViaTrustedProxy);
    }
    crate::client_addr::scope(from, next.run(req)).await
}

/// Attached by the repository handlers so [`track`] can report the request.
#[derive(Clone)]
pub(crate) struct RepoNote {
    pub(crate) repo: String,
    pub(crate) path: String,
    /// `None` = derive it from the status code.
    pub(crate) outcome: Option<Outcome>,
    pub(crate) via: Option<String>,
    pub(crate) bytes: u64,
}

pub(crate) fn noted(mut resp: Response, note: RepoNote) -> Response {
    resp.extensions_mut().insert(note);
    resp
}

/// Counts in-flight requests, publishes finished repository requests, and
/// wraps each request in a span (exported with `telemetry.otlp.traces`).
async fn track(State(st): State<AppState>, req: Request, next: Next) -> Response {
    use tracing::Instrument;
    let started = Instant::now();
    let method = req.method().clone();
    let span = request_span(&req);
    st.console.inflight.fetch_add(1, Ordering::Relaxed);
    let resp = next.run(req).instrument(span.clone()).await;
    st.console.inflight.fetch_sub(1, Ordering::Relaxed);
    span.record("http.response.status_code", resp.status().as_u16());
    if resp.status().is_server_error() {
        span.record("otel.status_code", "error");
    }
    if let Some(note) = resp.extensions().get::<RepoNote>().cloned() {
        span.record("goatgan.repo", note.repo.as_str());
        let status = resp.status();
        let outcome = note.outcome.unwrap_or(if status == StatusCode::NOT_FOUND {
            Outcome::Miss
        } else if status.is_success() && method != Method::GET && method != Method::HEAD {
            Outcome::Upload
        } else if status.is_success() || status == StatusCode::NOT_MODIFIED {
            Outcome::Hit
        } else {
            Outcome::Error
        });
        st.svc.events.request(RequestEvent {
            at: crate::db::now_millis(),
            repo: note.repo,
            via: note.via,
            method: method.to_string(),
            path: note.path,
            outcome,
            status: status.as_u16(),
            ms: started.elapsed().as_millis() as u64,
            bytes: note.bytes,
        });
    }
    resp
}

/// Named by the route template, not the path, so names stay few. A request
/// that carries a W3C `traceparent` continues the caller's trace.
fn request_span(req: &Request) -> tracing::Span {
    use opentelemetry::propagation::TextMapPropagator;
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or("unmatched", |m| m.as_str());
    let span = tracing::info_span!(
        "http.request",
        otel.name = %format!("{} {route}", req.method()),
        otel.kind = "server",
        otel.status_code = tracing::field::Empty,
        http.request.method = %req.method(),
        http.route = route,
        http.response.status_code = tracing::field::Empty,
        goatgan.repo = tracing::field::Empty,
    );
    let parent = opentelemetry_sdk::propagation::TraceContextPropagator::new()
        .extract(&opentelemetry_http::HeaderExtractor(req.headers()));
    let _ = span.set_parent(parent);
    span
}

pub(crate) fn text(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("{}\n", msg.into()),
    )
        .into_response()
}

pub(crate) fn disabled() -> Response {
    text(StatusCode::FORBIDDEN, DISABLED)
}

pub(crate) fn unauthorized() -> Response {
    let mut r = text(StatusCode::UNAUTHORIZED, "authentication required");
    r.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"goatgan\""),
    );
    r
}

/// Too many wrong passwords: `429` with `Retry-After` in whole seconds.
pub(crate) fn throttled(wait: std::time::Duration) -> Response {
    let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
    let mut r = text(
        StatusCode::TOO_MANY_REQUESTS,
        "too many failed authentication attempts, try again later",
    );
    r.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(secs));
    r
}

pub(crate) fn internal(e: impl std::fmt::Display) -> Response {
    tracing::error!(err = %e, "internal error");
    text(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Error::NotFound => text(StatusCode::NOT_FOUND, "not found"),
            Error::Upstream => text(StatusCode::BAD_GATEWAY, self.to_string()),
            Error::RedeployDenied => text(StatusCode::CONFLICT, self.to_string()),
            Error::BadRequest(m) => text(StatusCode::BAD_REQUEST, m),
            Error::ReadOnly => text(StatusCode::METHOD_NOT_ALLOWED, self.to_string()),
            Error::TokenRequired(m) => text(StatusCode::UNAUTHORIZED, m),
            Error::Internal(e) => internal(e),
        }
    }
}

pub(crate) async fn principal(
    svc: &Service,
    headers: &HeaderMap,
) -> Result<Option<Principal>, Response> {
    let header = |name| {
        headers
            .get(name)
            .and_then(|v: &HeaderValue| v.to_str().ok())
    };
    let h = match (
        header(header::AUTHORIZATION.as_str()),
        header("x-nuget-apikey"),
    ) {
        // Cargo sends its token as the whole header, without a scheme.
        (Some(h), _) if h.starts_with(auth::TOKEN_PREFIX) => format!("Bearer {h}"),
        (Some(h), _) => h.to_string(),
        // NuGet pushes carry the API token in a header instead of Authorization.
        (None, Some(key)) if key.starts_with(auth::TOKEN_PREFIX) => format!("Bearer {key}"),
        // The console's own requests (uploads) carry its session cookie. An
        // expired session reads as anonymous rather than failing the request.
        _ => {
            let Some(session) = crate::console::login::session_cookie(headers) else {
                return Ok(None);
            };
            return auth::session_principal(&svc.db, session)
                .await
                .map_err(internal);
        }
    };
    let client = crate::client_addr::current();
    match auth::authenticate(&svc.db, &svc.logins, &client, &h).await {
        Ok(Ok(p)) => Ok(Some(p)),
        Ok(Err(Denied::Invalid)) => Err(unauthorized()),
        Ok(Err(Denied::Throttled(wait))) => Err(throttled(wait)),
        Err(e) => Err(internal(e)),
    }
}

/// The answer for a repository name that does not exist. A caller without
/// credentials gets the 401 of a repository it may not read, so it cannot
/// probe which names exist.
pub(crate) async fn missing(svc: &Service, headers: &HeaderMap) -> Response {
    match principal(svc, headers).await {
        Ok(None) => unauthorized(),
        Ok(Some(_)) => text(StatusCode::NOT_FOUND, "no such repository"),
        Err(r) => r,
    }
}

/// Whether `who` may go on with a `need` request to `repo`. A caller without
/// credentials gets 401 for a repository it may not read, as for a missing
/// name. Then a disabled repository is 403 for everyone, and a signed-in
/// caller without rights 403. `before_login` paths (the NuGet service index)
/// need no rights.
pub(crate) async fn admit(
    svc: &Service,
    repo: &crate::service::Repo,
    who: Option<&Principal>,
    need: Access,
    before_login: bool,
) -> Result<(), Response> {
    let anonymous = before_login || repo.settings.visibility.anonymous_read();
    if who.is_none() && !anonymous {
        return Err(unauthorized());
    }
    if !repo.active {
        return Err(disabled());
    }
    match who {
        _ if before_login => Ok(()),
        None if need == Access::Read => Ok(()),
        None => Err(unauthorized()),
        Some(u) => match u.can(&svc.db, repo.id, need).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(text(StatusCode::FORBIDDEN, "forbidden")),
            Err(e) => Err(internal(e)),
        },
    }
}

/// Protocol clients (NuGet) append a slash to endpoint URLs; plain file
/// repositories keep rejecting it so "dir/" can never name a file.
fn request_path(repo: &crate::service::Repo, path: String) -> String {
    match path.strip_suffix('/') {
        Some(p) if repo.format.intercepts() => p.to_string(),
        _ => path,
    }
}

/// The externally visible origin of a request, for URLs in generated documents.
/// The `X-Forwarded-*` headers count only from a trusted proxy
/// (see docs/architecture.md, 11.7).
pub(crate) fn request_base(ext: &axum::http::Extensions, headers: &HeaderMap) -> String {
    let first = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(',').next().unwrap_or_default().trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let proxied = ext.get::<crate::client_addr::ViaTrustedProxy>().is_some();
    let forwarded = |name: &str| first(name).filter(|_| proxied);
    let scheme = forwarded("x-forwarded-proto")
        .filter(|s| s == "http" || s == "https")
        .unwrap_or_else(|| "http".into());
    let host = forwarded("x-forwarded-host")
        .or_else(|| first(header::HOST.as_str()))
        .unwrap_or_else(|| "localhost".into());
    format!("{scheme}://{host}")
}

/// Offers the request to the format (only for formats that intercept).
async fn intercepted(
    st: &AppState,
    repo: &Arc<crate::service::Repo>,
    req: Request,
    path: &str,
    user: Option<&Principal>,
    note: &mut RepoNote,
) -> Option<Response> {
    let (parts, body) = req.into_parts();
    let headers = parts
        .headers
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
        .collect();
    let base = request_base(&parts.extensions, &parts.headers);
    let inc = Incoming {
        method: parts.method.as_str(),
        path,
        query: parts.uri.query().unwrap_or_default(),
        headers,
        base_url: &base,
        username: user.map(|u| u.username.as_str()).unwrap_or_default(),
        user,
    };
    let (resp, origin) = match st.svc.intercept(repo, &inc, body.into_data_stream()).await {
        Ok(None) => return None,
        Ok(Some(r)) => r,
        Err(e) => return Some(e.into_response()),
    };
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if status.is_success() && parts.method != Method::GET && parts.method != Method::HEAD {
        let action = if parts.method == Method::DELETE {
            "asset.delete"
        } else {
            "asset.put"
        };
        let who = user.map(|u| u.username.as_str()).unwrap_or_default();
        st.svc
            .audit(who, action, &format!("{}/{path}", repo.name))
            .await;
    }
    // Reads report where the documents the format built on came from; writes stay uploads.
    let read = parts.method == Method::GET || parts.method == Method::HEAD;
    if read && status.is_success() && origin.outcome.is_some() {
        note.outcome = origin.outcome;
        note.via = origin.via;
    }
    let body = if parts.method == Method::HEAD {
        AxumBody::empty()
    } else {
        if parts.method == Method::GET {
            note.bytes = resp.body.len() as u64;
        }
        AxumBody::from(resp.body)
    };
    Some(
        Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, resp.content_type)
            .body(body)
            .unwrap_or_else(internal),
    )
}

pub(crate) async fn repo_get(
    State(st): State<AppState>,
    Path((name, path)): Path<(String, String)>,
    req: Request,
) -> Response {
    let Some(repo) = st.svc.repo(&name) else {
        return missing(&st.svc, req.headers()).await;
    };
    let path = request_path(&repo, path);
    let mut note = RepoNote {
        repo: name,
        path: path.clone(),
        outcome: None,
        via: None,
        bytes: 0,
    };
    let (method, headers) = (req.method().clone(), req.headers().clone());
    let base = request_base(req.extensions(), &headers);
    let user = match principal(&st.svc, &headers).await {
        Ok(u) => u,
        Err(r) => return noted(r, note),
    };
    // Discovery documents (the NuGet service index) are readable before login.
    let before_login = repo.format.public_path(&path);
    if let Err(r) = admit(&st.svc, &repo, user.as_ref(), Access::Read, before_login).await {
        return noted(r, note);
    }
    if repo.format.intercepts() {
        if let Some(resp) = intercepted(&st, &repo, req, &path, user.as_ref(), &mut note).await {
            return noted(resp, note);
        }
    }
    let asset_path = repo.format.asset_path(&path);
    let resp = serve_get(&st, &repo, &asset_path, &mut note, method, &headers, &base).await;
    noted(resp, note)
}

async fn serve_get(
    st: &AppState,
    repo: &Arc<crate::service::Repo>,
    path: &str,
    note: &mut RepoNote,
    method: Method,
    headers: &HeaderMap,
    base: &str,
) -> Response {
    let mut served = match st.svc.get(repo, path).await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    if repo.format.rewrites(path) {
        served = match st.svc.rewritten(repo, served, base).await {
            Ok(s) => s,
            Err(e) => return e.into_response(),
        };
    }
    note.outcome = Some(served.outcome);
    note.via = served.via.clone();
    if method != Method::HEAD {
        note.bytes = served.size;
    }
    let etag = served.sha256.as_ref().map(|s| format!("\"{s}\""));
    if etag
        .as_deref()
        .is_some_and(|e| crate::compression::not_modified(headers, e))
    {
        note.bytes = 0;
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let mut resp = Response::builder()
        .header(header::CONTENT_TYPE, &served.content_type)
        .header(header::CONTENT_LENGTH, served.size);
    if let Some(etag) = etag {
        resp = resp.header(header::ETAG, etag);
    }
    let body = match (method, served.body) {
        (Method::HEAD, _) => AxumBody::empty(),
        (_, Body::Bytes(b)) => AxumBody::from(b),
        (_, Body::Blob(r)) => AxumBody::from_stream(ReaderStream::new(r)),
    };
    resp.body(body).unwrap_or_else(internal)
}

pub(crate) async fn repo_put(
    State(st): State<AppState>,
    Path((name, path)): Path<(String, String)>,
    req: Request,
) -> Response {
    let Some(repo) = st.svc.repo(&name) else {
        return missing(&st.svc, req.headers()).await;
    };
    let path = request_path(&repo, path);
    let size = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .unwrap_or(0);
    let mut note = RepoNote {
        repo: name.clone(),
        path: path.clone(),
        outcome: None,
        via: None,
        bytes: size,
    };
    let user = match principal(&st.svc, req.headers()).await {
        Ok(u) => u,
        Err(r) => return noted(r, note),
    };
    if let Err(r) = admit(&st.svc, &repo, user.as_ref(), Access::Write, false).await {
        return noted(r, note);
    }
    let token_only = repo
        .rules
        .matches(&repo.format.asset_path(&path))
        .is_some_and(|p| p.require_token);
    if token_only && user.as_ref().is_none_or(|u| u.token_id.is_none()) {
        let msg = format!("repository {name:?} accepts uploads to {path} with an API token only");
        return noted(text(StatusCode::UNAUTHORIZED, msg), note);
    }
    if repo.format.intercepts() {
        if size > MAX_BODY {
            return noted(
                text(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
                note,
            );
        }
        // Hosted uploads that the format passes on are stored by `intercept`.
        let resp = intercepted(&st, &repo, req, &path, user.as_ref(), &mut note).await;
        return noted(
            resp.unwrap_or_else(|| Error::ReadOnly.into_response()),
            note,
        );
    }
    let body = req.into_body().into_data_stream();
    let resp = match st.svc.put(&repo, &path, body, "upload").await {
        Ok(()) => {
            let who = user.map(|u| u.username).unwrap_or_default();
            st.svc
                .audit(&who, "asset.put", &format!("{name}/{path}"))
                .await;
            StatusCode::CREATED.into_response()
        }
        Err(e) => e.into_response(),
    };
    noted(resp, note)
}

/// Uploads to formats that answer them themselves (PyPI's upload API).
pub(crate) async fn repo_post(
    State(st): State<AppState>,
    Path((name, path)): Path<(String, String)>,
    req: Request,
) -> Response {
    if st.svc.repo(&name).is_some_and(|r| !r.format.intercepts()) {
        return text(StatusCode::METHOD_NOT_ALLOWED, "POST is not supported here");
    }
    repo_put(State(st), Path((name, path)), req).await
}

async fn repo_get_root(
    State(st): State<AppState>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    repo_get(State(st), Path((name, String::new())), req).await
}

async fn repo_post_root(
    State(st): State<AppState>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    repo_post(State(st), Path((name, String::new())), req).await
}

pub(crate) async fn repo_delete(
    State(st): State<AppState>,
    Path((name, path)): Path<(String, String)>,
    req: Request,
) -> Response {
    let Some(repo) = st.svc.repo(&name) else {
        return missing(&st.svc, req.headers()).await;
    };
    let path = request_path(&repo, path);
    let headers = req.headers().clone();
    let mut note = RepoNote {
        repo: name.clone(),
        path: path.clone(),
        outcome: None,
        via: None,
        bytes: 0,
    };
    let user = match principal(&st.svc, &headers).await {
        Ok(u) => u,
        Err(r) => return noted(r, note),
    };
    if let Err(r) = admit(&st.svc, &repo, user.as_ref(), Access::Write, false).await {
        return noted(r, note);
    }
    if repo.format.intercepts() {
        if let Some(resp) = intercepted(&st, &repo, req, &path, user.as_ref(), &mut note).await {
            return noted(resp, note);
        }
    }
    let resp = match st.svc.delete(&repo, &path).await {
        Ok(()) => {
            let who = user.map(|u| u.username).unwrap_or_default();
            st.svc
                .audit(&who, "asset.delete", &format!("{name}/{path}"))
                .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => e.into_response(),
    };
    noted(resp, note)
}

// ---- admin API ----

pub(crate) async fn require_admin(
    svc: &Service,
    headers: &HeaderMap,
) -> Result<Principal, Response> {
    match principal(svc, headers).await? {
        Some(p) if p.is_admin() => Ok(p),
        Some(_) => Err(text(StatusCode::FORBIDDEN, "admin only")),
        None => Err(unauthorized()),
    }
}

/// Every repository in short form.
#[utoipa::path(
    get, path = "/api/admin/repos", tag = "repositories",
    responses((status = 200, body = Vec<crate::openapi::RepoSummary>)),
)]
async fn list_repos(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let allowed = match authz::caller(&st.svc, &headers).await {
        Ok(who) => authz::need(
            who.may(Permission::SystemRead) || who.may_edit(None),
            "the system:read or repo:edit permission",
        ),
        Err(r) => Err(r),
    };
    if let Err(r) = allowed {
        return r;
    }
    let repos: Vec<_> = st
        .svc
        .repos()
        .iter()
        .map(|r| {
            serde_json::json!({
                "name": r.name, "format": r.format.name(), "kind": r.kind, "active": r.active, "settings": {
                    "anonymousRead": r.settings.visibility.anonymous_read(),
                    "visibility": r.settings.visibility,
                    "proxyUrl": r.settings.proxy.as_ref().map(|p| &p.url),
                    "members": r.settings.group.as_ref().map(|g| &g.members),
                },
            })
        })
        .collect();
    Json(repos).into_response()
}

#[utoipa::path(
    get, path = "/api/admin/network", tag = "network",
    responses((status = 200, body = crate::network::Status)),
)]
async fn get_network(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = authz::permitted(&st.svc, &headers, Permission::SystemRead).await {
        return r;
    }
    Json(st.svc.net.status()).into_response()
}

#[derive(Deserialize, utoipa::ToSchema)]
struct SetNetwork {
    mode: NetworkMode,
}

/// Sets the network mode; `auto` probes the upstream at once.
#[utoipa::path(
    put, path = "/api/admin/network", tag = "network",
    request_body = SetNetwork,
    responses(
        (status = 200, body = crate::network::Status),
        (status = 400, description = "Not JSON, or an unknown mode (plain text)"),
        (status = 422, description = "Unknown mode (plain text)"),
    ),
)]
async fn set_network(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SetNetwork>,
) -> Response {
    let user = match authz::permitted(&st.svc, &headers, Permission::SystemEdit).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    st.svc.net.set_mode(body.mode);
    if body.mode == NetworkMode::Auto {
        st.svc.net.probe().await;
    }
    st.svc
        .audit(&user.username, "network.mode", body.mode.as_str())
        .await;
    Json(st.svc.net.status()).into_response()
}

/// A new API token. `scopes` default to `read`, `write`; no `expiresInDays` (or 0) never expires.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct NewToken {
    name: String,
    #[serde(default = "crate::ops::users::default_scopes")]
    scopes: Vec<String>,
    expires_in_days: Option<i64>,
}

/// Creates a token for the caller. A token cannot mint a token wider than itself.
/// `scopes` are `read`, `write`, `admin`, a management permission such as
/// `repo:edit`, or `repo:<name>:read|write|edit` for one repository.
#[utoipa::path(
    post, path = "/api/admin/tokens", tag = "tokens",
    request_body = NewToken,
    responses(
        (status = 201, body = crate::openapi::CreatedToken),
        (status = 400, description = "Invalid request (plain text)"),
    ),
)]
async fn create_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<NewToken>,
) -> Response {
    let user = match authz::caller(&st.svc, &headers).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let n = crate::ops::users::NewToken {
        username: user.username.clone(),
        name: body.name,
        scopes: body.scopes,
        expires_in_days: body.expires_in_days,
        keep: false,
    };
    match crate::ops::users::create_token(&st.svc, &user, n).await {
        Ok(t) => (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "id": t.id, "token": t.token, "scopes": t.scopes, "expiresAt": t.expires_at,
            })),
        )
            .into_response(),
        Err(e) => text(e.code.status(), e.message),
    }
}
