//! OCI Distribution API v2 at `/v2/` (`docker`, `podman`, `crane`, `skopeo`).
//!
//! The first component of an image name is the Goatgan repository:
//! `docker pull host:8081/docker-hub/library/alpine:3` reads image
//! `library/alpine` from repository `docker-hub`. Reads go through the generic
//! pipeline (hosted, proxy cache, group) at the stored paths of
//! [`goatgan_formats::docker`]; pushes go to hosted repositories only.
//!
//! A repository with `settings.docker.domain` also answers on that host at the
//! registry root: `docker pull docker.example.com/library/alpine:3`.
//!
//! Requests without usable credentials get a Bearer challenge for the token
//! endpoint [`token`] (`/v2/token`). Basic (password or `goatgan_` token) and
//! `Bearer goatgan_...` sent directly keep working.
//!
//! Also: the referrers API ([`referrers`]) and `Range` reads of blobs.

mod domain;
mod range;
mod referrers;
pub mod token;

pub use domain::valid_domain;
use domain::{disabled_domain, domain_repo, realm, request_host, target, Target};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body as AxumBody;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Extension, Router};
use bytes::Bytes;
use futures::StreamExt;
use goatgan_formats::docker::{
    self, blob_path, manifest_path, parse_digest, tag_path, taglist_path, tags_of, tags_prefix,
    Reference, MAX_MANIFEST,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::auth::{Access, Principal};
use crate::config::RepoKind;
use crate::http::{noted, AppState, RepoNote};
use crate::service::{Body, Error, Repo};
use crate::visibility::DISABLED;
use token::Grant;

/// Upload sessions idle longer than this are dropped (with their temporary file).
const UPLOAD_IDLE: Duration = Duration::from_secs(3600);
/// Chunked uploads one caller may have open at once.
const UPLOADS_PER_CALLER: usize = 256;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v2", any(ping))
        .route("/v2/", any(ping))
        .route("/v2/token", get(token::token))
        .route("/v2/{*path}", any(dispatch))
        .layer(Extension(Arc::new(Uploads::default())))
        .layer(middleware::map_response(api_version))
}

async fn api_version(mut resp: Response) -> Response {
    resp.headers_mut().insert(
        "docker-distribution-api-version",
        HeaderValue::from_static("registry/2.0"),
    );
    resp
}

// ---- responses ----

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    error_detail(status, code, message, serde_json::Value::Null)
}

fn error_detail(
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
    detail: serde_json::Value,
) -> Response {
    let body = json!({ "errors": [{ "code": code, "message": message.into(), "detail": detail }] });
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// `401` with the challenge that sends a client to the token endpoint.
/// `scope` names what it was trying (`repository:<name>:pull`).
fn unauthorized(st: &AppState, headers: &HeaderMap, scope: Option<&str>) -> Response {
    let mut r = error(
        StatusCode::UNAUTHORIZED,
        "UNAUTHORIZED",
        "authentication required",
    );
    let (base, service) = realm(st, headers);
    let mut ch = format!("Bearer realm=\"{base}/v2/token\",service=\"{service}\"");
    if let Some(s) = scope {
        ch.push_str(&format!(",scope=\"{s}\""));
    }
    if let Ok(v) = HeaderValue::from_str(&ch) {
        r.headers_mut().insert(header::WWW_AUTHENTICATE, v);
    }
    r
}

fn internal(e: impl std::fmt::Display) -> Response {
    tracing::error!(err = %e, "internal error");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "UNKNOWN",
        "internal error",
    )
}

/// Maps a service error; `missing` and `bad` are the OCI codes for 404 and 400.
fn service_error(e: Error, missing: &str, bad: &str) -> Response {
    match e {
        Error::NotFound => error(StatusCode::NOT_FOUND, missing, "not found"),
        Error::Upstream => error(StatusCode::BAD_GATEWAY, "UNKNOWN", e.to_string()),
        Error::RedeployDenied => error(StatusCode::CONFLICT, "DENIED", e.to_string()),
        Error::BadRequest(m) => error(StatusCode::BAD_REQUEST, bad, m),
        Error::ReadOnly => read_only(),
        Error::TokenRequired(m) => error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", m),
        Error::Internal(e) => internal(e),
    }
}

fn disabled() -> Response {
    error(StatusCode::FORBIDDEN, "DENIED", DISABLED)
}

fn read_only() -> Response {
    error(
        StatusCode::METHOD_NOT_ALLOWED,
        "UNSUPPORTED",
        "repository is read-only: push to a hosted repository",
    )
}

fn respond(
    status: StatusCode,
    headers: Vec<(header::HeaderName, String)>,
    body: AxumBody,
) -> Response {
    let mut b = Response::builder().status(status);
    for (k, v) in headers {
        b = b.header(k, v);
    }
    b.body(body).unwrap_or_else(internal)
}

fn digest_header(hex: &str) -> (header::HeaderName, String) {
    (
        header::HeaderName::from_static("docker-content-digest"),
        format!("sha256:{hex}"),
    )
}

// ---- routing and access ----

/// What a `/v2/<name>/...` path asks for.
#[derive(Debug, PartialEq, Eq)]
enum Op<'a> {
    Manifest(&'a str),
    Blob(&'a str),
    Uploads,
    Upload(&'a str),
    Tags,
    Referrers(&'a str),
}

/// Splits `<name>/<endpoint>`. Parsed from the right, since names have slashes.
fn parse_path(path: &str) -> Option<(&str, Op<'_>)> {
    let p = path.strip_suffix('/').unwrap_or(path);
    if let Some(n) = p.strip_suffix("/tags/list") {
        return Some((n, Op::Tags));
    }
    if let Some(n) = p.strip_suffix("/blobs/uploads") {
        return Some((n, Op::Uploads));
    }
    let (head, last) = p.rsplit_once('/')?;
    let (name, kind) = head.rsplit_once('/')?;
    match kind {
        "manifests" => Some((name, Op::Manifest(last))),
        "blobs" => Some((name, Op::Blob(last))),
        "referrers" => Some((name, Op::Referrers(last))),
        "uploads" => Some((name.strip_suffix("/blobs")?, Op::Upload(last))),
        _ => None,
    }
}

/// Who is calling.
#[derive(Default)]
struct Caller {
    user: Option<Principal>,
    /// Set for a token from [`token`]: the repositories it is limited to.
    grants: Option<Vec<Grant>>,
}

/// Credentials that were not accepted.
enum Refused {
    /// Wrong or expired: answered with the challenge.
    Invalid,
    /// Any other answer (throttled, internal error).
    Other(Response),
}

async fn caller(st: &AppState, headers: &HeaderMap) -> Result<Caller, Refused> {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    // Logged-out podman/skopeo answer the Basic challenge with an empty
    // user and password (`:`); that is an anonymous request.
    if auth == Some("Basic Og==") {
        return Ok(Caller::default());
    }
    if let Some(t) = auth
        .and_then(|a| a.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| token::is_ours(t))
    {
        let claims = token::verify(t, crate::db::now_unix()).ok_or(Refused::Invalid)?;
        let user = match token::principal(st, &claims).await {
            Ok(Some(u)) => Some(u),
            Ok(None) if claims.user.is_some() => return Err(Refused::Invalid),
            Ok(None) => None,
            Err(e) => return Err(Refused::Other(internal(e))),
        };
        return Ok(Caller {
            user,
            grants: Some(claims.grants),
        });
    }
    match crate::http::principal(&st.svc, headers).await {
        Ok(user) => Ok(Caller { user, grants: None }),
        Err(r) if r.status() == StatusCode::UNAUTHORIZED => Err(Refused::Invalid),
        Err(r) => Err(Refused::Other(r)),
    }
}

/// Whether `c` may do `need` in `repo`: nothing while it is disabled,
/// anonymous reads where it allows them; otherwise the user's rights, within
/// a token's grants.
async fn allowed(st: &AppState, c: &Caller, repo: &Repo, need: Access) -> Result<bool, Response> {
    if !repo.active {
        return Ok(false);
    }
    let Some(u) = &c.user else {
        return Ok(need == Access::Read && repo.settings.visibility.anonymous_read());
    };
    if c.grants
        .as_ref()
        .is_some_and(|g| !g.iter().any(|g| g.allows(repo.id, need)))
    {
        return Ok(false);
    }
    u.can(&st.svc.db, repo.id, need).await.map_err(internal)
}

/// `GET /v2/`: 200 for a client with valid credentials (or a token, even an
/// anonymous one), otherwise the challenge that makes `docker login` log in.
async fn ping(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if disabled_domain(&st, &headers) {
        return disabled();
    }
    match caller(&st, &headers).await {
        Ok(c) if c.user.is_some() || c.grants.is_some() => {
            ([(header::CONTENT_TYPE, "application/json")], "{}").into_response()
        }
        Ok(_) | Err(Refused::Invalid) => unauthorized(&st, &headers, None),
        Err(Refused::Other(r)) => r,
    }
}

/// One request against an image.
struct Ctx<'a> {
    st: &'a AppState,
    repo: &'a Arc<Repo>,
    /// The image within the repository (`library/alpine`).
    image: &'a str,
    /// The name the client uses (`docker-hub/library/alpine`, or
    /// `library/alpine` on the repository's Docker domain).
    full: &'a str,
    caller: &'a Caller,
    /// The repository was chosen by the `Host` header.
    domain: bool,
    query: HashMap<String, String>,
}

impl Ctx<'_> {
    async fn audit(&self, action: &str, path: &str) {
        let who = self
            .caller
            .user
            .as_ref()
            .map(|u| u.username.as_str())
            .unwrap_or_default();
        self.st
            .svc
            .audit(who, action, &format!("{}/{path}", self.repo.name))
            .await;
    }

    /// The refusal for writes to a proxy or group.
    fn not_hosted(&self) -> Option<Response> {
        (self.repo.kind != RepoKind::Hosted).then(read_only)
    }
}

async fn dispatch(
    State(st): State<AppState>,
    Extension(uploads): Extension<Arc<Uploads>>,
    Path(path): Path<String>,
    req: Request,
) -> Response {
    let Some((full, op)) = parse_path(&path) else {
        return error(
            StatusCode::NOT_FOUND,
            "UNSUPPORTED",
            "unknown registry endpoint",
        );
    };
    let method = req.method().clone();
    let read = method == Method::GET || method == Method::HEAD;
    let need = if read { Access::Read } else { Access::Write };
    let scope = token::scope(full, need);
    let Some(Target {
        repo,
        image,
        domain,
    }) = target(&st, req.headers(), full)
    else {
        let on_domain = request_host(req.headers()).is_some_and(|h| domain_repo(&st, &h).is_some());
        return match full.split_once('/').filter(|(_, i)| docker::valid_name(i)) {
            // Without an account a missing name answers like a repository
            // that needs one, so names cannot be probed.
            Some((repo_name, _)) if !on_domain => match caller(&st, req.headers()).await {
                Ok(c) if c.user.is_some() => error(
                    StatusCode::NOT_FOUND,
                    "NAME_UNKNOWN",
                    format!("no Docker repository {repo_name}"),
                ),
                Ok(_) | Err(Refused::Invalid) => unauthorized(&st, req.headers(), Some(&scope)),
                Err(Refused::Other(r)) => r,
            },
            _ => error(
                StatusCode::BAD_REQUEST,
                "NAME_INVALID",
                "image names are <repository>/<image>",
            ),
        };
    };
    let mut note = RepoNote {
        repo: repo.name.clone(),
        path: path[full.len() - image.len()..].to_string(),
        outcome: None,
        via: None,
        bytes: req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse().ok())
            .unwrap_or(0),
    };
    let caller = match caller(&st, req.headers()).await {
        Ok(c) => c,
        Err(Refused::Invalid) => {
            return noted(unauthorized(&st, req.headers(), Some(&scope)), note)
        }
        Err(Refused::Other(r)) => return noted(r, note),
    };
    // Without an account, a repository it may not read answers like a missing one.
    if caller.user.is_none() && !repo.settings.visibility.anonymous_read() {
        return noted(unauthorized(&st, req.headers(), Some(&scope)), note);
    }
    if !repo.active {
        return noted(disabled(), note);
    }
    match allowed(&st, &caller, &repo, need).await {
        Ok(true) => {}
        Ok(false) if caller.user.is_none() => {
            return noted(unauthorized(&st, req.headers(), Some(&scope)), note)
        }
        Ok(false) => {
            return noted(
                error(
                    StatusCode::FORBIDDEN,
                    "DENIED",
                    "access to the repository denied",
                ),
                note,
            )
        }
        Err(r) => return noted(r, note),
    }
    let range = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let ctx = Ctx {
        st: &st,
        repo: &repo,
        image: &image,
        full,
        caller: &caller,
        domain,
        query: Query::try_from_uri(req.uri())
            .map(|q| q.0)
            .unwrap_or_default(),
    };
    let head = method == Method::HEAD;
    let resp = match (op, method) {
        (Op::Manifest(r), _) if read => get_manifest(&ctx, r, head, &mut note).await,
        (Op::Manifest(r), Method::PUT) => put_manifest(&ctx, r, req).await,
        (Op::Manifest(r), Method::DELETE) => delete_manifest(&ctx, r).await,
        (Op::Blob(d), _) if read => get_blob(&ctx, d, head, range.as_deref(), &mut note).await,
        (Op::Referrers(d), _) if read => referrers::referrers(&ctx, d, &mut note).await,
        (Op::Blob(d), Method::DELETE) => delete_blob(&ctx, d).await,
        (Op::Tags, _) if read => tags(&ctx, &mut note).await,
        (Op::Uploads, Method::POST) => start_upload(&ctx, &uploads, req).await,
        (Op::Upload(id), Method::PATCH) => patch_upload(&ctx, &uploads, id, req).await,
        (Op::Upload(id), Method::PUT) => finish_upload(&ctx, &uploads, id, req).await,
        (Op::Upload(id), Method::GET) => upload_status(&ctx, &uploads, id).await,
        (Op::Upload(id), Method::DELETE) => {
            uploads.remove(id);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => error(
            StatusCode::METHOD_NOT_ALLOWED,
            "UNSUPPORTED",
            "method not allowed",
        ),
    };
    noted(resp, note)
}

// ---- manifests ----

async fn get_manifest(ctx: &Ctx<'_>, r: &str, head: bool, note: &mut RepoNote) -> Response {
    let Some(reference) = Reference::parse(r) else {
        return error(
            StatusCode::NOT_FOUND,
            "MANIFEST_UNKNOWN",
            "invalid reference",
        );
    };
    let p = reference.path(ctx.image);
    let served = match ctx.st.svc.get(ctx.repo, &p).await {
        Ok(s) => s,
        Err(e) => return service_error(e, "MANIFEST_UNKNOWN", "MANIFEST_INVALID"),
    };
    note.outcome = Some(served.outcome);
    note.via = served.via.clone();
    let via = served.via.clone();
    let data = match served.into_bytes().await {
        Ok(d) => d,
        Err(e) => return service_error(e, "MANIFEST_UNKNOWN", "MANIFEST_INVALID"),
    };
    let hex = hex::encode(Sha256::digest(&data));
    if matches!(reference, Reference::Tag(_)) {
        // The repository that actually holds the tag (a group member, or this proxy).
        let holder = via
            .as_deref()
            .and_then(|v| ctx.st.svc.repo(v))
            .unwrap_or_else(|| ctx.repo.clone());
        let alias = manifest_path(ctx.image, &hex);
        if let Err(e) = ctx.st.svc.oci_remember_digest(&holder, &p, &alias).await {
            tracing::warn!(repo = %holder.name, path = %alias, err = %e, "remember manifest digest");
        }
    }
    if !head {
        note.bytes = data.len() as u64;
    }
    let headers = vec![
        (header::CONTENT_TYPE, docker::media_type(&data)),
        (header::CONTENT_LENGTH, data.len().to_string()),
        (header::ETAG, format!("\"sha256:{hex}\"")),
        digest_header(&hex),
    ];
    let body = if head {
        AxumBody::empty()
    } else {
        AxumBody::from(data)
    };
    respond(StatusCode::OK, headers, body)
}

async fn put_manifest(ctx: &Ctx<'_>, r: &str, req: Request) -> Response {
    if let Some(resp) = ctx.not_hosted() {
        return resp;
    }
    let Some(reference) = Reference::parse(r) else {
        return error(
            StatusCode::BAD_REQUEST,
            "TAG_INVALID",
            "invalid tag or digest",
        );
    };
    let ct = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let data = match read_limited(req.into_body(), MAX_MANIFEST).await {
        Ok(d) => d,
        Err(m) => return error(StatusCode::BAD_REQUEST, "MANIFEST_INVALID", m),
    };
    let m = match docker::parse_manifest(&data, ct.as_deref()) {
        Ok(m) => m,
        Err(msg) => return error(StatusCode::BAD_REQUEST, "MANIFEST_INVALID", msg),
    };
    let hex = hex::encode(Sha256::digest(&data));
    if let Reference::Digest(want) = &reference {
        if *want != hex {
            return error(
                StatusCode::BAD_REQUEST,
                "DIGEST_INVALID",
                "manifest does not match the digest it was pushed to",
            );
        }
    }
    let needed = m
        .blobs
        .iter()
        .map(|h| (h, blob_path(ctx.image, h), "MANIFEST_BLOB_UNKNOWN"))
        .chain(
            m.manifests
                .iter()
                .map(|h| (h, manifest_path(ctx.image, h), "MANIFEST_UNKNOWN")),
        );
    for (h, p, code) in needed {
        match ctx.st.svc.db.get_asset(ctx.repo.id, &p).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return error_detail(
                    StatusCode::BAD_REQUEST,
                    code,
                    format!("sha256:{h} is not in {}", ctx.full),
                    json!({ "digest": format!("sha256:{h}") }),
                )
            }
            Err(e) => return internal(e),
        }
    }
    let mut paths = vec![manifest_path(ctx.image, &hex)];
    if let Reference::Tag(t) = &reference {
        paths.push(tag_path(ctx.image, t));
    }
    for p in &paths {
        let body = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from(data.clone()))]);
        if let Err(e) = ctx.st.svc.put(ctx.repo, p, body, "upload").await {
            return service_error(e, "MANIFEST_UNKNOWN", "MANIFEST_INVALID");
        }
        ctx.audit("asset.put", p).await;
    }
    if let Err(e) = referrers::record(&ctx.st.svc, ctx.repo, ctx.image, &hex, &m, data.len()).await
    {
        return internal(e);
    }
    let mut headers = vec![
        (
            header::LOCATION,
            format!("/v2/{}/manifests/sha256:{hex}", ctx.full),
        ),
        digest_header(&hex),
        (header::CONTENT_LENGTH, "0".into()),
    ];
    // Tells the client the subject was taken in, so it need not fall back
    // to the referrers tag schema.
    if let Some(s) = &m.subject {
        headers.push((
            header::HeaderName::from_static("oci-subject"),
            format!("sha256:{s}"),
        ));
    }
    respond(StatusCode::CREATED, headers, AxumBody::empty())
}

/// A digest removes the manifest and every tag pointing at it; a tag removes the tag.
async fn delete_manifest(ctx: &Ctx<'_>, r: &str) -> Response {
    if let Some(resp) = ctx.not_hosted() {
        return resp;
    }
    let svc = &ctx.st.svc;
    let mut doomed = Vec::new();
    match Reference::parse(r) {
        None => {
            return error(
                StatusCode::NOT_FOUND,
                "MANIFEST_UNKNOWN",
                "invalid reference",
            )
        }
        Some(Reference::Tag(t)) => doomed.push(tag_path(ctx.image, &t)),
        Some(Reference::Digest(h)) => {
            let tags = match svc
                .db
                .list_assets(ctx.repo.id, &tags_prefix(ctx.image))
                .await
            {
                Ok(t) => t,
                Err(e) => return internal(e),
            };
            doomed.extend(
                tags.into_iter()
                    .filter(|a| a.blob_sha256 == h)
                    .map(|a| a.path),
            );
            // The manifest goes last, so a failure leaves it reachable by digest.
            doomed.push(manifest_path(ctx.image, &h));
        }
    }
    let last = doomed.len() - 1;
    for (i, p) in doomed.iter().enumerate() {
        match svc.delete(ctx.repo, p).await {
            Ok(()) => ctx.audit("asset.delete", p).await,
            // A tag that went away meanwhile is fine; the target itself must exist.
            Err(Error::NotFound) if i < last => {}
            Err(e) => return service_error(e, "MANIFEST_UNKNOWN", "MANIFEST_INVALID"),
        }
    }
    StatusCode::ACCEPTED.into_response()
}

async fn tags(ctx: &Ctx<'_>, note: &mut RepoNote) -> Response {
    let data = match ctx.st.svc.get(ctx.repo, &taglist_path(ctx.image)).await {
        Ok(s) => {
            note.outcome = Some(s.outcome);
            note.via = s.via.clone();
            s.into_bytes().await
        }
        Err(e) => Err(e),
    };
    let mut tags = match data.map(|d| tags_of(&d)) {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => return internal(e),
        Err(Error::NotFound) => {
            return error(
                StatusCode::NOT_FOUND,
                "NAME_UNKNOWN",
                format!("no image {}", ctx.full),
            )
        }
        Err(e) => return service_error(e, "NAME_UNKNOWN", "UNKNOWN"),
    };
    tags.sort();
    tags.dedup();
    if let Some(last) = ctx.query.get("last") {
        tags.retain(|t| t > last);
    }
    let mut headers = vec![];
    if let Some(n) = ctx.query.get("n").and_then(|n| n.parse::<usize>().ok()) {
        if tags.len() > n {
            tags.truncate(n);
            if let Some(last) = tags.last() {
                headers.push((
                    header::LINK,
                    format!(
                        "</v2/{}/tags/list?n={n}&last={last}>; rel=\"next\"",
                        ctx.full
                    ),
                ));
            }
        }
    }
    headers.push((header::CONTENT_TYPE, "application/json".into()));
    let body = json!({ "name": ctx.full, "tags": tags }).to_string();
    respond(StatusCode::OK, headers, AxumBody::from(body))
}

// ---- blobs ----

async fn get_blob(
    ctx: &Ctx<'_>,
    d: &str,
    head: bool,
    range: Option<&str>,
    note: &mut RepoNote,
) -> Response {
    let Some(hex) = parse_digest(d) else {
        return error(StatusCode::NOT_FOUND, "BLOB_UNKNOWN", "unsupported digest");
    };
    let served = match ctx.st.svc.get(ctx.repo, &blob_path(ctx.image, hex)).await {
        Ok(s) => s,
        Err(e) => return service_error(e, "BLOB_UNKNOWN", "DIGEST_INVALID"),
    };
    note.outcome = Some(served.outcome);
    note.via = served.via.clone();
    let size = served.size;
    let mut headers = vec![
        (header::CONTENT_TYPE, "application/octet-stream".to_string()),
        (header::ACCEPT_RANGES, "bytes".to_string()),
        (header::ETAG, format!("\"sha256:{hex}\"")),
        digest_header(hex),
    ];
    if head {
        headers.push((header::CONTENT_LENGTH, size.to_string()));
        return respond(StatusCode::OK, headers, AxumBody::empty());
    }
    let (start, end) = match range.map(|r| range::parse_range(r, size)) {
        None | Some(None) => {
            note.bytes = size;
            headers.push((header::CONTENT_LENGTH, size.to_string()));
            let body = match served.body {
                Body::Bytes(b) => AxumBody::from(b),
                Body::Blob(r) => AxumBody::from_stream(ReaderStream::new(r)),
            };
            return respond(StatusCode::OK, headers, body);
        }
        Some(Some(Ok(r))) => r,
        Some(Some(Err(()))) => {
            let mut r = error(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "RANGE_INVALID",
                format!("the blob has {size} bytes"),
            );
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{size}")) {
                r.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            return r;
        }
    };
    let len = end - start + 1;
    note.bytes = len;
    let body = match range::slice(served, start, len).await {
        Ok(b) => b,
        Err(e) => return internal(e),
    };
    headers.push((header::CONTENT_LENGTH, len.to_string()));
    headers.push((header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}")));
    respond(StatusCode::PARTIAL_CONTENT, headers, body)
}

async fn delete_blob(ctx: &Ctx<'_>, d: &str) -> Response {
    if let Some(resp) = ctx.not_hosted() {
        return resp;
    }
    let Some(hex) = parse_digest(d) else {
        return error(StatusCode::NOT_FOUND, "BLOB_UNKNOWN", "unsupported digest");
    };
    let p = blob_path(ctx.image, hex);
    match ctx.st.svc.delete(ctx.repo, &p).await {
        Ok(()) => {
            ctx.audit("asset.delete", &p).await;
            StatusCode::ACCEPTED.into_response()
        }
        Err(e) => service_error(e, "BLOB_UNKNOWN", "DIGEST_INVALID"),
    }
}

fn blob_created(ctx: &Ctx<'_>, hex: &str) -> Response {
    respond(
        StatusCode::CREATED,
        vec![
            (
                header::LOCATION,
                format!("/v2/{}/blobs/sha256:{hex}", ctx.full),
            ),
            digest_header(hex),
            (header::CONTENT_LENGTH, "0".into()),
        ],
        AxumBody::empty(),
    )
}

// ---- uploads ----

struct Upload {
    repo_id: i64,
    name: String,
    /// Taken when the upload finishes.
    file: Option<tempfile::TempPath>,
    hasher: Sha256,
    size: u64,
    touched: Instant,
}

struct Session {
    /// The user who started it; `None` for anonymous callers.
    owner: Option<i64>,
    upload: Arc<tokio::sync::Mutex<Upload>>,
}

/// Chunked upload sessions by id. They live in memory: a restart drops them
/// and clients start the upload again.
#[derive(Default)]
struct Uploads(Mutex<HashMap<String, Session>>);

impl Uploads {
    /// `None` when `owner` already has [`UPLOADS_PER_CALLER`] open.
    fn start(&self, owner: Option<i64>, u: Upload) -> Option<String> {
        let mut m = self.0.lock().unwrap();
        m.retain(|_, s| {
            s.upload
                .try_lock()
                .map_or(true, |u| u.touched.elapsed() < UPLOAD_IDLE)
        });
        if m.values().filter(|s| s.owner == owner).count() >= UPLOADS_PER_CALLER {
            return None;
        }
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).expect("system random source");
        let id = hex::encode(id);
        let upload = Arc::new(tokio::sync::Mutex::new(u));
        m.insert(id.clone(), Session { owner, upload });
        Some(id)
    }

    fn get(&self, id: &str) -> Option<Arc<tokio::sync::Mutex<Upload>>> {
        self.0.lock().unwrap().get(id).map(|s| s.upload.clone())
    }

    fn remove(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }
}

fn upload_headers(ctx: &Ctx<'_>, id: &str, size: u64) -> Vec<(header::HeaderName, String)> {
    vec![
        (
            header::LOCATION,
            format!("/v2/{}/blobs/uploads/{id}", ctx.full),
        ),
        (header::RANGE, format!("0-{}", size.saturating_sub(1))),
        (
            header::HeaderName::from_static("docker-upload-uuid"),
            id.to_string(),
        ),
        (header::CONTENT_LENGTH, "0".into()),
    ]
}

/// `POST .../blobs/uploads/`: cross-repository mount, monolithic upload
/// (`?digest=`) or the start of a chunked upload.
async fn start_upload(ctx: &Ctx<'_>, uploads: &Uploads, req: Request) -> Response {
    if let Some(resp) = ctx.not_hosted() {
        return resp;
    }
    if let (Some(hex), Some(from)) = (
        ctx.query.get("mount").and_then(|m| parse_digest(m)),
        ctx.query.get("from"),
    ) {
        if let Some(resp) = mount(ctx, hex, from).await {
            return resp;
        }
    }
    if let Some(d) = ctx.query.get("digest") {
        let Some(hex) = parse_digest(d) else {
            return error(
                StatusCode::BAD_REQUEST,
                "DIGEST_INVALID",
                "unsupported digest",
            );
        };
        let p = blob_path(ctx.image, hex);
        let body = req.into_body().into_data_stream();
        return match ctx.st.svc.put(ctx.repo, &p, body, "upload").await {
            Ok(()) => {
                ctx.audit("asset.put", &p).await;
                blob_created(ctx, hex)
            }
            Err(e) => service_error(e, "BLOB_UNKNOWN", "DIGEST_INVALID"),
        };
    }
    let file = match ctx.st.svc.oci_upload_file() {
        Ok(f) => f,
        Err(e) => return internal(e),
    };
    let owner = ctx.caller.user.as_ref().map(|u| u.user_id);
    let started = uploads.start(
        owner,
        Upload {
            repo_id: ctx.repo.id,
            name: ctx.full.to_string(),
            file: Some(file),
            hasher: Sha256::new(),
            size: 0,
            touched: Instant::now(),
        },
    );
    let Some(id) = started else {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "TOOMANYREQUESTS",
            format!("more than {UPLOADS_PER_CALLER} uploads open; finish or cancel some"),
        );
    };
    respond(
        StatusCode::ACCEPTED,
        upload_headers(ctx, &id, 0),
        AxumBody::empty(),
    )
}

/// Links a blob the caller can read in `from` (`<repository>/<image>`).
/// `None` = not possible, so the client uploads instead.
async fn mount(ctx: &Ctx<'_>, hex: &str, from: &str) -> Option<Response> {
    let svc = &ctx.st.svc;
    let target = blob_path(ctx.image, hex);
    if svc.db.get_asset(ctx.repo.id, &target).await.ok()?.is_some() {
        return Some(blob_created(ctx, hex));
    }
    // `from` is spelled like the client's names: on a Docker domain it is an
    // image of the same repository.
    let (src, image) = if ctx.domain {
        (ctx.repo.clone(), from)
    } else {
        let (repo_name, image) = from.split_once('/')?;
        (svc.repo(repo_name)?, image)
    };
    if src.format.name() != "docker" || !docker::valid_name(image) {
        return None;
    }
    if !allowed(ctx.st, ctx.caller, &src, Access::Read).await.ok()? {
        return None;
    }
    let asset = svc
        .db
        .get_asset(src.id, &blob_path(image, hex))
        .await
        .ok()??;
    svc.oci_link(ctx.repo, &target, &asset).await.ok()?;
    ctx.audit("asset.put", &target).await;
    Some(blob_created(ctx, hex))
}

fn no_upload() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "BLOB_UPLOAD_UNKNOWN",
        "no such upload",
    )
}

fn same_image(u: &Upload, ctx: &Ctx<'_>) -> bool {
    u.repo_id == ctx.repo.id && u.name == ctx.full
}

async fn append(u: &mut Upload, body: AxumBody) -> anyhow::Result<()> {
    let path = u
        .file
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("upload finished"))?;
    let mut f = tokio::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .await?;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        f.write_all(&chunk).await?;
        u.hasher.update(&chunk);
        u.size += chunk.len() as u64;
    }
    f.flush().await?;
    u.touched = Instant::now();
    Ok(())
}

async fn patch_upload(ctx: &Ctx<'_>, uploads: &Uploads, id: &str, req: Request) -> Response {
    let Some(s) = uploads.get(id) else {
        return no_upload();
    };
    let mut u = s.lock().await;
    if !same_image(&u, ctx) {
        return no_upload();
    }
    let start = req
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| r.split('-').next()?.trim().parse::<u64>().ok());
    if start.is_some_and(|s| s != u.size) {
        let mut r = error(
            StatusCode::RANGE_NOT_SATISFIABLE,
            "BLOB_UPLOAD_INVALID",
            "chunk does not continue the upload",
        );
        for (k, v) in upload_headers(ctx, id, u.size) {
            if k != header::CONTENT_LENGTH {
                r.headers_mut().insert(
                    k,
                    HeaderValue::from_str(&v).unwrap_or(HeaderValue::from_static("")),
                );
            }
        }
        return r;
    }
    if let Err(e) = append(&mut u, req.into_body()).await {
        return error(
            StatusCode::BAD_REQUEST,
            "BLOB_UPLOAD_INVALID",
            e.to_string(),
        );
    }
    respond(
        StatusCode::ACCEPTED,
        upload_headers(ctx, id, u.size),
        AxumBody::empty(),
    )
}

async fn upload_status(ctx: &Ctx<'_>, uploads: &Uploads, id: &str) -> Response {
    let Some(s) = uploads.get(id) else {
        return no_upload();
    };
    let u = s.lock().await;
    if !same_image(&u, ctx) {
        return no_upload();
    }
    respond(
        StatusCode::NO_CONTENT,
        upload_headers(ctx, id, u.size),
        AxumBody::empty(),
    )
}

/// `PUT .../blobs/uploads/<id>?digest=`: the last chunk (optional), then the
/// blob is stored if it hashes to the digest.
async fn finish_upload(ctx: &Ctx<'_>, uploads: &Uploads, id: &str, req: Request) -> Response {
    let Some(hex) = ctx.query.get("digest").and_then(|d| parse_digest(d)) else {
        return error(
            StatusCode::BAD_REQUEST,
            "DIGEST_INVALID",
            "digest parameter missing or unsupported",
        );
    };
    let Some(s) = uploads.get(id) else {
        return no_upload();
    };
    let mut u = s.lock().await;
    if !same_image(&u, ctx) {
        return no_upload();
    }
    if let Err(e) = append(&mut u, req.into_body()).await {
        return error(
            StatusCode::BAD_REQUEST,
            "BLOB_UPLOAD_INVALID",
            e.to_string(),
        );
    }
    uploads.remove(id);
    let got = hex::encode(u.hasher.clone().finalize());
    if got != hex {
        return error(
            StatusCode::BAD_REQUEST,
            "DIGEST_INVALID",
            "upload does not match digest",
        );
    }
    let Some(file) = u.file.take() else {
        return no_upload();
    };
    let p = blob_path(ctx.image, hex);
    match ctx
        .st
        .svc
        .oci_put_file(ctx.repo, &p, file, got, u.size)
        .await
    {
        Ok(()) => {
            ctx.audit("asset.put", &p).await;
            blob_created(ctx, hex)
        }
        Err(e) => service_error(e, "BLOB_UNKNOWN", "DIGEST_INVALID"),
    }
}

async fn read_limited(body: AxumBody, max: usize) -> Result<Vec<u8>, String> {
    let mut stream = body.into_data_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("reading body: {e}"))?;
        if out.len() + chunk.len() > max {
            return Err(format!("larger than {max} bytes"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        let d = "sha256:abc";
        assert_eq!(
            parse_path("r/library/alpine/manifests/3"),
            Some(("r/library/alpine", Op::Manifest("3")))
        );
        assert_eq!(
            parse_path(&format!("r/a/blobs/{d}")),
            Some(("r/a", Op::Blob(d)))
        );
        assert_eq!(parse_path("r/a/blobs/uploads/"), Some(("r/a", Op::Uploads)));
        assert_eq!(
            parse_path("r/a/blobs/uploads/123"),
            Some(("r/a", Op::Upload("123")))
        );
        assert_eq!(parse_path("r/a/b/tags/list"), Some(("r/a/b", Op::Tags)));
        assert_eq!(
            parse_path(&format!("r/x/uploads/blobs/{d}")),
            Some(("r/x/uploads", Op::Blob(d)))
        );
        assert_eq!(
            parse_path(&format!("r/a/referrers/{d}")),
            Some(("r/a", Op::Referrers(d)))
        );
        assert_eq!(parse_path("_catalog"), None);
        assert_eq!(parse_path("r/a/other/x"), None);
    }
}
