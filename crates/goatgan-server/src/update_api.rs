//! `/api/admin/update…`: the REST side of the `update.*` console commands
//! (same `crate::ops::update` code, docs/architecture.md 14.5).

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};

use crate::admin_api::{body, ApiError};
use crate::auth::Principal;
use crate::authz;
use crate::http::AppState;
use crate::ops::{self, update::Apply};
use crate::permissions::Permission;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/admin/update", get(status))
        .route("/api/admin/update/packages/{file}", put(upload))
        .route("/api/admin/update/apply", post(apply).delete(cancel))
}

/// Installing software is for an administrator signed in with a password
/// (the console or Basic), never for a token.
async fn installer(st: &AppState, headers: &HeaderMap) -> Result<Principal, Response> {
    let who = authz::caller(&st.svc, headers).await?;
    authz::need(who.is_admin(), "the admin role")?;
    authz::need(
        who.token_id.is_none(),
        "a password sign-in; tokens cannot install updates",
    )?;
    Ok(who)
}

/// The running version, whether remote update is set up, the staged
/// package, a scheduled or running apply, and the last outcome.
#[utoipa::path(
    get, path = "/api/admin/update", tag = "update",
    responses((status = 200, body = ops::update::Status)),
)]
async fn status(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    authz::permitted(&st.svc, &headers, Permission::SystemRead).await?;
    Ok(Json(ops::update::status(&st.svc).await?).into_response())
}

/// Takes an update package (`goatgan-<version>-<os>-<arch>.update`), checks its
/// signature, files, platform and version, and keeps it staged.
#[utoipa::path(
    put, path = "/api/admin/update/packages/{file}", tag = "update",
    params(("file" = String, Path, description = "The package's file name, for the audit record")),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = 201, body = ops::update::Staged),
        (status = 400, description = "Refused: the message starts with bad_package, bad_signature, bad_checksum, wrong_platform, wrong_install, not_newer or too_old_to_upgrade_from", body = crate::openapi::ApiError),
        (status = 409, response = crate::openapi::Conflict),
        (status = 503, response = crate::openapi::Unavailable),
    ),
)]
async fn upload(
    State(st): State<AppState>,
    Path(file): Path<String>,
    req: axum::extract::Request,
) -> Result<Response, ApiError> {
    let who = installer(&st, req.headers()).await?;
    let name: String = file.chars().filter(|c| !c.is_control()).take(200).collect();
    let body = req.into_body().into_data_stream();
    let staged = ops::update::receive(&st.svc, &who.username, &name, body).await?;
    Ok((StatusCode::CREATED, Json(staged)).into_response())
}

/// Hands the staged package to the update helper now, or at `at`.
#[utoipa::path(
    post, path = "/api/admin/update/apply", tag = "update",
    request_body = Apply,
    responses(
        (status = 200, body = ops::update::Status),
        (status = 403, description = "Not an administrator signed in with a password, or the password is wrong", body = crate::openapi::ApiError),
        (status = 404, response = crate::openapi::NotFound),
        (status = 409, response = crate::openapi::Conflict),
        (status = 503, response = crate::openapi::Unavailable),
    ),
)]
async fn apply(
    State(st): State<AppState>,
    headers: HeaderMap,
    b: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let who = installer(&st, &headers).await?;
    let a: Apply = body(&b)?;
    Ok(Json(ops::update::apply(&st.svc, &who, a).await?).into_response())
}

/// Cancels a scheduled apply and removes the staged package.
#[utoipa::path(
    delete, path = "/api/admin/update/apply", tag = "update",
    responses(
        (status = 200, body = ops::update::Status),
        (status = 409, response = crate::openapi::Conflict),
    ),
)]
async fn cancel(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let who = installer(&st, &headers).await?;
    Ok(Json(ops::update::cancel(&st.svc, &who.username).await?).into_response())
}
