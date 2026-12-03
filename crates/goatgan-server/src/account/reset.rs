//! Password reset by mail: `/api/account/password-reset/*` and the
//! `/password-reset` page. Three steps (request, check, set), with the
//! token hashed in the database, a short lifetime and request limits.
//!
//! The answer to a request is the same whether or not an account has the
//! address, and is sent before the lookup, so neither it nor its timing says
//! which accounts exist. The token travels in the link's fragment and in request
//! bodies, never in a URL a server or proxy logs.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use lettre::Address;
use serde::Deserialize;

use super::mail::Mailer;
use crate::auth;
use crate::db::now_unix;
use crate::http::{self, AppState};
use crate::ops::{self, OpError};
use crate::service::Service;

/// How long a reset link works.
pub const LINK_TTL: Duration = Duration::from_secs(30 * 60);
const WINDOW: Duration = Duration::from_secs(15 * 60);
/// Requests per client address per window.
const PER_CLIENT: u32 = 10;
/// Mails per recipient per window.
const PER_ADDRESS: u32 = 3;
const MAX_TRACKED: usize = 20_000;

pub(crate) struct ResetMail {
    mailer: Mailer,
    /// The configured `server.baseUrl`, the only source of links.
    base_url: String,
}

impl ResetMail {
    pub(super) fn new(mailer: Mailer, base_url: String) -> Self {
        Self { mailer, base_url }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Send,
    /// This address has had its share. Answered like `Send`.
    Skip,
    /// This client has to wait.
    Wait(Duration),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Client(String),
    Address(String),
}

/// Counts reset requests in fixed windows. Every request counts, for an address
/// with an account or without.
#[derive(Default)]
pub(crate) struct RequestLimiter {
    windows: Mutex<HashMap<Key, (Instant, u32)>>,
}

impl RequestLimiter {
    pub(crate) fn admit(&self, client: &str, address: &str) -> Admission {
        self.admit_at(Instant::now(), client, address)
    }

    fn admit_at(&self, now: Instant, client: &str, address: &str) -> Admission {
        let mut map = self.windows.lock().unwrap();
        if map.len() >= MAX_TRACKED {
            map.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
            if map.len() >= MAX_TRACKED {
                return Admission::Wait(WINDOW);
            }
        }
        let mut count = |key: Key| {
            let (start, n) = map.entry(key).or_insert((now, 0));
            if now.duration_since(*start) >= WINDOW {
                (*start, *n) = (now, 0);
            }
            *n = n.saturating_add(1);
            (*n, WINDOW - now.duration_since(*start))
        };
        let (n, left) = count(Key::Client(network(client)));
        if n > PER_CLIENT {
            return Admission::Wait(left);
        }
        let (n, _) = count(Key::Address(address.to_ascii_lowercase()));
        if n > PER_ADDRESS {
            return Admission::Skip;
        }
        Admission::Send
    }
}

/// What one client's requests are counted under. An IPv6 host picks from a
/// whole /64, so that is one client.
fn network(client: &str) -> String {
    match client.parse::<IpAddr>() {
        Ok(IpAddr::V6(a)) => {
            let [a, b, c, d, ..] = a.segments();
            format!("{a:x}:{b:x}:{c:x}:{d:x}::/64")
        }
        _ => client.to_string(),
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/password-reset", get(page))
        .route("/api/account/password-reset/request", post(request))
        .route("/api/account/password-reset/check", post(check))
        .route("/api/account/password-reset/confirm", post(confirm))
}

async fn page() -> Response {
    super::page(include_str!("pages/password_reset.html"))
}

fn unavailable() -> Response {
    ops::not_found("password reset by mail is not available; ask an administrator").into_response()
}

fn bad_link() -> Response {
    ops::not_found("this reset link is not valid any more").into_response()
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct ResetRequest {
    email: String,
}

/// Mails a reset link to the account with this address, if there is one.
#[utoipa::path(
    post, path = "/api/account/password-reset/request", tag = "account", security(()),
    request_body = ResetRequest,
    responses(
        (status = 202, description = "Accepted, whether or not an account has the address"),
        (status = 400, description = "Not a mail address", body = crate::openapi::ApiError),
        (status = 403, description = "No `X-Requested-With: goatgan` header", body = crate::openapi::ApiError),
        (status = 404, description = "This server sends no reset mail", body = crate::openapi::ApiError),
        (status = 429, description = "Too many requests from this client", body = crate::openapi::Throttled),
    ),
)]
async fn request(State(st): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let b: ResetRequest = match super::public_body(&parts.headers, body).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    if st.svc.accounts.reset_mail().is_none() {
        return unavailable();
    }
    let Ok(address) = b.email.trim().parse::<Address>() else {
        return ops::bad("not a mail address").into_response();
    };
    let client = crate::client_addr::current();
    match st
        .svc
        .accounts
        .reset_requests
        .admit(&client, address.as_ref())
    {
        Admission::Wait(wait) => {
            return super::too_many(wait, "too many password reset requests, try again later")
        }
        Admission::Skip => {
            tracing::info!(client = %client, "password reset mail limit for an address reached");
        }
        Admission::Send => {
            let svc = st.svc.clone();
            tokio::spawn(async move { send_link(svc, address, client).await });
        }
    }
    StatusCode::ACCEPTED.into_response()
}

/// Runs after the request is answered; failures only reach the log.
async fn send_link(svc: Arc<Service>, address: Address, client: String) {
    let Some(reset) = svc.accounts.reset_mail() else {
        return;
    };
    let sent = async {
        let Some(user) = svc.db.user_by_email(address.as_ref()).await? else {
            tracing::info!(client = %client, "password reset requested for an unknown address");
            return anyhow::Ok(());
        };
        // The stored address, not the typed one: they may differ in case.
        let to: Address = svc
            .db
            .profile(user.id)
            .await?
            .unwrap_or_default()
            .email
            .parse()?;
        let token = auth::new_session_id();
        let expires = now_unix() + LINK_TTL.as_secs() as i64;
        let hash = auth::hash_token(&token);
        if !svc
            .db
            .create_password_reset(&hash, user.id, to.as_ref(), expires)
            .await?
        {
            return Ok(());
        }
        let text = mail_text(&user.username, &reset.base_url, &token, &client);
        reset
            .mailer
            .send(to, "Goatgan Repo 비밀번호 재설정", text)
            .await?;
        tracing::info!(user = %user.username, client = %client, "password reset mail sent");
        Ok(())
    };
    if let Err(e) = sent.await {
        tracing::warn!(err = %format!("{e:#}"), "password reset mail was not sent");
    }
}

fn mail_text(username: &str, base_url: &str, token: &str, client: &str) -> String {
    let minutes = LINK_TTL.as_secs() / 60;
    let client = if client.is_empty() { "?" } else { client };
    format!(
        "{username} 계정의 비밀번호 재설정을 {client}에서 요청했어요.\n\
         \n\
         아래 주소에서 새 비밀번호를 정하세요. {minutes}분 동안 한 번만 쓸 수 있어요.\n\
         \n\
         {base_url}/password-reset#token={token}\n\
         \n\
         직접 요청하지 않았다면 이 메일은 지워도 돼요. 비밀번호는 그대로예요.\n"
    )
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct ResetCheck {
    token: String,
}

/// Whether a reset link still works.
#[utoipa::path(
    post, path = "/api/account/password-reset/check", tag = "account", security(()),
    request_body = ResetCheck,
    responses(
        (status = 204, description = "The link works"),
        (status = 403, description = "No `X-Requested-With: goatgan` header", body = crate::openapi::ApiError),
        (status = 404, description = "Unknown, used or expired link, or no reset mail here", body = crate::openapi::ApiError),
    ),
)]
async fn check(State(st): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let b: ResetCheck = match super::public_body(&parts.headers, body).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    if st.svc.accounts.reset_mail().is_none() {
        return unavailable();
    }
    match st
        .svc
        .db
        .password_reset_open(&auth::hash_token(&b.token))
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => bad_link(),
        Err(e) => http::internal(e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct ResetConfirm {
    token: String,
    password: String,
}

/// Sets a new password with a reset link. The link is used up, and all the
/// user's console sessions end. API tokens keep working.
#[utoipa::path(
    post, path = "/api/account/password-reset/confirm", tag = "account", security(()),
    request_body = ResetConfirm,
    responses(
        (status = 204, description = "Changed"),
        (status = 400, description = "The password breaks the rules; the link still works", body = crate::openapi::ApiError),
        (status = 403, description = "No `X-Requested-With: goatgan` header", body = crate::openapi::ApiError),
        (status = 404, description = "Unknown, used or expired link, or no reset mail here", body = crate::openapi::ApiError),
    ),
)]
async fn confirm(State(st): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let b: ResetConfirm = match super::public_body(&parts.headers, body).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    if st.svc.accounts.reset_mail().is_none() {
        return unavailable();
    }
    match ops::account::reset_password(&st.svc, &auth::hash_token(&b.token), b.password).await {
        Ok(Some(username)) => {
            // Whoever mistyped the old password a few times may sign in now.
            st.svc
                .logins
                .success(&crate::client_addr::current(), &username);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(None) => bad_link(),
        Err(e) => OpError::into_response(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_is_limited_across_addresses() {
        let l = RequestLimiter::default();
        let t = Instant::now();
        for i in 0..PER_CLIENT {
            assert_eq!(
                l.admit_at(t, "c", &format!("u{i}@example.com")),
                Admission::Send
            );
        }
        assert_eq!(
            l.admit_at(t, "c", "fresh@example.com"),
            Admission::Wait(WINDOW)
        );
        assert_eq!(l.admit_at(t, "other", "fresh@example.com"), Admission::Send);
        assert_eq!(
            l.admit_at(t + WINDOW, "c", "fresh@example.com"),
            Admission::Send
        );
    }

    #[test]
    fn an_address_is_limited_across_clients_and_case() {
        let l = RequestLimiter::default();
        let t = Instant::now();
        for i in 0..PER_ADDRESS {
            assert_eq!(
                l.admit_at(t, &format!("c{i}"), "a@example.com"),
                Admission::Send
            );
        }
        assert_eq!(l.admit_at(t, "c9", "A@Example.com"), Admission::Skip);
        assert_eq!(l.admit_at(t, "c9", "b@example.com"), Admission::Send);
        assert_eq!(
            l.admit_at(t + WINDOW, "c9", "a@example.com"),
            Admission::Send
        );
    }

    #[test]
    fn an_ipv6_network_is_one_client() {
        let l = RequestLimiter::default();
        let t = Instant::now();
        for i in 0..PER_CLIENT {
            let client = format!("2001:db8:1:2::{i:x}");
            assert_eq!(
                l.admit_at(t, &client, &format!("u{i}@example.com")),
                Admission::Send
            );
        }
        assert_eq!(
            l.admit_at(t, "2001:db8:1:2:ffff::1", "x@example.com"),
            Admission::Wait(WINDOW)
        );
        assert_eq!(
            l.admit_at(t, "2001:db8:1:3::1", "x@example.com"),
            Admission::Send
        );
        assert_eq!(network("192.0.2.7"), "192.0.2.7");
    }

    #[test]
    fn the_link_comes_from_the_base_url() {
        let m = mail_text(
            "dev",
            "https://repo.example.com/goatgan",
            "tok-_1",
            "10.0.0.1",
        );
        assert!(m.contains("\nhttps://repo.example.com/goatgan/password-reset#token=tok-_1\n"));
        assert!(m.contains("30분"), "{m}");
    }
}
