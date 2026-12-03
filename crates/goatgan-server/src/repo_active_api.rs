//! `PUT /api/admin/repos/{name}/active`: the REST side of the
//! `repo.setActive` console command (same `crate::ops::repo_active` code).

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::put;
use axum::{Json, Router};
use serde::Deserialize;

use crate::admin_api::{body, ApiError};
use crate::authz;
use crate::console::views;
use crate::http::AppState;
use crate::ops;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/admin/repos/{name}/active", put(set_active))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetActive {
    pub active: bool,
}

/// Enables or disables a repository. A disabled one refuses every request and
/// groups leave it out; its definition and files stay.
#[utoipa::path(
    put, path = "/api/admin/repos/{name}/active", tag = "repositories",
    params(("name" = String, Path, description = "Repository name")),
    request_body = SetActive,
    responses(
        (status = 200, body = crate::openapi::RepoView),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn set_active(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    b: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let who = authz::editor(&st.svc, &headers, &name).await?;
    let SetActive { active } = body(&b)?;
    let r = ops::repo_active::set_active(&st.svc, &who.username, &name, active).await?;
    Ok(Json(views::repo_view(&st.svc, &r).await?).into_response())
}
