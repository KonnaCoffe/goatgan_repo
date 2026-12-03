//! `/api/account`: what a signed-in user sees and changes about themselves,
//! and the `/account` page.
//!
//! Changes need the password itself (Basic) or a console session. An API token
//! cannot make them, whatever its scopes: a leaked token must not be able to
//! take the account over or lock its owner out.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::admin_api::{body, ApiError};
use crate::auth::{self, Denied, Principal};
use crate::http::AppState;
use crate::ops::{self, account::ProfileChange};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/account", get(page))
        .route("/api/account", get(show).put(update))
        .route("/api/account/password", post(change_password))
        .route("/api/account/tokens", delete(revoke_tokens))
}

async fn page() -> Response {
    super::page(include_str!("pages/account.html"))
}

/// The signed-in user.
async fn signed_in(st: &AppState, headers: &HeaderMap) -> Result<Principal, ApiError> {
    match crate::http::principal(&st.svc, headers).await {
        Ok(Some(p)) => Ok(p),
        Ok(None) => Err(ApiError::Auth(Box::new(crate::http::unauthorized()))),
        Err(r) => Err(ApiError::Auth(Box::new(r))),
    }
}

/// The signed-in user, if they may change their own account.
async fn owner(st: &AppState, headers: &HeaderMap) -> Result<Principal, ApiError> {
    let p = signed_in(st, headers).await?;
    if p.scopes.is_some() {
        return Err(ops::forbidden(ops::account::NOT_WITH_A_TOKEN).into());
    }
    Ok(p)
}

/// Asks for the password again. Wrong ones are throttled like logins.
async fn confirm_password(st: &AppState, p: &Principal, password: &str) -> Result<(), ApiError> {
    let client = crate::client_addr::current();
    let checked =
        auth::password_login(&st.svc.db, &st.svc.logins, &client, &p.username, password).await?;
    match checked {
        Ok(_) => Ok(()),
        Err(Denied::Invalid) => Err(ops::forbidden("the current password is wrong").into()),
        Err(Denied::Throttled(wait)) => Err(ApiError::Auth(Box::new(super::too_many(
            wait,
            "too many failed authentication attempts, try again later",
        )))),
    }
}

/// A user's own account.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    pub username: String,
    pub role: String,
    /// Empty: not set.
    pub display_name: String,
    /// Empty: not set, so no password reset by mail.
    pub email: String,
}

async fn view(st: &AppState, p: &Principal) -> Result<Json<AccountView>, ApiError> {
    let profile = ops::account::profile(&st.svc, p.user_id).await?;
    Ok(Json(AccountView {
        username: p.username.clone(),
        role: p.role.clone(),
        display_name: profile.display_name,
        email: profile.email,
    }))
}

/// The caller's account. A token may read it.
#[utoipa::path(
    get, path = "/api/account", tag = "account",
    responses((status = 200, body = AccountView)),
)]
async fn show(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let p = signed_in(&st, &headers).await?;
    Ok(view(&st, &p).await?.into_response())
}

/// Fields left out stay as they are; `""` clears one.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AccountChange {
    display_name: Option<String>,
    email: Option<String>,
    /// Needed to change the address: whoever receives reset mail there can set
    /// the password.
    current_password: Option<String>,
}

/// Changes the caller's display name and mail address.
#[utoipa::path(
    put, path = "/api/account", tag = "account",
    request_body = AccountChange,
    responses(
        (status = 200, body = AccountView),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 409, description = "Another account has the address", body = crate::openapi::ApiError),
        (status = 429, description = "Too many wrong passwords", body = crate::openapi::Throttled),
    ),
)]
async fn update(
    State(st): State<AppState>,
    headers: HeaderMap,
    b: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let p = owner(&st, &headers).await?;
    let c: AccountChange = body(&b)?;
    let current = ops::account::profile(&st.svc, p.user_id).await?;
    if c.email.as_ref().is_some_and(|e| e.trim() != current.email) {
        let Some(password) = &c.current_password else {
            return Err(ops::bad("currentPassword is required to change the email").into());
        };
        confirm_password(&st, &p, password).await?;
    }
    let change = ProfileChange {
        display_name: c.display_name,
        email: c.email,
    };
    ops::account::set_profile(&st.svc, &p.username, &p.username, change).await?;
    Ok(view(&st, &p).await?.into_response())
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PasswordChange {
    current_password: String,
    new_password: String,
}

/// Changes the caller's password. All their console sessions end; API tokens
/// keep working.
#[utoipa::path(
    post, path = "/api/account/password", tag = "account",
    request_body = PasswordChange,
    responses(
        (status = 204, description = "Changed"),
        (status = 400, description = "The new password breaks the rules", body = crate::openapi::ApiError),
        (status = 429, description = "Too many wrong passwords", body = crate::openapi::Throttled),
    ),
)]
async fn change_password(
    State(st): State<AppState>,
    headers: HeaderMap,
    b: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let p = owner(&st, &headers).await?;
    let c: PasswordChange = body(&b)?;
    ops::account::check_password(&st.svc, &c.new_password)?;
    confirm_password(&st, &p, &c.current_password).await?;
    ops::account::change_password(&st.svc, &p.username, p.user_id, &p.username, c.new_password)
        .await?;
    Ok(axum::http::StatusCode::NO_CONTENT.into_response())
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct Revoked {
    /// How many tokens were deleted.
    pub revoked: u64,
}

/// Deletes every API token of the caller, including those `npm login` made.
#[utoipa::path(
    delete, path = "/api/account/tokens", tag = "account",
    responses((status = 200, body = Revoked)),
)]
async fn revoke_tokens(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let p = owner(&st, &headers).await?;
    let revoked = ops::account::revoke_all_tokens(&st.svc, p.user_id, &p.username).await?;
    Ok(Json(Revoked { revoked }).into_response())
}
