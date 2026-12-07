//! The first administrator. While no user exists, the console's first screen
//! creates the administrator, and can set the listen address and base URL with it. A browser on the machine the server runs on
//! needs nothing more; one on another machine needs the one-time setup code
//! the first start writes to `<data>/setup.code` and the log. `goatgan setup`
//! does the same from a terminal. Until the administrator exists, the server
//! answers only what the setup screen needs ([`gate`]).
//!
//! A password in `GOATGAN_ADMIN_PASSWORD` creates `admin` at startup instead
//! (unattended installs). Passwords live in the database only; a lost one is
//! reset with `goatgan reset-password`.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::db::Db;
use crate::http::{self, AppState};
use crate::ops::{self, account::FirstAdmin};
use crate::service::Service;

const ADMIN_PASSWORD_ENV: &str = "GOATGAN_ADMIN_PASSWORD";
const SETUP_FILE: &str = "setup.code";

fn env_password() -> Option<String> {
    std::env::var(ADMIN_PASSWORD_ENV)
        .ok()
        .filter(|p| !p.is_empty())
}

/// The code that lets a browser create the first administrator, and the file
/// that shows it to the operator.
pub struct SetupCode {
    hash: String,
    file: PathBuf,
}

impl SetupCode {
    /// Compares digests, so the time taken says nothing about the code.
    pub(crate) fn matches(&self, code: &str) -> bool {
        crate::auth::hash_token(code.trim()) == self.hash
    }

    /// Deletes the file once the administrator exists.
    pub(crate) fn spent(&self) {
        if let Err(e) = std::fs::remove_file(&self.file) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(file = %self.file.display(), error = %e, "could not remove the setup code");
            }
        }
    }
}

/// Startup's part. `Some`: there is no user yet, and the console asks for the
/// returned code.
pub(crate) async fn bootstrap(db: &Db, cfg: &Config) -> anyhow::Result<Option<SetupCode>> {
    let file = cfg.data.dir.join(SETUP_FILE);
    if db.count_users().await? > 0 {
        let _ = std::fs::remove_file(&file);
        return Ok(None);
    }
    if let Some(p) = env_password() {
        // The first administrator's password follows the same rules as any other.
        if let Err(why) = cfg.security.password_rules.check(&p) {
            anyhow::bail!("{ADMIN_PASSWORD_ENV} does not satisfy security.passwordRules: {why}");
        }
        crate::auth::bootstrap_admin(db, &p).await?;
        let _ = std::fs::remove_file(&file);
        return Ok(None);
    }
    // A restart before anyone used it keeps the code the operator already has.
    let code = match std::fs::read_to_string(&file) {
        Ok(c) if !c.trim().is_empty() => c.trim().to_string(),
        _ => {
            let c = crate::auth::new_password();
            crate::host::write_private(&file, &format!("{c}\n"))?;
            c
        }
    };
    tracing::warn!(
        url = %format!("{}/console/", cfg.server.base_url),
        file = %file.display(),
        "no users yet: run `goatgan setup`, or open the console on this machine; \
         from another machine the console asks for the setup code {code}"
    );
    Ok(Some(SetupCode {
        hash: crate::auth::hash_token(&code),
        file,
    }))
}

/// What `service install` tells the operator about the first administrator.
pub fn first_admin_hint(cfg: &Config) -> String {
    let setup = if cfg!(windows) {
        "goatgan setup` (as administrator)"
    } else {
        "sudo goatgan setup`"
    };
    format!(
        "create the administrator with `{setup}, or after the first start open {}/console/ \
         on this machine (another machine needs the code in {})",
        cfg.server.base_url,
        cfg.data.dir.join(SETUP_FILE).display()
    )
}

/// Creates the first administrator outside the console (`goatgan setup`).
/// Fails if a user exists.
pub async fn create_admin(svc: &Service, username: &str, password: &str) -> anyhow::Result<()> {
    let admin = FirstAdmin {
        username: username.to_string(),
        password: password.to_string(),
        display_name: String::new(),
        email: String::new(),
    };
    let made = ops::account::create_first_admin(svc, admin)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    anyhow::ensure!(
        made,
        "a user already exists; use goatgan reset-password to recover one"
    );
    if let Some(code) = svc.accounts.setup_code() {
        code.spent();
    }
    svc.accounts.setup_done.store(true, Ordering::Relaxed);
    Ok(())
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/setup", get(|| async { Redirect::to("/console/") }))
        .route("/api/setup", get(status).post(create))
}

/// Whether the console's setup screen is up; `false` when the database does not answer.
pub(crate) async fn is_open(st: &AppState) -> bool {
    open(st).await.unwrap_or(false)
}

/// Whether setup is open: startup made a code, and no user exists.
async fn open(st: &AppState) -> anyhow::Result<bool> {
    if st.svc.accounts.setup_code().is_none() || st.svc.accounts.setup_done.load(Ordering::Relaxed)
    {
        return Ok(false);
    }
    let none = st.svc.db.count_users().await? == 0;
    if !none {
        st.svc.accounts.setup_done.store(true, Ordering::Relaxed);
    }
    Ok(none)
}

/// What the setup screen needs while there is no administrator.
fn setup_path(path: &str) -> bool {
    matches!(
        path,
        "/" | "/setup"
            | "/health"
            | "/console"
            | "/api/setup"
            | "/api/admin/me"
            | "/api/admin/login"
            | "/api/account/options"
    ) || path.starts_with("/console/")
        || path.starts_with("/i18n/")
}

/// Until the first administrator exists, everything but the setup screen
/// answers 503: no repository, browse page or API is open with nobody to
/// manage it.
pub async fn gate(State(st): State<AppState>, req: Request, next: Next) -> Response {
    if !setup_path(req.uri().path()) && open(&st).await.unwrap_or(false) {
        return ops::OpError {
            code: ops::Code::Unavailable,
            message:
                "not set up yet: create the administrator in the console or with goatgan setup"
                    .into(),
        }
        .into_response();
    }
    next.run(req).await
}

/// The connection's address, unless it is a proxy in `server.trustedProxies`:
/// a proxy on the same machine need not add any header that gives it away.
fn direct_peer(st: &AppState, ext: &axum::http::Extensions) -> Option<IpAddr> {
    ext.get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
        .filter(|&p| !st.console.client_addr.is_proxy(p))
}

/// Whether the request comes from the machine the server runs on, straight
/// to a loopback name: no proxy in between (it would make every client look
/// local) and no other host name (a page on a name rebound to 127.0.0.1).
fn is_local(peer: Option<IpAddr>, headers: &HeaderMap) -> bool {
    let forwarded = [
        "forwarded",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-real-ip",
    ]
    .iter()
    .any(|h| headers.contains_key(*h));
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.parse::<Uri>().ok())
        .and_then(|u| {
            u.host()
                .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
        });
    let loopback_name = host
        .is_some_and(|h| h == "localhost" || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()));
    peer.is_some_and(|p| p.to_canonical().is_loopback()) && !forwarded && loopback_name
}

/// Whether a browser got to this server by a name nobody else can point here.
/// A page on a DNS name rebound to this address is same-origin to the browser,
/// so it could send any header; it cannot be at `server.baseUrl`, `localhost`
/// or a bare IP address.
fn trusted_origin(origin: &str, base_url: &str) -> bool {
    let Ok(origin) = reqwest::Url::parse(origin) else {
        return false;
    };
    if reqwest::Url::parse(base_url).is_ok_and(|b| b.origin() == origin.origin()) {
        return true;
    }
    origin.host_str().is_some_and(|h| {
        h == "localhost"
            || h.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok()
    })
}

fn closed() -> Response {
    ops::not_found("setup is not available").into_response()
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetupStatus {
    /// `true`: there is no user yet and the console shows the setup screen.
    pub open: bool,
    /// `false` for a browser on the server's own machine: no setup code needed.
    pub code_required: bool,
    /// The listen address and base URL the setup screen starts from.
    pub endpoint: crate::endpoint::Current,
}

/// Whether the first administrator still has to be created.
#[utoipa::path(
    get, path = "/api/setup", tag = "account", security(()),
    responses((status = 200, body = SetupStatus)),
)]
async fn status(State(st): State<AppState>, req: Request) -> Response {
    let peer = direct_peer(&st, req.extensions());
    match open(&st).await {
        Ok(open) => Json(SetupStatus {
            open,
            code_required: !is_local(peer, req.headers()),
            endpoint: (*st.svc.endpoint.get()).clone(),
        })
        .into_response(),
        Err(e) => http::internal(e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetupRequest {
    /// The code in `<data>/setup.code` and the start log; not needed from
    /// the server's own machine.
    #[serde(default)]
    setup_code: String,
    username: String,
    password: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    email: String,
    /// `server.listen` to use from now on; empty keeps it.
    #[serde(default)]
    listen: String,
    /// `server.baseUrl` to use from now on; empty keeps it.
    #[serde(default)]
    base_url: String,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetupDone {
    /// The listen address and base URL in effect now.
    pub endpoint: crate::endpoint::Current,
    /// Set when the administrator was made but the new address could not be used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_error: Option<String>,
}

/// Creates the first administrator, once.
#[utoipa::path(
    post, path = "/api/setup", tag = "account", security(()),
    request_body = SetupRequest,
    responses(
        (status = 201, description = "Created", body = SetupDone),
        (status = 400, description = "Invalid name or address, or the password breaks the rules", body = crate::openapi::ApiError),
        (status = 403, description = "Wrong setup code, no `X-Requested-With: goatgan` header, or a browser `Origin` that is not `server.baseUrl`, `localhost` or an IP address", body = crate::openapi::ApiError),
        (status = 404, description = "A user exists, or startup created `admin` itself", body = crate::openapi::ApiError),
        (status = 429, description = "Too many wrong codes", body = crate::openapi::ApiError),
    ),
)]
async fn create(State(st): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let local = is_local(direct_peer(&st, &parts.extensions), &parts.headers);
    // Browsers name the page's origin; other clients send none.
    let foreign = parts.headers.get(header::ORIGIN).is_some_and(|o| {
        !o.to_str()
            .is_ok_and(|o| trusted_origin(o, &st.svc.endpoint.base_url()))
    });
    if foreign {
        return ops::forbidden(
            "open the console at server.baseUrl, an IP address or localhost, not another name",
        )
        .into_response();
    }
    let b: SetupRequest = match super::public_body(&parts.headers, body).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    match open(&st).await {
        Ok(true) => {}
        Ok(false) => return closed(),
        Err(e) => return http::internal(e),
    }
    let Some(code) = st.svc.accounts.setup_code() else {
        return closed();
    };
    if !local {
        // Wrong codes count like wrong passwords, against the client address.
        let who = crate::client_addr::current();
        let attempt = match st.svc.logins.begin(&who, "setup").await {
            Ok(a) => a,
            Err(wait) => return super::too_many(wait, "too many wrong setup codes"),
        };
        if !code.matches(&b.setup_code) {
            return ops::forbidden("the setup code is not right").into_response();
        }
        attempt.succeeded();
    }
    let (listen, base_url) = (b.listen.trim().to_string(), b.base_url.trim().to_string());
    if let Err(e) = st.svc.endpoint.check(Some(&listen), Some(&base_url)) {
        return ops::bad(e).into_response();
    }
    let admin = FirstAdmin {
        username: b.username,
        password: b.password,
        display_name: b.display_name,
        email: b.email,
    };
    let username = admin.username.clone();
    match ops::account::create_first_admin(&st.svc, admin).await {
        Ok(true) => {
            code.spent();
            st.svc.accounts.setup_done.store(true, Ordering::Relaxed);
            let endpoint_error = if listen.is_empty() && base_url.is_empty() {
                None
            } else {
                let set = ops::server::SetEndpoint {
                    listen: (!listen.is_empty()).then_some(listen),
                    base_url: (!base_url.is_empty()).then_some(base_url),
                };
                let username = crate::ops::users::username(&username).unwrap_or(username);
                ops::server::set_endpoint(&st.svc, &username, set)
                    .await
                    .err()
                    .map(|e| e.message)
            };
            st.console.publish_status();
            let done = SetupDone {
                endpoint: (*st.svc.endpoint.get()).clone(),
                endpoint_error,
            };
            (StatusCode::CREATED, Json(done)).into_response()
        }
        Ok(false) => closed(),
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_requests() {
        let headers = |pairs: &[(&str, &str)]| {
            let mut m = HeaderMap::new();
            for (k, v) in pairs {
                m.insert(
                    axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    v.parse().unwrap(),
                );
            }
            m
        };
        let lo: Option<IpAddr> = Some("127.0.0.1".parse().unwrap());
        let lo6: Option<IpAddr> = Some("::1".parse().unwrap());
        assert!(is_local(lo, &headers(&[("host", "localhost:8081")])));
        assert!(is_local(lo, &headers(&[("host", "127.0.0.1:8081")])));
        assert!(is_local(lo6, &headers(&[("host", "[::1]:8081")])));
        // Another machine, a proxy on this one, a rebound name, no peer.
        let lan: Option<IpAddr> = Some("192.0.2.7".parse().unwrap());
        assert!(!is_local(lan, &headers(&[("host", "localhost:8081")])));
        assert!(!is_local(
            lo,
            &headers(&[("host", "localhost:8081"), ("x-forwarded-for", "192.0.2.7")])
        ));
        assert!(!is_local(lo, &headers(&[("host", "evil.example:8081")])));
        assert!(!is_local(lo, &headers(&[("host", "192.0.2.7:8081")])));
        assert!(!is_local(None, &headers(&[("host", "localhost:8081")])));
    }

    #[test]
    fn setup_origins() {
        let base = "https://repo.example.com/goatgan";
        for ok in [
            "https://repo.example.com",
            "https://repo.example.com:443",
            "http://localhost:8081",
            "http://192.0.2.7:8081",
            "http://[::1]:8081",
        ] {
            assert!(trusted_origin(ok, base), "{ok}");
        }
        for bad in [
            "http://repo.example.com",
            "https://repo.example.com:8443",
            "https://evil.example",
            "http://127.0.0.1.evil.example",
            "http://localhost.evil.example",
            "null",
            "",
        ] {
            assert!(!trusted_origin(bad, base), "{bad}");
        }
    }
}
