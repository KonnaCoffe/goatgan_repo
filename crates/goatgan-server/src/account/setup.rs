//! The first administrator. By default (`security.firstAdmin: setup`) the
//! first start makes a one-time setup code, writes it to `<data>/setup.code`
//! and the log, and the console's first screen creates the administrator with
//! it. `generate` creates `admin` with a password in `<data>/admin.password`.
//! A password in `GOATGAN_ADMIN_PASSWORD` creates `admin` either way.

use std::path::PathBuf;

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::account::settings::FirstAdminMode;
use crate::config::Config;
use crate::db::Db;
use crate::http::{self, AppState};
use crate::ops::{self, account::FirstAdmin};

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
    fn matches(&self, code: &str) -> bool {
        crate::auth::hash_token(code.trim()) == self.hash
    }

    /// Deletes the file once the code has made the administrator.
    fn spent(&self) {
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
        crate::auth::bootstrap_admin(db, &cfg.data.dir).await?;
        return Ok(None);
    }
    if cfg.security.first_admin == FirstAdminMode::Generate {
        crate::auth::bootstrap_admin(db, &cfg.data.dir).await?;
        return Ok(None);
    }
    // A restart before anyone used it keeps the code the operator already has.
    let code = match std::fs::read_to_string(&file) {
        Ok(c) if !c.trim().is_empty() => c.trim().to_string(),
        _ => {
            let c = crate::auth::new_password();
            std::fs::write(&file, format!("{c}\n"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
            }
            c
        }
    };
    tracing::warn!(
        url = %format!("{}/console/", cfg.server.base_url),
        file = %file.display(),
        "no users yet: create the administrator in the console with the setup code {code}"
    );
    Ok(Some(SetupCode {
        hash: crate::auth::hash_token(&code),
        file,
    }))
}

/// What `service install` tells the operator about the first administrator.
pub fn first_admin_hint(cfg: &Config) -> String {
    match cfg.security.first_admin {
        FirstAdminMode::Setup => format!(
            "after the first start, open {}/console/ and create the administrator with the code in {}",
            cfg.server.base_url,
            cfg.data.dir.join(SETUP_FILE).display()
        ),
        FirstAdminMode::Generate => format!(
            "the admin password is written to {} on first start",
            cfg.data.dir.join("admin.password").display()
        ),
    }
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
    Ok(st.svc.accounts.setup_code().is_some() && st.svc.db.count_users().await? == 0)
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
}

/// Whether the first administrator still has to be created.
#[utoipa::path(
    get, path = "/api/setup", tag = "account", security(()),
    responses((status = 200, body = SetupStatus)),
)]
async fn status(State(st): State<AppState>) -> Response {
    match open(&st).await {
        Ok(open) => Json(SetupStatus { open }).into_response(),
        Err(e) => http::internal(e),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetupRequest {
    /// The code in `<data>/setup.code` and the start log.
    setup_code: String,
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
        (status = 403, description = "Wrong setup code, no `X-Requested-With: goatgan` header, or a browser `Origin` that is not `server.baseUrl`, `localhost` or an IP address", body = crate::openapi::ApiError),
        (status = 404, description = "A user exists, or startup created `admin` itself", body = crate::openapi::ApiError),
        (status = 429, description = "Too many wrong codes", body = crate::openapi::ApiError),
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
    // Wrong codes count like wrong passwords, against the client address.
    let who = crate::client_addr::current();
    if let Some(wait) = st.svc.logins.check(&who, "setup") {
        return super::too_many(wait, "too many wrong setup codes");
    }
    if !code.matches(&b.setup_code) {
        st.svc.logins.failure(&who, "setup");
        return ops::forbidden("the setup code is not right").into_response();
    }
    let admin = FirstAdmin {
        username: b.username,
        password: b.password,
        display_name: b.display_name,
        email: b.email,
    };
    match ops::account::create_first_admin(&st.svc, admin).await {
        Ok(true) => {
            code.spent();
            StatusCode::CREATED.into_response()
        }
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
