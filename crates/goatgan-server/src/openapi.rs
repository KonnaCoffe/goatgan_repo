//! The management REST API as an OpenAPI document: `GET /api/openapi.json`.
//!
//! To document a route: put `#[utoipa::path(...)]` on its handler and add the
//! handler to [`ApiDoc`]'s `paths(...)` below. `tests/openapi.rs` compares the
//! `/api/` routes registered in `src/` with this document, both ways.
//!
//! Handlers that answer with `json!` values describe them with the response
//! shapes in this file; request types carry `ToSchema` where they are defined.
//! Error answers and the 401/403 that every authenticated route can give are
//! added by [`Common`], so the per-handler attributes list only their own cases.

#![allow(dead_code)] // response shapes exist for the document only

use std::collections::HashMap;
use std::sync::OnceLock;

use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use serde::Serialize;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::openapi::{Ref, RefOr};
use utoipa::{Modify, OpenApi, ToResponse, ToSchema};

use crate::config::{GroupSettings, RepoKind};
use crate::http::AppState;
use crate::visibility::Visibility;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Goatgan Repo management API",
        description = "Repositories, users, tokens, jobs, bundles and rule sets. \
            The same operations as the console's WebSocket commands (docs/control-ui.md 4.4): \
            audit records and console events are the same whichever way a change comes in. \
            Repository content itself is served under `/repository/{repo}/{path}` in each \
            format's own protocol and is not described here.",
        license(name = "Apache-2.0 OR MIT"),
    ),
    paths(
        crate::http::list_repos,
        crate::admin_api::create_repo,
        crate::admin_api::get_repo,
        crate::admin_api::update_repo,
        crate::admin_api::delete_repo,
        crate::admin_api::delete_assets,
        crate::repo_active_api::set_active,
        crate::admin_api::invalidate,
        crate::admin_api::import,
        crate::admin_api::upload_maven,
        crate::admin_api::upload,
        crate::admin_api::register_upload,
        crate::admin_api::discard_upload,
        crate::admin_api::list_jobs,
        crate::admin_api::get_job,
        crate::admin_api::cancel_job,
        crate::admin_api::list_bundles,
        crate::admin_api::export_bundle,
        crate::admin_api::import_bundle,
        crate::admin_api::download_bundle,
        crate::admin_api::upload_bundle,
        crate::admin_api::delete_bundle,
        crate::admin_api::list_users,
        crate::admin_api::create_user,
        crate::admin_api::update_user,
        crate::admin_api::delete_user,
        crate::admin_api::set_perm,
        crate::admin_api::revoke_perm,
        crate::admin_api::list_tokens,
        crate::admin_api::create_token,
        crate::admin_api::revoke_token,
        crate::http::create_token,
        crate::http::get_network,
        crate::http::set_network,
        crate::server_api::show,
        crate::server_api::set,
        crate::server_api::firewall_show,
        crate::server_api::firewall_set,
        crate::update_api::status,
        crate::update_api::upload,
        crate::update_api::apply,
        crate::update_api::cancel,
        crate::admin_api::reload_rules,
        crate::admin_api::list_audit,
        crate::cleanup_api::cleanup,
        crate::cleanup_api::gc,
        crate::cleanup_api::verify,
        crate::console::login::login,
        crate::console::login::logout,
        crate::console::login::me,
        crate::console::ticket,
        crate::account::options,
        crate::account::me::show,
        crate::account::me::update,
        crate::account::me::change_password,
        crate::account::me::revoke_tokens,
        crate::account::reset::request,
        crate::account::reset::check,
        crate::account::reset::confirm,
        crate::account::setup::status,
        crate::account::setup::create,
        crate::browse::list_repos,
        crate::browse::show_repo,
        crate::browse::list_projects,
        crate::browse::show_project,
        crate::browse::project_files,
        crate::browse::tree,
        crate::browse::search_versions,
        crate::browse::search_fields,
        crate::admin_api::seed,
        openapi_json,
    ),
    components(responses(BadRequest, NotFound, Conflict, Unavailable, Unauthorized, Forbidden)),
    modifiers(&Common),
    security(("basic" = []), ("bearer" = []), ("session" = [])),
    tags(
        (name = "repositories", description = "Repository definitions and stored files"),
        (name = "imports", description = "Folder, archive and Maven uploads into hosted repositories"),
        (name = "jobs", description = "Long-running work started by other calls"),
        (name = "bundles", description = "Air-gap transfer bundles (docs/architecture.md chapter 9)"),
        (name = "users", description = "Users, roles and per-repository grants"),
        (name = "tokens", description = "API tokens (`goatgan_...`)"),
        (name = "network", description = "Online / offline / auto mode"),
        (name = "server", description = "Listen address and base URL (docs/architecture.md 8.2)"),
        (name = "rules", description = "Format rule sets"),
        (name = "update", description = "Updating the server from an uploaded package (docs/architecture.md 14.5)"),
        (name = "audit", description = "Who changed what, newest first"),
        (name = "maintenance", description = "Cleanup policies, blob garbage collection and blob verification (docs/architecture.md chapters 3 and 9)"),
        (name = "console", description = "Console login and WebSocket tickets"),
        (name = "account", description = "Self-service for any user, password reset by mail and the first administrator (docs/architecture.md chapter 4)"),
        (name = "browse", description = "Read-only browsing and search for any user: projects, versions, files (docs/architecture.md chapter 5)"),
        (name = "meta", description = "This document"),
    ),
)]
pub struct ApiDoc;

/// The document as served (built once).
pub fn json() -> &'static str {
    static DOC: OnceLock<String> = OnceLock::new();
    DOC.get_or_init(|| {
        ApiDoc::openapi()
            .to_pretty_json()
            .expect("the OpenAPI document serializes")
    })
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/openapi.json", get(openapi_json))
}

/// This document. Public: it describes the API, not this server's data.
#[utoipa::path(
    get, path = "/api/openapi.json", tag = "meta", security(()),
    responses((status = 200, description = "OpenAPI 3.1 document", content_type = "application/json")),
)]
async fn openapi_json() -> axum::response::Response {
    ([(header::CONTENT_TYPE, "application/json")], json()).into_response()
}

/// Security schemes, shared error responses, and 401/403 on every
/// operation that needs credentials.
struct Common;

impl Modify for Common {
    fn modify(&self, doc: &mut utoipa::openapi::OpenApi) {
        let comps = doc.components.get_or_insert_with(Default::default);
        comps.add_security_scheme(
            "basic",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Basic)
                    .description(Some(
                        "User name and password, or a user name and an API token as the password.",
                    ))
                    .build(),
            ),
        );
        comps.add_security_scheme(
            "bearer",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("goatgan_...")
                    .description(Some(
                        "An API token (`goatgan_` followed by random characters). Its effective \
                         rights are the owner's rights intersected with the token's scopes; \
                         docs/architecture.md, 3.7, lists what each request needs.",
                    ))
                    .build(),
            ),
        );
        comps.add_security_scheme(
            "session",
            SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::with_description(
                crate::console::login::COOKIE,
                "The console's session cookie from `POST /api/admin/login`. Requests other \
                 than GET/HEAD/OPTIONS made with it must also send `X-Requested-With: goatgan`, \
                 or they are refused with 403.",
            ))),
        );

        let unauthorized: RefOr<utoipa::openapi::Response> =
            Ref::from_response_name("Unauthorized").into();
        let forbidden: RefOr<utoipa::openapi::Response> =
            Ref::from_response_name("Forbidden").into();
        for item in doc.paths.paths.values_mut() {
            for op in [
                &mut item.get,
                &mut item.put,
                &mut item.post,
                &mut item.delete,
                &mut item.patch,
            ]
            .into_iter()
            .flatten()
            {
                // `security(())` marks a public operation; anything else needs credentials.
                // OpenAPI requires a description on every response.
                for (status, resp) in op.responses.responses.iter_mut() {
                    if let RefOr::T(resp) = resp {
                        if resp.description.is_empty() {
                            resp.description = status
                                .parse::<u16>()
                                .ok()
                                .and_then(|c| StatusCode::from_u16(c).ok())
                                .and_then(|c| c.canonical_reason())
                                .unwrap_or("Response")
                                .to_string();
                        }
                    }
                }
                let public = op
                    .security
                    .as_ref()
                    .is_some_and(|s| s.iter().any(is_anonymous));
                if public {
                    continue;
                }
                let r = &mut op.responses.responses;
                r.entry("401".into())
                    .or_insert_with(|| unauthorized.clone());
                r.entry("403".into()).or_insert_with(|| forbidden.clone());
            }
        }
    }
}

fn is_anonymous(s: &utoipa::openapi::security::SecurityRequirement) -> bool {
    serde_json::to_value(s).is_ok_and(|v| v.as_object().is_some_and(|o| o.is_empty()))
}

// ---- errors ----

/// The error body of the management API.
#[derive(Serialize, ToSchema)]
pub struct ApiError {
    /// What went wrong, in English.
    pub error: String,
    pub code: ErrorCode,
}

/// The console's `error.code` values, plus `unauthorized` and `throttled` from login.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    NotFound,
    Conflict,
    Forbidden,
    Unavailable,
    Internal,
    Unauthorized,
    Throttled,
}

/// The request was not valid (`code: bad_request`).
#[derive(ToResponse)]
pub struct BadRequest(ApiError);

/// Nothing by that name (`code: not_found`).
#[derive(ToResponse)]
pub struct NotFound(ApiError);

/// The current state does not allow it (`code: conflict`).
#[derive(ToResponse)]
pub struct Conflict(ApiError);

/// The data directory or an upstream is not available (`code: unavailable`).
#[derive(ToResponse)]
pub struct Unavailable(ApiError);

/// No credentials, or wrong ones. A plain-text body; the `WWW-Authenticate:
/// Basic realm="goatgan"` header is left out for requests that send
/// `X-Requested-With: goatgan` (the console).
#[derive(ToResponse)]
#[response(content_type = "text/plain")]
pub struct Unauthorized(String);

/// Authenticated without the needed role or scope (plain text, for example
/// `forbidden: this needs the user:edit permission`), a change to an account
/// the caller may not make, or a cookie-authenticated write without
/// `X-Requested-With` (both an `ApiError` body).
#[derive(ToResponse)]
#[response(content_type = "text/plain")]
pub struct Forbidden(String);

// ---- response shapes built with json! ----

/// A repository as the console's `repos` topic shows it. No upstream secrets.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RepoView {
    pub name: String,
    pub format: String,
    pub kind: RepoKind,
    /// The named storage that holds its files; absent for a group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
    /// `false`: the repository is disabled and refuses every request.
    pub active: bool,
    /// The configuration file lists it, so startup creates it again if deleted.
    pub configured: bool,
    pub settings: RepoSettingsView,
    pub stats: RequestStats,
    pub cache: CacheStats,
}

/// Repository settings without credentials.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RepoSettingsView {
    pub anonymous_read: bool,
    /// Present only for `hidden`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<GroupSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_overrides: Option<HashMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup: Option<crate::config::CleanupPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docker: Option<crate::config::DockerSettings>,
    /// The introduction in Markdown (`settings.page`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProxyView {
    pub url: String,
    pub username: String,
    /// Whether an upstream password or token is stored.
    pub has_password: bool,
}

/// Requests in the last five minutes by outcome.
#[derive(Serialize, ToSchema)]
pub struct RequestStats {
    pub hit: u64,
    pub fetch: u64,
    pub stale: u64,
    pub miss: u64,
    pub upload: u64,
    pub error: u64,
    /// Requests per 30-second slot, oldest first; the last slot is the current one.
    pub series: Vec<u64>,
}

/// Stored files and remembered 404s. A group stores nothing itself.
#[derive(Serialize, ToSchema)]
pub struct CacheStats {
    pub assets: i64,
    pub bytes: i64,
    pub negative: i64,
}

/// One entry of `GET /api/admin/repos`.
#[derive(Serialize, ToSchema)]
pub struct RepoSummary {
    pub name: String,
    pub format: String,
    pub kind: RepoKind,
    pub active: bool,
    pub settings: RepoSummarySettings,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RepoSummarySettings {
    pub anonymous_read: bool,
    pub visibility: Visibility,
    pub proxy_url: Option<String>,
    pub members: Option<Vec<String>>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UserView {
    pub username: String,
    /// `admin`, `system_manager`, `user_manager`, `deployer` or `reader`.
    pub role: String,
    pub created_at: i64,
    /// Empty: not set.
    pub display_name: String,
    /// Empty: not set.
    pub email: String,
    pub perms: Vec<Grant>,
}

#[derive(Serialize, ToSchema)]
pub struct Grant {
    pub repo: String,
    /// `read`, `write` or `admin`.
    pub perm: String,
}

/// A token without its value or hash.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TokenView {
    pub id: i64,
    pub username: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    /// Updated at most once a minute.
    pub last_used_at: Option<i64>,
    /// The value is kept sealed; an administrator can show it again in the console.
    pub kept: bool,
}

/// A new token. `token` appears in this response and nowhere else.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreatedToken {
    pub id: i64,
    pub token: String,
    /// Present when an admin created it for a user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Comma-separated scope names (for example `read,write` or
    /// `repo:files:write`).
    pub scopes: String,
    pub expires_at: Option<i64>,
}

/// A job was started; follow it with `GET /api/admin/jobs/{id}`.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobStarted {
    pub job_id: u64,
}

#[derive(Serialize, ToSchema)]
pub struct Removed {
    /// Files deleted (or evicted from a proxy cache).
    pub removed: u64,
}

/// An archive kept for `POST /api/admin/repos/{name}/import` (`uploadId`).
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UploadedArchive {
    pub upload_id: String,
    /// `zip`, `tar.gz` or `file`, from the first bytes of the body.
    pub kind: String,
    pub size: u64,
    /// Seconds until an unused upload is deleted.
    pub expires_in: u64,
    /// What the file looks like.
    pub detected: crate::inspect::Detected,
}

#[derive(Serialize, ToSchema)]
pub struct MavenUploaded {
    /// Stored paths: the file, and the generated pom when there was one.
    pub paths: Vec<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BundleFile {
    pub file: String,
    pub size: u64,
    pub modified_at: i64,
    /// Where to download it.
    pub url: String,
}

#[derive(Serialize, ToSchema)]
pub struct BundleReceived {
    pub file: String,
    pub size: u64,
}

/// A single-use WebSocket ticket: `GET /api/console/ws` with
/// `Sec-WebSocket-Protocol: goatgan.console.v1, ticket.<ticket>`.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Ticket {
    pub ticket: String,
    /// Seconds.
    pub expires_in: u64,
}

#[derive(Serialize, ToSchema)]
pub struct Account {
    pub username: String,
    pub role: String,
}

/// Too many failed logins from this client or for this user name.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Throttled {
    pub error: String,
    /// `throttled`.
    pub code: ErrorCode,
    /// Seconds, also in the `Retry-After` header.
    pub retry_after: u64,
}
