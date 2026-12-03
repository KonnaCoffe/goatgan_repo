//! `/api/admin/…/cleanup`, `/api/admin/gc` and `/api/admin/blobs/verify`:
//! the REST side of the `cleanup.*`, `gc.run` and `blobs.verify` console
//! commands (same `crate::ops::cleanup` code).

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;

use crate::admin_api::{body, job_answer, ApiError};
use crate::authz;
use crate::config::CleanupPolicy;
use crate::http::AppState;
use crate::ops;
use crate::permissions::Permission;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/admin/repos/{name}/cleanup", post(cleanup))
        .route("/api/admin/gc", post(gc))
        .route("/api/admin/blobs/verify", post(verify))
}

#[derive(Deserialize, Default, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
struct RunQuery {
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    wait: bool,
}

/// `?dryRun=true` answers with the plan (200). Otherwise starts a job (202
/// `{ jobId }`, or the finished job with `?wait=true`). An optional body is a
/// policy to use instead of the repository's own.
#[utoipa::path(
    post, path = "/api/admin/repos/{name}/cleanup", tag = "maintenance",
    params(("name" = String, Path, description = "Repository name"), RunQuery),
    request_body(content = Option<CleanupPolicy>, description = "A policy to use instead of the repository's own `settings.cleanup`"),
    responses(
        (status = 200, description = "With `dryRun=true`: the plan, nothing removed; with `wait=true`: the job once it ended", content_type = "application/json"),
        (status = 202, body = crate::openapi::JobStarted),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
        (status = 409, response = crate::openapi::Conflict),
    ),
)]
async fn cleanup(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<RunQuery>,
    b: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let who = authz::content_editor(&st.svc, &headers, &name).await?;
    let policy: Option<CleanupPolicy> = if b.is_empty() { None } else { Some(body(&b)?) };
    if q.dry_run {
        let plan = ops::cleanup::preview(&st.svc, &name, policy).await?;
        return Ok(Json(plan).into_response());
    }
    let id = ops::cleanup::run(&st.svc, &who.username, &name, policy).await?;
    job_answer(&st, id, q.wait).await
}

/// Blob GC as a job; `?dryRun=true` only counts.
#[utoipa::path(
    post, path = "/api/admin/gc", tag = "maintenance",
    params(RunQuery),
    responses(
        (status = 202, body = crate::openapi::JobStarted),
        (status = 200, description = "With `wait=true`: the job once it ended", body = crate::jobs::Job),
        (status = 409, response = crate::openapi::Conflict),
    ),
)]
async fn gc(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<RunQuery>,
) -> Result<Response, ApiError> {
    let who = authz::permitted(&st.svc, &headers, Permission::SystemEdit).await?;
    let id = ops::cleanup::gc(&st.svc, &who.username, q.dry_run).await?;
    job_answer(&st, id, q.wait).await
}

#[derive(Deserialize, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct WaitQuery {
    #[serde(default)]
    wait: bool,
}

/// Reads every blob back and checks it against its sha256 address, as a job.
/// The result counts `corrupt` and `missing` blobs and lists the first ones
/// with the assets holding them. Nothing is repaired or removed.
#[utoipa::path(
    post, path = "/api/admin/blobs/verify", tag = "maintenance",
    params(WaitQuery),
    responses(
        (status = 202, body = crate::openapi::JobStarted),
        (status = 200, description = "With `wait=true`: the job once it ended", body = crate::jobs::Job),
        (status = 409, response = crate::openapi::Conflict),
    ),
)]
async fn verify(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<WaitQuery>,
) -> Result<Response, ApiError> {
    let who = authz::permitted(&st.svc, &headers, Permission::SystemEdit).await?;
    let id = ops::cleanup::verify(&st.svc, &who.username).await?;
    job_answer(&st, id, q.wait).await
}
