//! The first administrator: created at startup (the default), or, with
//! `security.webSetup`, on the `/setup` page by whoever opens it first. The
//! web way works only while there is no user.

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::Deserialize;

use crate::config::Config;
use crate::db::Db;
use crate::http::{self, AppState};
use crate::ops::{self, account::FirstAdmin};

const ADMIN_PASSWORD_ENV: &str = "GOATGAN_ADMIN_PASSWORD";

fn env_password() -> Option<String> {
    std::env::var(ADMIN_PASSWORD_ENV)
        .ok()
        .filter(|p| !p.is_empty())
}

/// Startup's part. A password in `GOATGAN_ADMIN_PASSWORD` creates `admin` even
/// with `webSetup`: the operator chose one, so nothing is left open.
pub(crate) async fn bootstrap(db: &Db, cfg: &Config) -> anyhow::Result<()> {
    let empty = db.count_users().await? == 0;
    if empty && cfg.security.web_setup && env_password().is_none() {
        tracing::warn!(
            url = %format!("{}/setup", cfg.server.base_url),
            "no users yet: whoever opens this page first becomes the administrator"
        );
        return Ok(());
    }
    // The first administrator's password follows the same rules as any other.
    if let Some(Err(why)) = env_password()
        .filter(|_| empty)
        .map(|p| cfg.security.password_rules.check(&p))
    {
        anyhow::bail!("{ADMIN_PASSWORD_ENV} does not satisfy security.passwordRules: {why}");
    }
    crate::auth::bootstrap_admin(db, &cfg.data.dir).await
}

/// What `service install` tells the operator about the first administrator.
pub fn first_admin_hint(cfg: &Config) -> String {
    if cfg.security.web_setup {
        format!(
            "create the first administrator at {}/setup after the first start",
            cfg.server.base_url
        )
    } else {
        format!(
            "the admin password is written to {} on first start",
            cfg.data.dir.join("admin.password").display()
        )
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/setup", get(page))
        .route("/api/setup", post(create))
}

/// Whether `/setup` is open: turned on, and no user exists.
async fn open(st: &AppState) -> anyhow::Result<bool> {
    Ok(st.svc.accounts.web_setup() && st.svc.db.count_users().await? == 0)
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

async fn page(State(st): State<AppState>) -> Response {
    match open(&st).await {
        Ok(true) => super::page(include_str!("pages/setup.html")),
        Ok(false) => closed(),
        Err(e) => http::internal(e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetupRequest {
    username: String,
    password: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    email: String,
}

/// Creates the first administrator, once.
#[utoipa::path(
    post, path = "/api/setup", tag = "account", security(()),
    request_body = SetupRequest,
    responses(
        (status = 201, description = "Created"),
        (status = 400, description = "Invalid name or address, or the password breaks the rules", body = crate::openapi::ApiError),
        (status = 403, description = "No `X-Requested-With: goatgan` header, or a browser `Origin` that is not `server.baseUrl`, `localhost` or an IP address", body = crate::openapi::ApiError),
        (status = 404, description = "`security.webSetup` is off, or a user exists", body = crate::openapi::ApiError),
    ),
)]
async fn create(State(st): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    // Browsers name the page's origin; other clients send none.
    let foreign = parts.headers.get(header::ORIGIN).is_some_and(|o| {
        !o.to_str()
            .is_ok_and(|o| trusted_origin(o, st.svc.accounts.base_url()))
    });
    if foreign {
        return ops::forbidden(
            "open /setup at server.baseUrl, an IP address or localhost, not another name",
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
    let admin = FirstAdmin {
        username: b.username,
        password: b.password,
        display_name: b.display_name,
        email: b.email,
    };
    match ops::account::create_first_admin(&st.svc, admin).await {
        Ok(true) => StatusCode::CREATED.into_response(),
        Ok(false) => closed(),
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
