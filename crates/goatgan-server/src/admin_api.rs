//! `/api/admin/*` routes for scripts and CI. They call the same operations
//! as the console commands (`crate::ops`), so audit records and console
//! events are the same whichever way a change comes in.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::authz::{self, need};
use crate::config::RepoSettings;
use crate::console::views;
use crate::http::AppState;
use crate::jobs::Job;
use crate::ops::{self, OpError};
use crate::permissions::{Permission, Scope};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/admin/repos", axum::routing::post(create_repo))
        .route(
            "/api/admin/repos/{name}",
            get(get_repo).put(update_repo).delete(delete_repo),
        )
        .route("/api/admin/repos/{name}/assets", delete(delete_assets))
        .route(
            "/api/admin/repos/{name}/invalidate",
            axum::routing::post(invalidate),
        )
        .route(
            "/api/admin/repos/{name}/import",
            axum::routing::post(import),
        )
        .route(
            "/api/admin/repos/{name}/upload/maven",
            axum::routing::post(upload_maven),
        )
        .route("/api/admin/uploads", axum::routing::post(upload))
        .route(
            "/api/admin/uploads/{id}",
            axum::routing::delete(discard_upload),
        )
        .route(
            "/api/admin/uploads/{id}/register",
            axum::routing::post(register_upload),
        )
        .route("/api/admin/seed", axum::routing::post(seed))
        .route("/api/admin/bundles", get(list_bundles))
        .route(
            "/api/admin/bundles/export",
            axum::routing::post(export_bundle),
        )
        .route(
            "/api/admin/bundles/import",
            axum::routing::post(import_bundle),
        )
        .route(
            "/api/admin/bundles/{file}",
            get(download_bundle)
                .put(upload_bundle)
                .delete(delete_bundle),
        )
        .route("/api/admin/audit", get(list_audit))
        .route("/api/admin/jobs", get(list_jobs))
        .route("/api/admin/jobs/{id}", get(get_job).delete(cancel_job))
        .route("/api/admin/users", get(list_users).post(create_user))
        .route(
            "/api/admin/users/{user}",
            axum::routing::put(update_user).delete(delete_user),
        )
        .route(
            "/api/admin/users/{user}/permissions/{repo}",
            axum::routing::put(set_perm).delete(revoke_perm),
        )
        .route(
            "/api/admin/users/{user}/tokens",
            get(list_tokens).post(create_token),
        )
        .route("/api/admin/users/{user}/tokens/{id}", delete(revoke_token))
        .route("/api/admin/rules/reload", axum::routing::post(reload_rules))
}

impl IntoResponse for OpError {
    fn into_response(self) -> Response {
        (
            self.code.status(),
            Json(json!({ "error": self.message, "code": self.code.as_str() })),
        )
            .into_response()
    }
}

/// An operation's error, or an authentication refusal already shaped as a response.
pub(crate) enum ApiError {
    Op(OpError),
    Auth(Box<Response>),
}

impl From<OpError> for ApiError {
    fn from(e: OpError) -> Self {
        Self::Op(e)
    }
}

impl From<Response> for ApiError {
    fn from(r: Response) -> Self {
        Self::Auth(Box::new(r))
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self::Op(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            Self::Op(e) => e.into_response(),
            Self::Auth(r) => *r,
        }
    }
}

type ApiResult = Result<Response, ApiError>;

/// A JSON body, answering malformed input with the API's error shape.
pub(crate) fn body<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, OpError> {
    serde_json::from_slice(bytes).map_err(|e| ops::bad(format!("invalid JSON body: {e}")))
}

async fn repo_json(st: &AppState, r: &crate::service::Repo) -> ApiResult {
    Ok(Json(views::repo_view(&st.svc, r).await?).into_response())
}

#[utoipa::path(
    post, path = "/api/admin/repos", tag = "repositories",
    request_body = ops::repos::NewRepo,
    responses(
        (status = 201, description = "Created", body = crate::openapi::RepoView),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 409, description = "The name is taken", body = crate::openapi::ApiError),
    ),
)]
async fn create_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    b: axum::body::Bytes,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::RepoCreate).await?;
    let n: ops::repos::NewRepo = body(&b)?;
    authz::group_reach(&st.svc, &who, n.kind, &n.settings)?;
    authz::domain_reach(&who, None, &n.settings)?;
    let r = ops::repos::create(&st.svc, &who.username, n).await?;
    let mut resp = repo_json(&st, &r).await?;
    *resp.status_mut() = StatusCode::CREATED;
    Ok(resp)
}

#[utoipa::path(
    get, path = "/api/admin/repos/{name}", tag = "repositories",
    params(("name" = String, Path, description = "Repository name")),
    responses(
        (status = 200, body = crate::openapi::RepoView),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn get_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult {
    authz::viewer(&st.svc, &headers, &name).await?;
    let r = ops::repos::get(&st.svc, &name)?;
    repo_json(&st, &r).await
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
struct UpdateQuery {
    /// Remove the stored upstream password and token.
    #[serde(default)]
    clear_secret: bool,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct DeleteQuery {
    /// Take the repository out of the groups that list it, then delete it.
    #[serde(default)]
    detach: bool,
}

/// The body is the new `settings` object.
#[utoipa::path(
    put, path = "/api/admin/repos/{name}", tag = "repositories",
    params(("name" = String, Path, description = "Repository name"), UpdateQuery),
    request_body(content = RepoSettings, description = "The new settings. Name, format and kind stay. An empty upstream password or token keeps the stored one while the upstream stays on the same origin."),
    responses(
        (status = 200, body = crate::openapi::RepoView),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn update_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<UpdateQuery>,
    b: axum::body::Bytes,
) -> ApiResult {
    let who = authz::editor(&st.svc, &headers, &name).await?;
    let settings: RepoSettings = body(&b)?;
    // An unknown name is the operation's to answer.
    if let Some(old) = st.svc.repo(&name) {
        authz::group_reach(&st.svc, &who, old.kind, &settings)?;
        authz::cleanup_reach(&who, &old, &settings)?;
        authz::domain_reach(&who, Some(&old), &settings)?;
    }
    let r = ops::repos::update(&st.svc, &who.username, &name, settings, q.clear_secret).await?;
    repo_json(&st, &r).await
}

#[utoipa::path(
    delete, path = "/api/admin/repos/{name}", tag = "repositories",
    params(("name" = String, Path, description = "Repository name"), DeleteQuery),
    responses(
        (status = 204, description = "Deleted with its files, negative cache and grants"),
        (status = 404, response = crate::openapi::NotFound),
        (status = 409, description = "A group lists it as a member (without `detach`), or it is a group's only member", body = crate::openapi::ApiError),
    ),
)]
async fn delete_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::RepoDelete).await?;
    if q.detach {
        // It also edits the groups.
        authz::permitted(&st.svc, &headers, Permission::RepoEdit).await?;
    }
    ops::repos::delete(&st.svc, &who.username, &name, q.detach).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `?path=a/b.jar` deletes one file, `?path=a/b/` a whole folder.
#[utoipa::path(
    delete, path = "/api/admin/repos/{name}/assets", tag = "repositories",
    params(("name" = String, Path, description = "Repository name"), ("path" = String, Query, description = "A file (`a/b.jar`) or, ending in `/`, a whole folder")),
    responses(
        (status = 200, body = crate::openapi::Removed),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn delete_assets(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let who = authz::content_editor(&st.svc, &headers, &name).await?;
    let path = q.get("path").map(|p| p.trim()).unwrap_or_default();
    let removed = ops::repos::delete_assets(&st.svc, &who.username, &name, path).await?;
    Ok(Json(json!({ "removed": removed })).into_response())
}

// ---- users, grants, tokens ----

fn no_content() -> ApiResult {
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[utoipa::path(
    get, path = "/api/admin/users", tag = "users",
    responses((status = 200, body = Vec<crate::openapi::UserView>)),
)]
async fn list_users(State(st): State<AppState>, headers: HeaderMap) -> ApiResult {
    authz::permitted(&st.svc, &headers, Permission::UserRead).await?;
    Ok(Json(views::users(&st.svc).await?).into_response())
}

#[utoipa::path(
    post, path = "/api/admin/users", tag = "users",
    request_body = ops::users::NewUser,
    responses(
        (status = 201, body = crate::openapi::UserView),
        (status = 400, description = "Invalid name, short password or unknown role", body = crate::openapi::ApiError),
        (status = 409, response = crate::openapi::Conflict),
    ),
)]
async fn create_user(
    State(st): State<AppState>,
    headers: HeaderMap,
    b: axum::body::Bytes,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::UserCreate).await?;
    let n: ops::users::NewUser = body(&b)?;
    let name = n.username.trim().to_string();
    ops::users::create_user(&st.svc, &who, n).await?;
    let user = views::user_view(&st.svc, &name).await?;
    Ok((StatusCode::CREATED, Json(user)).into_response())
}

#[utoipa::path(
    put, path = "/api/admin/users/{user}", tag = "users",
    params(("user" = String, Path, description = "User name")),
    request_body = ops::users::UserChange,
    responses(
        (status = 204, description = "Changed; the user's console connections close"),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
        (status = 409, description = "The last admin keeps the admin role", body = crate::openapi::ApiError),
    ),
)]
async fn update_user(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(user): Path<String>,
    b: axum::body::Bytes,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::UserEdit).await?;
    let change: ops::users::UserChange = body(&b)?;
    ops::users::update_user(&st.svc, &who, &user, change).await?;
    no_content()
}

#[utoipa::path(
    delete, path = "/api/admin/users/{user}", tag = "users",
    params(("user" = String, Path, description = "User name")),
    responses(
        (status = 204, description = "Deleted with their tokens and grants"),
        (status = 404, response = crate::openapi::NotFound),
        (status = 409, response = crate::openapi::Conflict),
    ),
)]
async fn delete_user(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(user): Path<String>,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::UserDelete).await?;
    ops::users::delete_user(&st.svc, &who, &user).await?;
    no_content()
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct Perm {
    perm: String,
}

#[utoipa::path(
    put, path = "/api/admin/users/{user}/permissions/{repo}", tag = "users",
    params(("user" = String, Path, description = "User name"), ("repo" = String, Path, description = "Repository name")),
    request_body = Perm,
    responses(
        (status = 204, description = "Granted"),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn set_perm(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((user, repo)): Path<(String, String)>,
    b: axum::body::Bytes,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::UserEdit).await?;
    let Perm { perm } = body(&b)?;
    ops::users::set_perm(&st.svc, &who, &user, &repo, &perm).await?;
    no_content()
}

#[utoipa::path(
    delete, path = "/api/admin/users/{user}/permissions/{repo}", tag = "users",
    params(("user" = String, Path, description = "User name"), ("repo" = String, Path, description = "Repository name")),
    responses(
        (status = 204, description = "Back to the role's default"),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn revoke_perm(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((user, repo)): Path<(String, String)>,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::UserEdit).await?;
    ops::users::revoke_perm(&st.svc, &who, &user, &repo).await?;
    no_content()
}

#[utoipa::path(
    get, path = "/api/admin/users/{user}/tokens", tag = "tokens",
    params(("user" = String, Path, description = "User name")),
    responses(
        (status = 200, body = Vec<crate::openapi::TokenView>),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn list_tokens(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(user): Path<String>,
) -> ApiResult {
    authz::permitted(&st.svc, &headers, Permission::UserRead).await?;
    let u = ops::users::user(&st.svc, &user).await?;
    let repos = views::repo_names(&st.svc);
    let list: Vec<_> = st
        .svc
        .db
        .user_tokens(u.id)
        .await?
        .iter()
        .map(|t| views::token_view(t, &repos))
        .collect();
    Ok(Json(list).into_response())
}

/// A new API token. `scopes` default to `read`, `write`; no `expiresInDays` (or 0) never expires.
/// `scopes` are `read`, `write`, `admin`, a management permission such as
/// `repo:edit`, or `repo:<name>:read|write|edit` for one repository.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TokenBody {
    name: String,
    #[serde(default = "ops::users::default_scopes")]
    scopes: Vec<String>,
    expires_in_days: Option<i64>,
}

/// The token value is in this response and nowhere else.
#[utoipa::path(
    post, path = "/api/admin/users/{user}/tokens", tag = "tokens",
    params(("user" = String, Path, description = "User name")),
    request_body = TokenBody,
    responses(
        (status = 201, body = crate::openapi::CreatedToken),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn create_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(user): Path<String>,
    b: axum::body::Bytes,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::UserEdit).await?;
    let t: TokenBody = body(&b)?;
    let n = ops::users::NewToken {
        username: user.clone(),
        name: t.name,
        scopes: t.scopes,
        expires_in_days: t.expires_in_days,
        keep: false,
    };
    let c = ops::users::create_token(&st.svc, &who, n).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": c.id, "token": c.token, "username": user,
            "scopes": c.scopes, "expiresAt": c.expires_at,
        })),
    )
        .into_response())
}

#[utoipa::path(
    delete, path = "/api/admin/users/{user}/tokens/{id}", tag = "tokens",
    params(("user" = String, Path, description = "User name"), ("id" = i64, Path)),
    responses(
        (status = 204, description = "Revoked; console connections made with it close"),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn revoke_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((user, id)): Path<(String, i64)>,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::UserEdit).await?;
    ops::users::revoke_token(&st.svc, &who, id, Some(&user)).await?;
    no_content()
}

// ---- jobs ----

/// How long `?wait=true` waits for a job before answering with its current state.
const WAIT_AT_MOST: std::time::Duration = std::time::Duration::from_secs(600);

#[derive(Deserialize, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct WaitQuery {
    /// Answer once the job has ended (at most 10 minutes) instead of with 202.
    #[serde(default)]
    wait: bool,
}

/// A started job: 202 with its id, or with `?wait=true` the finished job.
pub(crate) async fn job_answer(st: &AppState, id: u64, wait: bool) -> ApiResult {
    if !wait {
        return Ok((StatusCode::ACCEPTED, Json(json!({ "jobId": id }))).into_response());
    }
    let job = wait_for_job(st, id).await?;
    Ok(Json(job).into_response())
}

pub(crate) async fn wait_for_job(st: &AppState, id: u64) -> Result<crate::jobs::Job, ApiError> {
    let until = tokio::time::Instant::now() + WAIT_AT_MOST;
    loop {
        let job = st
            .svc
            .jobs
            .get(id)
            .ok_or_else(|| ops::not_found(format!("no job {id}")))?;
        if job.state != crate::jobs::State::Running || tokio::time::Instant::now() >= until {
            return Ok(job);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct InvalidateQuery {
    /// Only paths starting with this; empty for the whole cache.
    #[serde(default)]
    prefix: String,
    /// Answer once the job has ended (at most 10 minutes) instead of with 202.
    #[serde(default)]
    wait: bool,
}

#[utoipa::path(
    post, path = "/api/admin/repos/{name}/invalidate", tag = "jobs",
    params(("name" = String, Path, description = "Repository name"), InvalidateQuery),
    responses(
        (status = 202, description = "Started (proxy repositories only)", body = crate::openapi::JobStarted),
        (status = 200, description = "With `wait=true`: the job once it ended", body = Job),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, description = "No such repository, or nothing cached under the prefix", body = crate::openapi::ApiError),
    ),
)]
async fn invalidate(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<InvalidateQuery>,
) -> ApiResult {
    let who = authz::editor(&st.svc, &headers, &name).await?;
    let id = ops::imports::cache_invalidate(&st.svc, &who.username, &name, &q.prefix).await?;
    job_answer(&st, id, q.wait).await
}

/// `{"path": "/srv/m2", "strip": 0}` imports a
/// server folder; `{"uploadId": "...", "strip": 0}` an archive sent to `/api/admin/uploads`.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ImportBody {
    path: Option<String>,
    upload_id: Option<String>,
    #[serde(default)]
    strip: usize,
}

#[utoipa::path(
    post, path = "/api/admin/repos/{name}/import", tag = "imports",
    params(("name" = String, Path, description = "Repository name"), WaitQuery),
    request_body = ImportBody,
    responses(
        (status = 202, description = "Started (hosted repositories only)", body = crate::openapi::JobStarted),
        (status = 200, description = "With `wait=true`: the job once it ended", body = Job),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, description = "No such repository, folder or upload", body = crate::openapi::ApiError),
    ),
)]
async fn import(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<WaitQuery>,
    b: axum::body::Bytes,
) -> ApiResult {
    let who = authz::content_editor(&st.svc, &headers, &name).await?;
    let ImportBody {
        path,
        upload_id,
        strip,
    } = body(&b)?;
    // Reading a folder of the server reaches its configuration and database.
    if path.is_some() {
        need(
            who.is_admin(),
            "the admin role and scope to read server files",
        )?;
    }
    let id = match (path, upload_id) {
        (Some(dir), None) => {
            ops::imports::import_dir(&st.svc, &who.username, &name, &dir, strip).await?
        }
        (None, Some(up)) => {
            ops::imports::import_archive(&st.svc, &who.username, &name, &up, strip).await?
        }
        _ => return Err(ops::bad("give either path or uploadId").into()),
    };
    job_answer(&st, id, q.wait).await
}

#[derive(Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct AuditQuery {
    /// How many entries (default 100, at most 500; larger values are capped).
    limit: Option<i64>,
    /// An entry id: lists the entries before it, for paging back.
    before: Option<i64>,
    /// Only this user's entries (exact name).
    user: Option<String>,
    /// An `action` prefix such as `repo.`; repeat for several.
    action: Vec<String>,
    /// Text inside the target, ignoring case.
    target: Option<String>,
    /// Entries at or after: Unix seconds, `2026-11-01`, or an age such as `7d`.
    since: Option<String>,
    /// Entries before this time, in the same forms as `since`.
    until: Option<String>,
}

impl AuditQuery {
    /// Reads the query by hand because `action` may repeat.
    fn parse(pairs: Vec<(String, String)>) -> Result<Self, OpError> {
        let mut q = AuditQuery::default();
        let num = |k: &str, v: &str| {
            v.parse::<i64>()
                .map_err(|_| ops::bad(format!("{k} must be a number")))
        };
        for (k, v) in pairs {
            match k.as_str() {
                "limit" => q.limit = Some(num(&k, &v)?),
                "before" => q.before = Some(num(&k, &v)?),
                "user" => q.user = Some(v),
                "action" => q.action.push(v),
                "target" => q.target = Some(v),
                "since" => q.since = Some(v),
                "until" => q.until = Some(v),
                _ => {}
            }
        }
        Ok(q)
    }
}

/// Newest first: `limit` defaults to 100 and is capped at 500, as in `audit.query`;
/// a `limit` below 1 is a bad request.
/// The filters match the console's `audit.query`. The answer stays a plain
/// array; page back with the last `id` as `before`.
#[utoipa::path(
    get, path = "/api/admin/audit", tag = "audit",
    params(AuditQuery),
    responses(
        (status = 200, description = "Audit entries `{ id, at, username, action, target }`, newest first", content_type = "application/json"),
        (status = 400, response = crate::openapi::BadRequest),
    ),
)]
async fn list_audit(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(pairs): Query<Vec<(String, String)>>,
) -> ApiResult {
    authz::permitted(&st.svc, &headers, Permission::SystemRead).await?;
    let q = AuditQuery::parse(pairs)?;
    let limit = ops::audit::page_limit(q.limit)?;
    let f = ops::audit::filter(
        q.user,
        q.action,
        q.target,
        q.since.map(serde_json::Value::String),
        q.until.map(serde_json::Value::String),
    )?;
    Ok(Json(st.svc.db.audit_page(limit, q.before, &f).await?).into_response())
}

#[utoipa::path(
    get, path = "/api/admin/jobs", tag = "jobs",
    responses((status = 200, description = "Running jobs and the last finished ones", body = Vec<Job>)),
)]
async fn list_jobs(State(st): State<AppState>, headers: HeaderMap) -> ApiResult {
    authz::permitted(&st.svc, &headers, Permission::SystemRead).await?;
    Ok(Json(st.svc.jobs.list()).into_response())
}

/// `?wait=true` answers once the job has ended.
#[utoipa::path(
    get, path = "/api/admin/jobs/{id}", tag = "jobs",
    params(("id" = u64, Path), WaitQuery),
    responses(
        (status = 200, body = Job),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn get_job(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Query(q): Query<WaitQuery>,
) -> ApiResult {
    authz::permitted(&st.svc, &headers, Permission::SystemRead).await?;
    let job = if q.wait {
        wait_for_job(&st, id).await?
    } else {
        st.svc
            .jobs
            .get(id)
            .ok_or_else(|| ops::not_found(format!("no job {id}")))?
    };
    Ok(Json(job).into_response())
}

#[utoipa::path(
    delete, path = "/api/admin/jobs/{id}", tag = "jobs",
    params(("id" = u64, Path)),
    responses(
        (status = 200, description = "Stops between files; a finished job is left as it is", body = Job),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn cancel_job(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::SystemEdit).await?;
    let job = ops::imports::cancel_job(&st.svc, &who.username, id).await?;
    Ok(Json(job).into_response())
}

// ---- uploads ----

#[derive(Deserialize, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct UploadQuery {
    /// The file name, used to tell what the file is.
    #[serde(default)]
    name: String,
}

/// Receives a file into temporary storage, for `.../register` or
/// `import.archive`, and says what it looks like.
#[utoipa::path(
    post, path = "/api/admin/uploads", tag = "imports",
    params(UploadQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "The file"),
    responses(
        (status = 201, body = crate::openapi::UploadedArchive),
        (status = 400, response = crate::openapi::BadRequest),
    ),
)]
async fn upload(
    State(st): State<AppState>,
    Query(q): Query<UploadQuery>,
    req: axum::extract::Request,
) -> ApiResult {
    authz::some_editor(&st.svc, req.headers()).await?;
    let name: String = q
        .name
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    let body = req.into_body().into_data_stream();
    let (id, path, kind, size) = st
        .svc
        .uploads
        .receive(body, &name)
        .await
        .map_err(|e| ops::bad(format!("reading body: {e}")))?;
    let detected = tokio::task::spawn_blocking(move || crate::inspect::inspect(&path, &name, kind))
        .await
        .map_err(|e| ops::bad(format!("reading the upload: {e}")))?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "uploadId": id, "kind": kind.map_or("file", |k| k.as_str()), "size": size,
            "expiresIn": crate::uploads::KEEP.as_secs(), "detected": detected,
        })),
    )
        .into_response())
}

#[derive(Deserialize, utoipa::ToSchema)]
struct RegisterUpload {
    repo: String,
    #[serde(flatten)]
    placement: ops::imports::Placement,
}

/// Registers an uploaded file into a hosted repository.
/// Deletes an upload that will not be used.
#[utoipa::path(
    delete, path = "/api/admin/uploads/{id}", tag = "imports",
    params(("id" = String, Path, description = "Upload id")),
    responses((status = 204, description = "Gone, also when it was already used or expired")),
)]
async fn discard_upload(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    authz::some_editor(&st.svc, &headers).await?;
    drop(st.svc.uploads.take(&id));
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[utoipa::path(
    post, path = "/api/admin/uploads/{id}/register", tag = "imports",
    params(("id" = String, Path, description = "Upload id")),
    request_body = RegisterUpload,
    responses(
        (status = 201, body = crate::openapi::MavenUploaded),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
        (status = 409, description = "The rules do not allow redeploying it", body = crate::openapi::ApiError),
    ),
)]
async fn register_upload(
    State(st): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    b: axum::body::Bytes,
) -> ApiResult {
    let r: RegisterUpload = body(&b)?;
    let who = authz::content_editor(&st.svc, &headers, &r.repo).await?;
    let paths = ops::imports::register(&st.svc, &who, &r.repo, &id, r.placement).await?;
    Ok((StatusCode::CREATED, Json(json!({ "paths": paths }))).into_response())
}

/// `?groupId=&artifactId=&version=[&packaging=jar][&classifier=][&generatePom=true]`
/// with the file as the body.
#[utoipa::path(
    post, path = "/api/admin/repos/{name}/upload/maven", tag = "imports",
    params(("name" = String, Path, description = "Repository name"), ops::imports::MavenCoords),
    request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "The file"),
    responses(
        (status = 201, body = crate::openapi::MavenUploaded),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
        (status = 409, description = "The rules do not allow redeploying it", body = crate::openapi::ApiError),
    ),
)]
async fn upload_maven(
    State(st): State<AppState>,
    Path(name): Path<String>,
    Query(c): Query<ops::imports::MavenCoords>,
    req: axum::extract::Request,
) -> ApiResult {
    let who = authz::content_editor(&st.svc, req.headers(), &name).await?;
    let body = req.into_body().into_data_stream();
    let paths = ops::imports::upload_maven(&st.svc, &who.username, &name, c, body).await?;
    Ok((StatusCode::CREATED, Json(json!({ "paths": paths }))).into_response())
}

// ---- bundles ----

#[utoipa::path(
    get, path = "/api/admin/bundles", tag = "bundles",
    responses(
        (status = 200, description = "Files in the bundle folder, newest first", body = Vec<crate::openapi::BundleFile>),
        (status = 503, response = crate::openapi::Unavailable),
    ),
)]
async fn list_bundles(State(st): State<AppState>, headers: HeaderMap) -> ApiResult {
    authz::permitted(&st.svc, &headers, Permission::SystemRead).await?;
    Ok(Json(ops::bundles::list(&st.svc).await?).into_response())
}

/// Body: `bundle.export`'s arguments. The finished job's result lists the
/// part files with their download URLs.
#[utoipa::path(
    post, path = "/api/admin/bundles/export", tag = "bundles",
    params(WaitQuery),
    request_body(content = Option<ops::bundles::ExportArgs>, description = "Empty for everything"),
    responses(
        (status = 202, body = crate::openapi::JobStarted),
        (status = 200, description = "With `wait=true`: the job; `result.parts[].url` downloads the parts", body = Job),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, description = "Nothing to export", body = crate::openapi::ApiError),
        (status = 409, description = "A bundle of that name exists", body = crate::openapi::ApiError),
    ),
)]
async fn export_bundle(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<WaitQuery>,
    b: axum::body::Bytes,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::SystemEdit).await?;
    need(who.holds(Scope::Read), "the read scope")?;
    let args: ops::bundles::ExportArgs = if b.is_empty() {
        Default::default()
    } else {
        body(&b)?
    };
    let id = ops::bundles::export(&st.svc, &who.username, args).await?;
    job_answer(&st, id, q.wait).await
}

#[utoipa::path(
    post, path = "/api/admin/bundles/import", tag = "bundles",
    params(WaitQuery),
    request_body = ops::bundles::ImportArgs,
    responses(
        (status = 202, body = crate::openapi::JobStarted),
        (status = 200, description = "With `wait=true`: the job once it ended", body = Job),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn import_bundle(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<WaitQuery>,
    b: axum::body::Bytes,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::SystemEdit).await?;
    need(who.holds(Scope::Write), "the write scope")?;
    let args: ops::bundles::ImportArgs = body(&b)?;
    if args.path.is_some() {
        need(
            who.is_admin(),
            "the admin role and scope to read server files",
        )?;
    }
    if args.create {
        need(
            who.may(Permission::RepoCreate),
            "the repo:create permission",
        )?;
    }
    let id = ops::bundles::import(&st.svc, &who.username, args).await?;
    job_answer(&st, id, q.wait).await
}

#[utoipa::path(
    get, path = "/api/admin/bundles/{file}", tag = "bundles",
    params(("file" = String, Path, description = "Bundle part file name")),
    responses(
        (status = 200, description = "The part", content_type = "application/x-tar", body = Vec<u8>),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn download_bundle(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(file): Path<String>,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::SystemEdit).await?;
    need(who.holds(Scope::Read), "the read scope")?;
    let path = ops::bundles::bundle_file(&st.svc, &file)?;
    let f = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ops::not_found(format!("no bundle file {file}")).into())
        }
        Err(e) => return Err(anyhow::Error::from(e).into()),
    };
    let len = f.metadata().await.map_err(anyhow::Error::from)?.len();
    let body =
        axum::body::Body::from_stream(tokio_util::io::ReaderStream::with_capacity(f, 1 << 16));
    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/x-tar".to_string(),
            ),
            (axum::http::header::CONTENT_LENGTH, len.to_string()),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{file}\""),
            ),
        ],
        body,
    )
        .into_response())
}

/// Stores the body as a bundle part in the server's bundle folder.
#[utoipa::path(
    put, path = "/api/admin/bundles/{file}", tag = "bundles",
    params(("file" = String, Path, description = "Bundle part file name")),
    request_body(content = Vec<u8>, content_type = "application/x-tar"),
    responses(
        (status = 201, body = crate::openapi::BundleReceived),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 409, response = crate::openapi::Conflict),
    ),
)]
async fn upload_bundle(
    State(st): State<AppState>,
    Path(file): Path<String>,
    req: axum::extract::Request,
) -> ApiResult {
    let who = authz::permitted(&st.svc, req.headers(), Permission::SystemEdit).await?;
    let body = req.into_body().into_data_stream();
    let size = ops::bundles::receive(&st.svc, &who.username, &file, body).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "file": file, "size": size })),
    )
        .into_response())
}

#[utoipa::path(
    delete, path = "/api/admin/bundles/{file}", tag = "bundles",
    params(("file" = String, Path, description = "Bundle part file name")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn delete_bundle(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(file): Path<String>,
) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::SystemEdit).await?;
    ops::bundles::delete(&st.svc, &who.username, &file).await?;
    no_content()
}

// ---- rule sets ----

/// Reads `formats.extraDir` again and re-applies every repository's rules
/// (the console's `rules.reload`, SIGHUP on Unix).
#[utoipa::path(
    post, path = "/api/admin/rules/reload", tag = "rules",
    responses(
        (status = 200, body = ops::rules::Reloaded),
        (status = 400, description = "A rule set does not parse, or a repository's `ruleOverrides` no longer apply. Nothing changed.", body = crate::openapi::ApiError),
        (status = 409, description = "A rule set that repositories use is gone. Nothing changed.", body = crate::openapi::ApiError),
    ),
)]
async fn reload_rules(State(st): State<AppState>, headers: HeaderMap) -> ApiResult {
    let who = authz::permitted(&st.svc, &headers, Permission::SystemEdit).await?;
    let r = ops::rules::reload(&st.svc, &who.username).await?;
    Ok(Json(r).into_response())
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
struct SeedQuery {
    /// Check the seed and report what would be made, without making it.
    #[serde(default)]
    dry_run: bool,
}

/// Creates repositories, users, grants and tokens from a seed (docs/architecture.md 8.7).
/// Names that exist are skipped. Passwords are given as `{ value }`. New
/// token values are in the answer, once. Administrators only.
#[utoipa::path(
    post, path = "/api/admin/seed", tag = "users",
    params(SeedQuery),
    request_body(content = String, content_type = "application/yaml", description = "The seed file: repositories, users, tokens (JSON is accepted too)"),
    responses(
        (status = 200, description = "What was made, skipped or failed", body = ops::seed::Report),
        (status = 400, response = crate::openapi::BadRequest),
    ),
)]
async fn seed(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SeedQuery>,
    b: axum::body::Bytes,
) -> ApiResult {
    let who = authz::caller(&st.svc, &headers).await?;
    authz::need(who.is_admin(), "the admin role")?;
    let text = std::str::from_utf8(&b).map_err(|_| ops::bad("the seed is not UTF-8"))?;
    let parsed = ops::seed::parse(text)?;
    let report = ops::seed::run(&st.svc, parsed, ops::seed::Source::Rest, &who, q.dry_run).await?;
    Ok(Json(report).into_response())
}
