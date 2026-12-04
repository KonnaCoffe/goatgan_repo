//! `/api/admin/server/endpoint` and `/api/admin/server/firewall`: the REST side
//! of the `server.*` console commands (same `crate::ops::server` code).

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};

use crate::admin_api::{body, ApiError};
use crate::authz;
use crate::http::AppState;
use crate::ops::{self, server::SetEndpoint, server::SetFirewall};
use crate::permissions::Permission;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/admin/server/endpoint", get(show).put(set))
        .route(
            "/api/admin/server/firewall",
            get(firewall_show).put(firewall_set),
        )
}

/// The listen address and base URL in effect, and which of them the console changed.
#[utoipa::path(
    get, path = "/api/admin/server/endpoint", tag = "server",
    responses((status = 200, body = crate::endpoint::Current)),
)]
pub(crate) async fn show(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    authz::permitted(&st.svc, &headers, Permission::SystemRead).await?;
    Ok(Json(st.svc.endpoint.get()).into_response())
}

/// Changes the listen address and base URL. They are kept in the database and
/// win over the configuration file; `null` goes back to the file's value.
/// A new listen address is opened at once and the old one closes ten seconds later.
/// Needs the `admin` role and scope.
#[utoipa::path(
    put, path = "/api/admin/server/endpoint", tag = "server",
    request_body = SetEndpoint,
    responses(
        (status = 200, body = crate::endpoint::Current),
        (status = 400, response = crate::openapi::BadRequest),
    ),
)]
pub(crate) async fn set(
    State(st): State<AppState>,
    headers: HeaderMap,
    b: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let who = authz::permitted(&st.svc, &headers, Permission::SystemEdit).await?;
    // Reset mails, the Docker token realm and npm web login send people and
    // their credentials to `baseUrl`.
    authz::need(who.is_admin(), "the admin role and scope")?;
    let req: SetEndpoint = body(&b)?;
    let cur = ops::server::set_endpoint(&st.svc, &who.username, req).await?;
    st.console.publish_status();
    Ok(Json(cur).into_response())
}

/// The firewall in use and whether other machines may connect on the listen port.
#[utoipa::path(
    get, path = "/api/admin/server/firewall", tag = "server",
    responses((status = 200, body = crate::host::firewall::Status)),
)]
pub(crate) async fn firewall_show(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    authz::permitted(&st.svc, &headers, Permission::SystemRead).await?;
    Ok(Json(ops::server::firewall_status(&st.svc).await?).into_response())
}

/// Adds (`allow: true`) or removes the firewall rule: a rule for goatgan.exe on
/// Windows, the listen port in firewalld or ufw on Linux.
#[utoipa::path(
    put, path = "/api/admin/server/firewall", tag = "server",
    request_body = SetFirewall,
    responses(
        (status = 200, body = crate::host::firewall::Status),
        (status = 400, response = crate::openapi::BadRequest),
    ),
)]
pub(crate) async fn firewall_set(
    State(st): State<AppState>,
    headers: HeaderMap,
    b: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let who = authz::permitted(&st.svc, &headers, Permission::SystemEdit).await?;
    let req: SetFirewall = body(&b)?;
    Ok(Json(ops::server::set_firewall(&st.svc, &who.username, req).await?).into_response())
}
