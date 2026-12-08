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
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::auth::{self, Principal};
use crate::client_addr::ClientAddr;
use crate::config::ServerConfig;
use crate::db::now_unix;
use crate::events::{Revoked, Topic};
use crate::http::AppState;
use crate::service::Service;

pub const PROTOCOL: &str = "goatgan.console.v1";
const TICKET_PREFIX: &str = "ticket.";
const TICKET_TTL: Duration = Duration::from_secs(30);
const STATS_EVERY: Duration = Duration::from_secs(2);

pub struct Console {
    svc: Arc<Service>,
    /// Finds the client behind trusted reverse proxies.
    pub client_addr: ClientAddr,
    tickets: Mutex<HashMap<String, Ticket>>,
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
    /// `server.listen` and `server.baseUrl` in effect, and where they come from.
    pub endpoint: Arc<crate::endpoint::Current>,
}

impl Console {
    pub fn new(svc: Arc<Service>, server: &ServerConfig) -> Self {
        Self {
            svc,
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
            endpoint: self.svc.endpoint.get(),
        }
    }

    /// `scheme://host[:port]` of `server.baseUrl`; browsers must come from here.
    fn origin(&self) -> String {
        origin_of(&self.svc.endpoint.base_url())
    }

    /// Whether a browser says the request comes from another site's page.
    /// Clients that are not browsers send neither header.
    pub(crate) fn cross_origin(&self, headers: &HeaderMap) -> bool {
        let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        // Sent by browsers to HTTPS and localhost only.
        if let Some(site) = get("sec-fetch-site") {
            return !matches!(site, "same-origin" | "none");
        }
        get("origin")
            .is_some_and(|o| origin_of(o) != self.origin() && !same_host(o, headers, self.https()))
    }

    /// `server.baseUrl` is HTTPS: session cookies get `Secure`.
    pub(crate) fn https(&self) -> bool {
        self.svc
            .endpoint
            .base_url()
            .to_ascii_lowercase()
            .starts_with("https://")
    }

    /// Tells connected consoles that the server is stopping (and how many
    /// requests are still running). Call again while draining to update the count.
    pub fn draining(&self) {
        *self.draining.lock().unwrap() = true;
        self.svc
            .events
            .publish(Topic::Service, self.service_status());
    }

    /// Sends the current [`ServiceStatus`] (with the endpoint) to every console.
    pub fn publish_status(&self) {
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

    fn issue_ticket(&self, who: Principal, revoked: broadcast::Receiver<Revoked>) -> String {
        let mut t = self.tickets.lock().unwrap();
        t.retain(|_, t| t.at.elapsed() < TICKET_TTL);
        let ticket = auth::new_password();
        t.insert(
            ticket.clone(),
            Ticket {
                who,
                at: Instant::now(),
                revoked,
            },
        );
        ticket
    }

    /// A ticket works once and only within its lifetime.
    fn take_ticket(&self, ticket: &str) -> Option<Ticket> {
        self.tickets
            .lock()
            .unwrap()
            .remove(ticket)
            .filter(|t| t.at.elapsed() < TICKET_TTL)
    }
}

/// Credentials checked for a connection that comes later.
struct Ticket {
    who: Principal,
    at: Instant,
    /// Subscribed before the check, so the connection sees what was revoked since.
    revoked: broadcast::Receiver<Revoked>,
}

/// `https://Repo.Example.com:8443/path` → `https://repo.example.com:8443`.
pub(crate) fn origin_of(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => u.origin().ascii_serialization(),
        Err(_) => url.trim_end_matches('/').to_ascii_lowercase(),
    }
}

/// The page's origin names the host this request was sent to. A page on a
/// name rebound to this address passes too, but it has no session cookie for
/// it and no ticket, so it cannot get past the checks that follow. With
/// `https` (`server.baseUrl` is HTTPS) the page must be HTTPS too: a plain
/// page on the same name is whatever the network put there.
fn same_host(origin: &str, headers: &HeaderMap, https: bool) -> bool {
    let Ok(o) = reqwest::Url::parse(origin) else {
        return false;
    };
    if https && o.scheme() != "https" {
        return false;
    }
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let authority = match (o.host_str(), o.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        (None, _) => return false,
    };
    matches!(o.scheme(), "http" | "https") && authority.eq_ignore_ascii_case(host.trim())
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
    let revoked = st.svc.events.revocations();
    match admin_from_header(&st.svc, &headers).await {
        Ok(p) => Json(serde_json::json!({
            "ticket": st.console.issue_ticket(p, revoked),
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
    // admin's credentials into this socket. The page is either at
    // `server.baseUrl` or at the very address this request went to (the
    // console opened by IP or another name, or `baseUrl` just changed).
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if let Some(origin) = origin {
        if origin_of(origin) != st.console.origin()
            && !same_host(origin, &headers, st.console.https())
        {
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
    let (principal, revoked) = if let Some(t) = ticket {
        match st.console.take_ticket(t) {
            Some(t) => (t.who, t.revoked),
            None => return plain(StatusCode::UNAUTHORIZED, "ticket expired or already used"),
        }
    } else {
        let revoked = st.svc.events.revocations();
        let who = if headers.contains_key(header::AUTHORIZATION) || session.is_none() {
            admin_from_header(&st.svc, &headers).await
        } else if origin.is_none() {
            // Cookies are sent by browsers only, and a browser always says where
            // the page came from: without an Origin, the cookie is not used.
            return plain(StatusCode::FORBIDDEN, "origin required");
        } else {
            session_admin(&st.svc, session.unwrap_or_default()).await
        };
        match who {
            Ok(p) => (p, revoked),
            Err(r) => return r,
        }
    };
    let console = st.console.clone();
    let from = console.client_addr.of(&ext, &headers);
    ws.protocols([PROTOCOL]).on_upgrade(move |socket| {
        let tracker = console.conns.clone();
        tracker.track_future(conn::run(console, principal, revoked, from, socket))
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

    #[test]
    fn same_host_origins() {
        let host = |h: &str| {
            let mut m = HeaderMap::new();
            m.insert(header::HOST, h.parse().unwrap());
            m
        };
        assert!(same_host(
            "http://192.0.2.7:18082",
            &host("192.0.2.7:18082"),
            false
        ));
        assert!(same_host(
            "http://Repo.Example.com",
            &host("repo.example.com"),
            false
        ));
        assert!(!same_host(
            "http://evil.example",
            &host("localhost:8081"),
            false
        ));
        assert!(!same_host(
            "http://localhost:8082",
            &host("localhost:8081"),
            false
        ));
        assert!(!same_host("null", &host("localhost:8081"), false));
        assert!(!same_host(
            "http://localhost:8081",
            &HeaderMap::new(),
            false
        ));
    }

    #[test]
    fn an_https_console_takes_no_plain_page() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "repo.example.com".parse().unwrap());
        assert!(same_host("https://repo.example.com", &h, true));
        assert!(!same_host("http://repo.example.com", &h, true));
    }
}
