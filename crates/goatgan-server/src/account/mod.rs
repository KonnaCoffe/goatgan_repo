//! Accounts: password rules, self-service, password reset by mail and the first
//! administrator (docs/architecture.md chapter 4).
//!
//! Everyone with a user name can use these, unlike the admin-only console. The
//! pages (`/account`, `/password-reset`) are small stand-alone ones, like the
//! npm login page. The first administrator is made on the console's first
//! screen ([`setup`]). The operations behind them are in
//! [`crate::ops::account`].

pub mod mail;
pub mod me;
pub mod reset;
pub mod settings;
pub mod setup;

use std::sync::OnceLock;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use crate::config::Config;
use crate::http::AppState;
use crate::ops::{self, OpError};

pub use settings::PasswordRules;

/// Request bodies here are a few short strings.
const MAX_BODY: usize = 64 * 1024;

/// What the configuration says about accounts.
#[derive(Default)]
pub struct Settings {
    rules: PasswordRules,
    /// While set and no user exists, `POST /api/setup` takes this code.
    setup: Option<setup::SetupCode>,
    reset: Option<reset::ResetMail>,
}

impl Settings {
    pub fn from_config(cfg: &Config) -> anyhow::Result<Self> {
        let rules = cfg.security.password_rules.clone();
        anyhow::ensure!(
            rules.min_length >= 1,
            "security.passwordRules.minLength must be at least 1"
        );
        let reset = match &cfg.email {
            None => None,
            Some(email) => {
                let mailer = mail::Mailer::new(email)?;
                Some(reset::ResetMail::new(mailer))
            }
        };
        Ok(Self {
            rules,
            setup: None,
            reset,
        })
    }

    /// The one-time code [`setup::bootstrap`] made.
    pub fn with_setup_code(mut self, code: Option<setup::SetupCode>) -> Self {
        self.setup = code;
        self
    }
}

/// The mailer and the link base when password reset by mail works: `email`
/// is configured and `server.baseUrl` is set (in the file or the console).
/// A link must work from the reader's machine, and the request's own headers
/// are the sender's to choose, so the localhost guess does not count.
pub(crate) fn reset_mail(svc: &crate::service::Service) -> Option<(&reset::ResetMail, String)> {
    let mail = svc.accounts.reset_mail()?;
    Some((mail, svc.endpoint.configured_base_url()?))
}

/// Account state of a running server (on [`crate::service::Service`]).
#[derive(Default)]
pub struct Accounts {
    settings: OnceLock<Settings>,
    /// Reset mail requests, counted per client and per address.
    pub(crate) reset_requests: reset::RequestLimiter,
    /// A user exists: setup is over and the setup gate stops counting users.
    pub(crate) setup_done: std::sync::atomic::AtomicBool,
}

impl Accounts {
    /// Applies the configuration; once, before the server takes requests.
    pub fn configure(&self, settings: Settings) {
        if self.settings.set(settings).is_err() {
            tracing::warn!("account settings were already applied");
        }
    }

    fn settings(&self) -> &Settings {
        static UNCONFIGURED: OnceLock<Settings> = OnceLock::new();
        self.settings
            .get()
            .unwrap_or_else(|| UNCONFIGURED.get_or_init(Settings::default))
    }

    /// The rules every new password must satisfy.
    pub fn password_rules(&self) -> &PasswordRules {
        &self.settings().rules
    }

    pub(crate) fn setup_code(&self) -> Option<&setup::SetupCode> {
        self.settings().setup.as_ref()
    }

    /// `None`: no `email` in the configuration. See [`reset_mail`].
    pub(crate) fn reset_mail(&self) -> Option<&reset::ResetMail> {
        self.settings().reset.as_ref()
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/account/options", get(options))
        .merge(me::routes())
        .merge(reset::routes())
        .merge(setup::routes())
}

/// What the account pages need to know before anyone logs in.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Options {
    pub password_rules: PasswordRules,
    /// Whether this server sends password reset mail.
    pub password_reset: bool,
}

/// The password rules and whether reset mail is available.
#[utoipa::path(
    get, path = "/api/account/options", tag = "account", security(()),
    responses((status = 200, body = Options)),
)]
async fn options(State(st): State<AppState>) -> Json<Options> {
    Json(Options {
        password_rules: st.svc.accounts.password_rules().clone(),
        password_reset: reset_mail(&st.svc).is_some(),
    })
}

/// A JSON body of a request nobody has logged in for. It must carry
/// `X-Requested-With: goatgan`, which a page on another origin cannot add without
/// a CORS preflight (never granted): such a page could otherwise have a
/// visitor's browser create the first administrator or request reset mail.
async fn public_body<T: serde::de::DeserializeOwned>(
    headers: &HeaderMap,
    body: axum::body::Body,
) -> Result<T, Response> {
    let ours = headers
        .get(crate::console::login::CSRF_HEADER)
        .and_then(|v| v.to_str().ok())
        == Some("goatgan");
    if !ours {
        return Err(ops::forbidden("missing X-Requested-With: goatgan header").into_response());
    }
    let bytes = axum::body::to_bytes(body, MAX_BODY)
        .await
        .map_err(|_| ops::bad("request body too large").into_response())?;
    crate::admin_api::body(&bytes).map_err(OpError::into_response)
}

/// `429` with `Retry-After`, in the API's error shape.
fn too_many(wait: std::time::Duration, message: &str) -> Response {
    let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(axum::http::header::RETRY_AFTER, secs.to_string())],
        Json(serde_json::json!({ "error": message, "code": "throttled", "retryAfter": secs })),
    )
        .into_response()
}

/// The router's fallback. Browsers get a page that leads back to the browse
/// page; package clients keep the bare 404 they always had.
pub(crate) async fn not_found(headers: HeaderMap) -> Response {
    let html = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/html"));
    if !html {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut res = page(include_str!("pages/not_found.html"));
    *res.status_mut() = StatusCode::NOT_FOUND;
    res
}

/// A stand-alone page with the shared style, script and translation runtime
/// built in: the page policy allows only inline script and style.
fn page(html: &str) -> Response {
    let body = html
        .replace("/*{{style}}*/", include_str!("pages/style.css"))
        .replace("/*{{common}}*/", include_str!("pages/common.js"))
        .replace("/*{{i18n}}*/", crate::i18n::RUNTIME);
    (crate::npm_api::page_headers(), body).into_response()
}
