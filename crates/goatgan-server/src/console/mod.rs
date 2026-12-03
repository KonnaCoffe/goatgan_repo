//! The admin console's live channel: `GET /api/console/ws` (protocol `goatgan.console.v1`).
//!
//! A connection subscribes to topics, gets one snapshot per topic and then the
//! events published on [`crate::events::Events`]. Commands are answered with a
//! `reply`; the state they change reaches every connection as ordinary events.
//! See docs/control-ui.md, chapter 4.

pub(crate) mod assets;
mod commands;
mod conn;
pub(crate) mod login;
pub(crate) mod views;

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::auth::{self, Principal};
use crate::client_addr::ClientAddr;
use crate::config::ServerConfig;
use crate::db::now_unix;
use crate::events::Topic;
use crate::http::AppState;
use crate::service::Service;

pub const PROTOCOL: &str = "goatgan.console.v1";
const TICKET_PREFIX: &str = "ticket.";
const TICKET_TTL: Duration = Duration::from_secs(30);
const STATS_EVERY: Duration = Duration::from_secs(2);

pub struct Console {
    svc: Arc<Service>,
    /// `scheme://host[:port]` of `server.baseUrl`; browsers must come from here.
    origin: String,
    /// `server.baseUrl` is HTTPS: session cookies get `Secure`.
    https: bool,
    /// Finds the client behind trusted reverse proxies.
    pub client_addr: ClientAddr,
    tickets: Mutex<HashMap<String, (Principal, Instant)>>,
    /// Requests being handled, WebSocket connections excluded.
    pub inflight: AtomicU64,
    started_at: i64,
    draining: Mutex<bool>,
    close: CancellationToken,
    conns: TaskTracker,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatus {
    pub state: &'static str,
    pub started_at: i64,
    pub inflight: u64,
}

impl Console {
    pub fn new(svc: Arc<Service>, server: &ServerConfig) -> Self {
        let base_url = &server.base_url;
        Self {
            svc,
            origin: origin_of(base_url),
            https: base_url.to_ascii_lowercase().starts_with("https://"),
            client_addr: ClientAddr::new(server),
            tickets: Mutex::default(),
            inflight: AtomicU64::new(0),
            started_at: now_unix(),
            draining: Mutex::new(false),
            close: CancellationToken::new(),
            conns: TaskTracker::new(),
        }
    }

    pub fn service_status(&self) -> ServiceStatus {
        ServiceStatus {
            state: if *self.draining.lock().unwrap() {
                "draining"
            } else {
                "running"
            },
            started_at: self.started_at,
            inflight: self.inflight.load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// Tells connected consoles that the server is stopping (and how many
    /// requests are still running). Call again while draining to update the count.
    pub fn draining(&self) {
        *self.draining.lock().unwrap() = true;
        self.svc
            .events
            .publish(Topic::Service, self.service_status());
    }

    /// Closes every console connection with 1001 and waits briefly for the close frames.
    pub async fn close_all(&self) {
        // Imports and invalidations stop between files; what is stored stays.
        self.svc.jobs.cancel_all();
        self.close.cancel();
        self.conns.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.conns.wait()).await;
    }

    /// Publishes per-repository request counts and storage figures every two
    /// seconds while anyone listens, skipping unchanged rounds.
    pub async fn run_stats(self: Arc<Self>, stop: CancellationToken) {
        let mut tick = tokio::time::interval(STATS_EVERY);
        let mut last = serde_json::Value::Null;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = stop.cancelled() => return,
            }
            if !self.svc.events.has_listeners() {
                continue;
            }
            match views::repo_stats(&self.svc).await {
                Ok(items) => {
                    let update = serde_json::json!({
                        "op": "stats",
                        "items": items,
                        "total": self.svc.events.total_stats(),
                    });
                    if update != last {
                        self.svc.events.publish(Topic::Repos, update.clone());
                        last = update;
                    }
                }
                Err(e) => tracing::warn!(err = %e, "console repository stats"),
            }
        }
    }

    fn issue_ticket(&self, p: Principal) -> String {
        let mut t = self.tickets.lock().unwrap();
        t.retain(|_, (_, at)| at.elapsed() < TICKET_TTL);
        let ticket = auth::new_password();
        t.insert(ticket.clone(), (p, Instant::now()));
        ticket
    }

    /// A ticket works once and only within its lifetime.
    fn take_ticket(&self, ticket: &str) -> Option<Principal> {
        let (p, at) = self.tickets.lock().unwrap().remove(ticket)?;
        (at.elapsed() < TICKET_TTL).then_some(p)
    }
}

/// `https://Repo.Example.com:8443/path` → `https://repo.example.com:8443`.
fn origin_of(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => u.origin().ascii_serialization(),
        Err(_) => url.trim_end_matches('/').to_ascii_lowercase(),
    }
}

pub fn ticket_routes() -> Router<AppState> {
    Router::new().route("/api/console/ticket", post(ticket))
}

pub fn ws_routes() -> Router<AppState> {
    Router::new().route("/api/console/ws", get(upgrade))
}

fn plain(status: StatusCode, msg: &str) -> Response {
    (status, format!("{msg}\n")).into_response()
}

async fn admin_from_header(svc: &Service, headers: &HeaderMap) -> Result<Principal, Response> {
    let Some(h) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return Err(plain(StatusCode::UNAUTHORIZED, "authentication required"));
    };
    let client = crate::client_addr::current();
    match auth::authenticate(&svc.db, &svc.logins, &client, h).await {
        Ok(Ok(p)) if p.is_admin() => Ok(p),
        Ok(Ok(_)) => Err(plain(StatusCode::FORBIDDEN, "admin only")),
        Ok(Err(auth::Denied::Invalid)) => {
            Err(plain(StatusCode::UNAUTHORIZED, "authentication required"))
        }
        Ok(Err(auth::Denied::Throttled(wait))) => Err(crate::http::throttled(wait)),
        Err(e) => {
            tracing::error!(err = %e, "console authentication");
            Err(plain(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
        }
    }
}

/// `POST /api/console/ticket`: trades admin credentials for a 30-second,
/// single-use ticket, so the credentials never travel in a URL.
#[utoipa::path(
    post, path = "/api/console/ticket", tag = "console",
    security(("basic" = []), ("bearer" = [])),
    responses((status = 200, body = crate::openapi::Ticket)),
)]
async fn ticket(State(st): State<AppState>, headers: HeaderMap) -> Response {
    match admin_from_header(&st.svc, &headers).await {
        Ok(p) => Json(serde_json::json!({
            "ticket": st.console.issue_ticket(p),
            "expiresIn": TICKET_TTL.as_secs(),
        }))
        .into_response(),
        Err(r) => r,
    }
}

async fn upgrade(
    State(st): State<AppState>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // A browser always sends Origin; a page on another site must not ride the
    // admin's credentials into this socket.
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if let Some(origin) = origin {
        if origin_of(origin) != st.console.origin {
            return plain(StatusCode::FORBIDDEN, "origin not allowed");
        }
    }
    let offered: Vec<&str> = headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .collect();
    if !offered.contains(&PROTOCOL) {
        return plain(
            StatusCode::BAD_REQUEST,
            "the goatgan.console.v1 subprotocol is required",
        );
    }
    let ticket = offered.iter().find_map(|p| p.strip_prefix(TICKET_PREFIX));
    let session = login::session_cookie(&headers);
    let principal = if let Some(t) = ticket {
        match st.console.take_ticket(t) {
            Some(p) => p,
            None => return plain(StatusCode::UNAUTHORIZED, "ticket expired or already used"),
        }
    } else if headers.contains_key(header::AUTHORIZATION) || session.is_none() {
        match admin_from_header(&st.svc, &headers).await {
            Ok(p) => p,
            Err(r) => return r,
        }
    } else {
        // Cookies are sent by browsers only, and a browser always says where
        // the page came from: without an Origin, the cookie is not used.
        if origin.is_none() {
            return plain(StatusCode::FORBIDDEN, "origin required");
        }
        match session_admin(&st.svc, session.unwrap_or_default()).await {
            Ok(p) => p,
            Err(r) => return r,
        }
    };
    let console = st.console.clone();
    let from = console.client_addr.of(&ext, &headers);
    ws.protocols([PROTOCOL]).on_upgrade(move |socket| {
        let tracker = console.conns.clone();
        tracker.track_future(conn::run(console, principal, from, socket))
    })
}

async fn session_admin(svc: &Service, session: &str) -> Result<Principal, Response> {
    match auth::session_principal(&svc.db, session).await {
        Ok(Some(p)) if p.is_admin() => Ok(p),
        Ok(Some(_)) => Err(plain(StatusCode::FORBIDDEN, "admin only")),
        Ok(None) => Err(plain(StatusCode::UNAUTHORIZED, "session expired")),
        Err(e) => {
            tracing::error!(err = %e, "console session");
            Err(plain(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        assert_eq!(origin_of("http://localhost:8081"), "http://localhost:8081");
        assert_eq!(
            origin_of("https://Repo.Example.com:443/goatgan/"),
            "https://repo.example.com"
        );
        assert_ne!(
            origin_of("http://evil.example"),
            origin_of("http://localhost:8081")
        );
    }
}
