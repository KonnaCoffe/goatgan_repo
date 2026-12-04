//! Console login: `POST /api/admin/login`, `POST /api/admin/logout`, `GET /api/admin/me`
//! and the session cookie they manage.
//!
//! A session is a random id in an `HttpOnly`, `SameSite=Strict` cookie; the
//! database keeps its SHA-256 (`console_sessions`), so logins survive a
//! restart and a logout or password change ends them for good.
//! Failed logins are slowed down per client and user name ([`crate::throttle`]).

use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::auth;
use crate::db::now_unix;
use crate::events::Revoked;
use crate::http::AppState;

pub const COOKIE: &str = "goatgan_session";
/// Cookie-authenticated writes must carry this header with value `goatgan`.
/// Pages on other origins cannot add it without a CORS preflight, which this
/// server never grants (the CSRF guard).
pub const CSRF_HEADER: &str = "x-requested-with";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/admin/login", post(login))
        .route("/api/admin/logout", post(logout))
        .route("/api/admin/me", get(me))
}

fn error(status: StatusCode, code: &str, msg: &str) -> Response {
    (status, Json(json!({ "error": msg, "code": code }))).into_response()
}

/// The session cookie's value, if the request carries one.
pub fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

/// Guards the browser side of the console, in front of every route:
/// cookie-authenticated writes must come from the console's own scripts,
/// another site's page cannot write with a Basic login the browser cached
/// (other `Authorization` headers are not affected), and the
/// console's requests never get `WWW-Authenticate`, which would make the
/// browser pop up its own password dialog over the login screen.
pub async fn browser_guard(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let h = req.headers();
    let from_console = h.get(CSRF_HEADER).and_then(|v| v.to_str().ok()) == Some("goatgan");
    let unsafe_method = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if unsafe_method
        && !from_console
        && !h.contains_key(header::AUTHORIZATION)
        && session_cookie(h).is_some()
    {
        return error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "missing X-Requested-With header",
        );
    }
    let basic = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.get(..6))
        .is_some_and(|v| v.eq_ignore_ascii_case("basic "));
    if unsafe_method && !from_console && basic && st.console.cross_origin(h) {
        return error(StatusCode::FORBIDDEN, "forbidden", "cross-origin request");
    }
    let mut resp = next.run(req).await;
    if from_console {
        resp.headers_mut().remove(header::WWW_AUTHENTICATE);
    }
    resp
}

fn cookie(value: &str, max_age: i64, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{COOKIE}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Strict{secure}"
    ))
    .expect("cookie characters are URL-safe base64")
}

/// HTTPS when the configured base URL says so or a TLS proxy in front says so.
fn is_https(base_https: bool, headers: &HeaderMap) -> bool {
    base_https
        || headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').next().unwrap_or_default().trim() == "https")
}

#[derive(Deserialize, utoipa::ToSchema)]
struct LoginBody {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

/// Starts a console session (admins only) and sets the `goatgan_session` cookie
/// (`HttpOnly`, `SameSite=Strict`, `Secure` over HTTPS).
#[utoipa::path(
    post, path = "/api/admin/login", tag = "console", security(()),
    request_body = LoginBody,
    responses(
        (status = 200, description = "Logged in; `Set-Cookie: goatgan_session=...`", body = crate::openapi::Account),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 401, description = "Wrong user name or password (`code: unauthorized`)", body = crate::openapi::ApiError),
        (status = 403, description = "Not an admin (`code: forbidden`)", body = crate::openapi::ApiError),
        (status = 429, description = "Too many failures; wait `retryAfter` seconds", body = crate::openapi::Throttled),
    ),
)]
async fn login(State(st): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    // Behind trusted reverse proxies, the address they saw (server.trustedProxies).
    let from = st.console.client_addr.of(&parts.extensions, &parts.headers);
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024).await else {
        return error(StatusCode::BAD_REQUEST, "bad_request", "body too large");
    };
    let Ok(b) = serde_json::from_slice::<LoginBody>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "bad_request", "invalid JSON body");
    };
    let limiter = &st.svc.logins;
    if let Some(wait) = limiter.check(&from, &b.username) {
        return throttled(wait);
    }
    let user = match auth::check_password(&st.svc.db, &b.username, &b.password).await {
        Ok(u) => u,
        Err(e) => {
            tracing::error!(err = %e, "console login");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "internal error",
            );
        }
    };
    let Some(user) = user else {
        limiter.failure(&from, &b.username);
        tracing::info!(user = %b.username, client = %from, "console login failed");
        return error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid username or password",
        );
    };
    limiter.success(&from, &b.username);
    // The console is for administrators; nobody else gets a session.
    if user.role != "admin" {
        return error(StatusCode::FORBIDDEN, "forbidden", "admin role required");
    }
    let id = auth::new_session_id();
    if let Err(e) = st
        .svc
        .db
        .create_session(
            &auth::hash_token(&id),
            user.id,
            now_unix() + auth::SESSION_TTL,
        )
        .await
    {
        tracing::error!(err = %e, "store console session");
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal error",
        );
    }
    st.svc.audit(&user.username, "console.login", &from).await;
    let mut resp = Json(json!({ "username": user.username, "role": user.role })).into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        cookie(
            &id,
            auth::SESSION_TTL,
            is_https(st.console.https(), &parts.headers),
        ),
    );
    resp
}

fn throttled(wait: Duration) -> Response {
    let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
    let mut r = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "error": "too many failed authentication attempts, try again later",
            "code": "throttled",
            "retryAfter": secs,
        })),
    )
        .into_response();
    r.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(secs));
    r
}

/// Ends this browser's session and closes the console connections made with it.
#[utoipa::path(
    post, path = "/api/admin/logout", tag = "console", security(("session" = []), ()),
    responses((status = 204, description = "Logged out; the cookie is cleared")),
)]
async fn logout(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(v) = session_cookie(&headers) {
        let hash = auth::hash_token(v);
        let who = st.svc.db.session_user(&hash).await.ok().flatten();
        match st.svc.db.delete_session(&hash).await {
            Ok(Some(id)) => st.svc.events.revoke(Revoked::Session(id)),
            Ok(None) => {}
            Err(e) => {
                tracing::error!(err = %e, "console logout");
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "internal error",
                );
            }
        }
        if let Some(u) = who {
            st.svc.audit(&u.username, "console.logout", "").await;
        }
    }
    let mut r = StatusCode::NO_CONTENT.into_response();
    r.headers_mut().insert(
        header::SET_COOKIE,
        cookie("", 0, is_https(st.console.https(), &headers)),
    );
    r
}

/// Who the session cookie (or `Authorization` header) belongs to; admins only.
#[utoipa::path(
    get, path = "/api/admin/me", tag = "console",
    responses((status = 200, body = crate::openapi::Account)),
)]
async fn me(State(st): State<AppState>, headers: HeaderMap) -> Response {
    match crate::http::require_admin(&st.svc, &headers).await {
        Ok(p) => Json(json!({ "username": p.username, "role": p.role })).into_response(),
        Err(r) => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_parsing() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; goatgan_session=abc; b=2"),
        );
        assert_eq!(session_cookie(&h), Some("abc"));
        h.insert(header::COOKIE, HeaderValue::from_static("goatgan_session="));
        assert_eq!(session_cookie(&h), None);
    }
}
