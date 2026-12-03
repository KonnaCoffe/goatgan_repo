//! npm registry endpoints outside the format's request interception:
//! `npm login` (CouchDB-style and web) and `npm search`.
//!
//! Both logins check a password through [`auth::password_login`], so wrong
//! passwords are throttled like console and Basic logins, and hand out a new
//! `goatgan_` token with the default scopes (`read`, `write`). Any user can log
//! in: the console stays admin-only, npm tokens do not.
//!
//! Web login (npm 9+'s default): `POST -/v1/login` returns
//! a `loginUrl` for the browser and a `doneUrl` that npm polls (`202` with
//! `Retry-After` until the browser login finishes, then `200 {token}` once).
//! Pending logins live in memory for [`WEB_LOGIN_TTL`]. The two URLs carry
//! different random ids, so the browser's address (history, screen) does not
//! give away the token. Without a configured `server.baseUrl` the start request
//! is a `404`, and npm falls back to asking for the password in the terminal.
//!
//! Paths of other formats' repositories under these routes go to the generic
//! repository handlers, as before.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures::future::BoxFuture;
use goatgan_formats::npm::search::{self, Query as SearchQuery};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{self, Access, Denied, Principal};
use crate::config::{RepoKind, ServerConfig};
use crate::http::{self, AppState, RepoNote};
use crate::service::{Repo, Service};
use crate::visibility::{listed, DISABLED};

/// How long a web login may take from `npm login` to the browser's submit.
pub const WEB_LOGIN_TTL: Duration = Duration::from_secs(15 * 60);
/// Seconds npm waits between `doneUrl` polls.
const RETRY_AFTER: u64 = 2;
/// Pending web logins kept at most; anyone may start one.
const MAX_PENDING: usize = 1000;
/// Login request bodies are small JSON documents.
const MAX_LOGIN_BODY: usize = 64 * 1024;
/// npm's token name, shown in the console's token list.
const TOKEN_NAME: &str = "npm login";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/repository/{repo}/-/user/{user}",
            get(user_get).put(couch_login).delete(user_delete),
        )
        .route(
            "/repository/{repo}/-/v1/login",
            get(login_get)
                .put(web_start_put)
                .post(web_start)
                .delete(login_delete),
        )
        .route(
            "/repository/{repo}/-/v1/done/{id}",
            get(web_done).put(done_put).delete(done_delete),
        )
        .route(
            "/repository/{repo}/-/v1/search",
            get(search).put(search_put).delete(search_delete),
        )
        .route("/npm/login/{id}", get(login_page).post(login_submit))
}

fn json_error(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

fn disabled() -> Response {
    json_error(StatusCode::FORBIDDEN, DISABLED)
}

/// Whether `name` is a repository that has been turned off.
fn is_disabled(svc: &Service, name: &str) -> bool {
    svc.repo(name).is_some_and(|r| !r.active)
}

fn is_npm(r: &Repo) -> bool {
    r.format.name() == "npm"
}

// ---- other formats: the generic repository handlers ----

/// Defines handlers that pass a request on to a generic repository handler
/// with the path rebuilt from the route's parameters.
macro_rules! forward {
    ($($name:ident: $target:ident, $fmt:literal, ($($p:ident),*);)*) => {$(
        async fn $name(
            st: State<AppState>,
            Path((repo, $($p),*)): Path<(String, $(forward!(@ty $p)),*)>,
            req: Request,
        ) -> Response {
            let path = format!($fmt, $($p),*);
            http::$target(st, Path((repo, path)), req).await
        }
    )*};
    (@ty $p:ident) => { String };
}

forward! {
    user_get: repo_get, "-/user/{}", (user);
    user_delete: repo_delete, "-/user/{}", (user);
    user_put: repo_put, "-/user/{}", (user);
    login_get: repo_get, "-/v1/login", ();
    login_put: repo_put, "-/v1/login", ();
    login_delete: repo_delete, "-/v1/login", ();
    done_get: repo_get, "-/v1/done/{}", (id);
    done_put: repo_put, "-/v1/done/{}", (id);
    done_delete: repo_delete, "-/v1/done/{}", (id);
    search_get: repo_get, "-/v1/search", ();
    search_put: repo_put, "-/v1/search", ();
    search_delete: repo_delete, "-/v1/search", ();
}

// ---- CouchDB-style login: PUT -/user/org.couchdb.user:{name} ----

#[derive(Deserialize, Default)]
#[serde(default)]
struct CouchLogin {
    name: String,
    password: String,
}

/// Outcome of a password check, as an HTTP error where it failed.
async fn check_login(
    svc: &Service,
    username: &str,
    password: &str,
) -> Result<crate::db::User, Response> {
    let client = crate::client_addr::current();
    match auth::password_login(&svc.db, &svc.logins, &client, username, password).await {
        Ok(Ok(u)) => Ok(u),
        Ok(Err(Denied::Invalid)) => Err(json_error(
            StatusCode::UNAUTHORIZED,
            "invalid username or password",
        )),
        Ok(Err(Denied::Throttled(wait))) => Err(http::throttled(wait)),
        Err(e) => Err(http::internal(e)),
    }
}

/// A new npm token for `user`, who just logged in with their password.
async fn npm_token(
    svc: &Service,
    user: &crate::db::User,
    name: &str,
) -> Result<(i64, String), Response> {
    let who = Principal::password(user.clone());
    let n = crate::ops::users::NewToken {
        username: who.username.clone(),
        name: name.to_string(),
        scopes: crate::ops::users::default_scopes(),
        expires_in_days: None,
        keep: false,
    };
    crate::ops::users::create_token(svc, &who, n)
        .await
        .map(|t| (t.id, t.token))
        .map_err(|e| http::text(e.code.status(), e.message))
}

async fn couch_login(
    st: State<AppState>,
    Path((name, user)): Path<(String, String)>,
    req: Request,
) -> Response {
    let repo = st.svc.repo(&name);
    let Some(url_user) = user
        .strip_prefix("org.couchdb.user:")
        .filter(|_| repo.as_deref().is_some_and(is_npm))
    else {
        return user_put(st, Path((name, user)), req).await;
    };
    if is_disabled(&st.svc, &name) {
        return disabled();
    }
    let Ok(bytes) = axum::body::to_bytes(req.into_body(), MAX_LOGIN_BODY).await else {
        return json_error(StatusCode::BAD_REQUEST, "request body too large");
    };
    let Ok(body) = serde_json::from_slice::<CouchLogin>(&bytes) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    // The document's name is what npm asked the user for; the URL repeats it.
    let username = if body.name.is_empty() {
        url_user
    } else {
        &body.name
    };
    let u = match check_login(&st.svc, username, &body.password).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    match npm_token(&st.svc, &u, TOKEN_NAME).await {
        Ok((_, token)) => (
            StatusCode::CREATED,
            Json(json!({
                "ok": true,
                "id": format!("org.couchdb.user:{}", u.username),
                "token": token,
            })),
        )
            .into_response(),
        Err(r) => r,
    }
}

// ---- web login ----

struct Pending {
    repo: String,
    /// The `doneUrl` id; the map key is the `loginUrl` id.
    done: String,
    started: Instant,
    /// Who started it, shown on the login page.
    client: String,
    /// Set by the browser login, taken by the next `doneUrl` poll.
    token: Option<String>,
}

/// Pending web logins and where browsers reach this server.
pub struct WebLogins {
    /// `server.baseUrl`, only when configured (not the localhost guess).
    base: Option<String>,
    pending: Mutex<HashMap<String, Pending>>,
}

impl WebLogins {
    pub fn new(server: &ServerConfig) -> Self {
        let base = Some(server.base_url.trim_end_matches('/').to_string())
            .filter(|b| !b.is_empty() && !server.base_url_guessed);
        Self {
            base,
            pending: Mutex::default(),
        }
    }

    fn live(map: &mut HashMap<String, Pending>) {
        map.retain(|_, p| p.started.elapsed() < WEB_LOGIN_TTL);
    }
}

async fn web_start_put(st: State<AppState>, path: Path<String>, req: Request) -> Response {
    match st.svc.repo(&path.0) {
        // PUT starts a web login like POST.
        Some(r) if is_npm(&r) => web_start(st, path).await,
        _ => login_put(st, Path((path.0,)), req).await,
    }
}

async fn web_start(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    let Some(repo) = st.svc.repo(&name).filter(|r| is_npm(r)) else {
        return json_error(StatusCode::NOT_FOUND, "no such npm repository");
    };
    if !repo.active {
        return disabled();
    }
    // npm answers 4xx by asking for the password in the terminal instead.
    let Some(base) = &st.npm_logins.base else {
        return json_error(
            StatusCode::NOT_FOUND,
            "web login needs server.baseUrl; use npm login --auth-type=legacy",
        );
    };
    let (login, done) = (auth::new_session_id(), auth::new_session_id());
    {
        let mut map = st.npm_logins.pending.lock().unwrap();
        WebLogins::live(&mut map);
        if map.len() >= MAX_PENDING {
            return json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too many pending web logins; use npm login --auth-type=legacy",
            );
        }
        map.insert(
            login.clone(),
            Pending {
                repo: repo.name.clone(),
                done: done.clone(),
                started: Instant::now(),
                client: crate::client_addr::current(),
                token: None,
            },
        );
    }
    Json(json!({
        "loginUrl": format!("{base}/npm/login/{login}"),
        "doneUrl": format!("{base}/repository/{}/-/v1/done/{done}", repo.name),
    }))
    .into_response()
}

/// npm polls this without credentials; the random id is the secret.
async fn web_done(
    st: State<AppState>,
    Path((name, id)): Path<(String, String)>,
    req: Request,
) -> Response {
    if !st.svc.repo(&name).is_some_and(|r| is_npm(&r)) {
        return done_get(st, Path((name, id)), req).await;
    }
    if is_disabled(&st.svc, &name) {
        return disabled();
    }
    let mut map = st.npm_logins.pending.lock().unwrap();
    WebLogins::live(&mut map);
    let Some(key) = map
        .iter()
        .find(|(_, p)| p.done == id && p.repo == name)
        .map(|(k, _)| k.clone())
    else {
        return json_error(StatusCode::NOT_FOUND, "unknown or expired login session");
    };
    if map[&key].token.is_none() {
        let mut r = (StatusCode::ACCEPTED, Json(json!({}))).into_response();
        r.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(RETRY_AFTER));
        return r;
    }
    let token = map.remove(&key).and_then(|p| p.token);
    Json(json!({ "token": token })).into_response()
}

/// Headers of the login and account pages: no framing, no caching, no referrer
/// (an address may hold a login id), and only their own inline script and style.
pub(crate) fn page_headers() -> [(header::HeaderName, &'static str); 6] {
    [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
             img-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    ]
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

const PAGE: &str = include_str!("npm_login.html");

async fn login_page(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    let found = {
        let mut map = st.npm_logins.pending.lock().unwrap();
        WebLogins::live(&mut map);
        map.get(&id)
            .filter(|p| p.token.is_none())
            .map(|p| (p.repo.clone(), p.client.clone(), p.started.elapsed()))
    };
    if found
        .as_ref()
        .is_some_and(|(repo, ..)| is_disabled(&st.svc, repo))
    {
        return disabled();
    }
    // The translation runtime goes in first, so no inserted value is read as a placeholder.
    let page = PAGE.replace("/*{{i18n}}*/", crate::i18n::RUNTIME);
    let body = match &found {
        Some((repo, client, age)) => page
            .replace("{{repo}}", &escape(repo))
            .replace(
                "{{client}}",
                &escape(if client.is_empty() { "?" } else { client }),
            )
            .replace("{{age}}", &(age.as_secs() / 60).to_string())
            .replace("{{state}}", "pending"),
        None => page
            .replace("{{repo}}", "")
            .replace("{{client}}", "")
            .replace("{{age}}", "")
            .replace("{{state}}", "expired"),
    };
    let status = if found.is_some() {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };
    (status, page_headers(), body).into_response()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WebLoginBody {
    username: String,
    password: String,
}

/// The login page's submit. It must carry `X-Requested-With: goatgan`, which
/// pages on other origins cannot add without a CORS preflight (never granted).
async fn login_submit(
    State(st): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    let from_page = req
        .headers()
        .get(crate::console::login::CSRF_HEADER)
        .and_then(|v| v.to_str().ok())
        == Some("goatgan");
    if !from_page {
        return json_error(StatusCode::FORBIDDEN, "missing X-Requested-With header");
    }
    let Ok(bytes) = axum::body::to_bytes(req.into_body(), MAX_LOGIN_BODY).await else {
        return json_error(StatusCode::BAD_REQUEST, "request body too large");
    };
    let Ok(body) = serde_json::from_slice::<WebLoginBody>(&bytes) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    // The repository of the login, while it still waits for the password.
    let pending = |map: &mut HashMap<String, Pending>| {
        WebLogins::live(map);
        map.get(&id)
            .filter(|p| p.token.is_none())
            .map(|p| p.repo.clone())
    };
    let Some(repo) = pending(&mut st.npm_logins.pending.lock().unwrap()) else {
        return json_error(StatusCode::NOT_FOUND, "unknown or expired login session");
    };
    if is_disabled(&st.svc, &repo) {
        return disabled();
    }
    let u = match check_login(&st.svc, &body.username, &body.password).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let (token_id, token) = match npm_token(&st.svc, &u, TOKEN_NAME).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let stored = {
        let mut map = st.npm_logins.pending.lock().unwrap();
        let ok = pending(&mut map).is_some();
        if let Some(p) = map.get_mut(&id).filter(|_| ok) {
            p.token = Some(token);
        }
        ok
    };
    if !stored {
        // Expired (or finished elsewhere) while the password was checked.
        if let Err(e) = st.svc.db.delete_token(token_id).await {
            tracing::warn!(err = %e, "drop unused npm token");
        }
        return json_error(StatusCode::NOT_FOUND, "unknown or expired login session");
    }
    Json(json!({ "username": u.username })).into_response()
}

// ---- npm search: GET -/v1/search?text=&size=&from= ----

#[derive(Deserialize, Default)]
#[serde(default)]
struct SearchParams {
    text: String,
    size: Option<String>,
    from: Option<String>,
}

/// Whether `p` (or an anonymous caller) may read `r`.
async fn readable(svc: &Service, p: Option<&Principal>, r: &Repo) -> anyhow::Result<bool> {
    match p {
        None => Ok(r.settings.visibility.anonymous_read()),
        Some(u) => u.can(&svc.db, r.id, Access::Read).await,
    }
}

/// Up to `want` result entries of `r` and its total. Repositories not
/// [`listed`] for the caller add nothing; the first group member with a
/// package wins.
fn collect<'a>(
    svc: &'a Service,
    r: Arc<Repo>,
    user: Option<&'a Principal>,
    text: &'a str,
    q: &'a SearchQuery,
    want: usize,
    visited: Vec<String>,
) -> BoxFuture<'a, anyhow::Result<(Vec<Value>, usize)>> {
    Box::pin(async move {
        let stored = |found: Vec<Value>| {
            let total = found.len();
            let objects = found.into_iter().take(want).map(search::object).collect();
            (objects, total)
        };
        if !listed(&svc.db, user, &r).await? {
            return Ok((Vec::new(), 0));
        }
        match r.kind {
            RepoKind::Hosted => Ok(stored(svc.npm_search_stored(&r, q).await?)),
            RepoKind::Proxy if svc.net.offline() => Ok(stored(svc.npm_search_stored(&r, q).await?)),
            RepoKind::Proxy => match svc.npm_search_upstream(&r, text, want).await {
                Ok(res) => Ok(res),
                Err(e) => {
                    tracing::warn!(repo = %r.name, err = %e, "upstream search failed; searching the cache");
                    Ok(stored(svc.npm_search_stored(&r, q).await?))
                }
            },
            RepoKind::Group => {
                let mut visited = visited;
                visited.push(r.name.clone());
                let (mut objects, mut total) = (Vec::<Value>::new(), 0usize);
                let mut seen = std::collections::HashSet::new();
                for mr in svc.active_members(&r) {
                    if visited.contains(&mr.name) || !is_npm(&mr) {
                        continue;
                    }
                    let (found, n) = collect(svc, mr, user, text, q, want, visited.clone()).await?;
                    total += n;
                    for o in found {
                        if seen.insert(search::entry_name(&o).to_string()) {
                            objects.push(o);
                        } else {
                            total = total.saturating_sub(1);
                        }
                    }
                }
                objects.truncate(want);
                let total = total.max(objects.len());
                Ok((objects, total))
            }
        }
    })
}

fn number(s: Option<&str>, default: usize) -> usize {
    s.and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map_or(default, |v| v as usize)
}

async fn search(
    st: State<AppState>,
    Path(name): Path<String>,
    Query(params): Query<SearchParams>,
    req: Request,
) -> Response {
    let Some(repo) = st.svc.repo(&name).filter(|r| is_npm(r)) else {
        return search_get(st, Path((name,)), req).await;
    };
    let mut note = RepoNote {
        repo: name,
        path: "-/v1/search".into(),
        outcome: None,
        via: None,
        bytes: 0,
    };
    if !repo.active {
        return http::noted(disabled(), note);
    }
    let user = match http::principal(&st.svc, req.headers()).await {
        Ok(u) => u,
        Err(r) => return http::noted(r, note),
    };
    match readable(&st.svc, user.as_ref(), &repo).await {
        Ok(true) => {}
        Ok(false) if user.is_none() => return http::noted(http::unauthorized(), note),
        Ok(false) => return http::noted(http::text(StatusCode::FORBIDDEN, "forbidden"), note),
        Err(e) => return http::noted(http::internal(e), note),
    }
    let size = number(params.size.as_deref(), search::DEFAULT_SIZE).clamp(1, search::MAX_SIZE);
    let from = number(params.from.as_deref(), 0).min(10_000);
    let q = SearchQuery::parse(&params.text);
    let resp = match collect(
        &st.svc,
        repo,
        user.as_ref(),
        &params.text,
        &q,
        from + size,
        Vec::new(),
    )
    .await
    {
        Ok((objects, total)) => {
            let page: Vec<Value> = objects.into_iter().skip(from).take(size).collect();
            let body = search::response(page, total).to_string();
            note.bytes = body.len() as u64;
            ([(header::CONTENT_TYPE, "application/json")], body).into_response()
        }
        Err(e) => http::internal(e),
    };
    http::noted(resp, note)
}
