//! Read-only browsing for every user (docs/architecture.md chapter 5): the
//! `/browse/` page, its REST (`/api/browse/...`), search (`/api/search`) and
//! version badges (`/badge/...`). Nothing here changes anything.
//!
//! Lists and search show what [`visibility::listed`] allows; a repository
//! named directly is shown to whoever may read it (hidden ones too), like
//! client requests. Disabled repositories are left out of lists and refused.

mod badge;
mod markdown;
mod page;

use std::cmp::Ordering;
use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use goatgan_formats::project::{release_type, ReleaseType};
use serde::{Deserialize, Serialize};

use crate::admin_api::ApiError;
use crate::auth::{Access, Principal};
use crate::config::RepoKind;
use crate::db::{FileRow, ProjectRow, TreeEntry, VersionRow};
use crate::http::AppState;
use crate::ops;
use crate::search;
use crate::service::Repo;
use crate::visibility::{self, Visibility, DISABLED};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/browse/repos", get(list_repos))
        .route("/api/browse/repos/{repo}", get(show_repo))
        .route("/api/browse/repos/{repo}/projects", get(list_projects))
        .route("/api/browse/repos/{repo}/project", get(show_project))
        .route("/api/browse/repos/{repo}/project/files", get(project_files))
        .route("/api/browse/repos/{repo}/tree", get(tree))
        .route("/api/search", get(search_versions))
        .route("/api/search/fields", get(search_fields))
        .merge(badge::routes())
        .merge(page::routes())
}

type ApiResult = Result<Response, ApiError>;

/// The caller, if the request carries credentials (a password, a token or
/// a console session). Wrong credentials are refused, not read as anonymous.
async fn caller(st: &AppState, headers: &HeaderMap) -> Result<Option<Principal>, ApiError> {
    crate::http::principal(&st.svc, headers)
        .await
        .map_err(ApiError::from)
}

/// The repositories lists and search may show to `who`.
pub(crate) async fn listed_repos(
    st: &AppState,
    who: Option<&Principal>,
) -> anyhow::Result<Vec<std::sync::Arc<Repo>>> {
    let mut out = Vec::new();
    for r in st.svc.repos() {
        if r.active && visibility::listed(&st.svc.db, who, &r).await? {
            out.push(r);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Whether `who` may read `r`, as a client download would be allowed.
pub(crate) async fn readable(
    st: &AppState,
    who: Option<&Principal>,
    r: &Repo,
) -> anyhow::Result<bool> {
    Ok(match who {
        None => r.settings.visibility.anonymous_read(),
        Some(p) => p.can(&st.svc.db, r.id, Access::Read).await?,
    })
}

/// A repository named in the path, if the caller may read it: 401/403 when
/// it may not be read, 403 when disabled. A missing name is 404, or 401 for
/// an anonymous caller, who cannot tell it from a repository it may not read.
async fn open_repo(
    st: &AppState,
    headers: &HeaderMap,
    name: &str,
) -> Result<std::sync::Arc<Repo>, ApiError> {
    let who = caller(st, headers).await?;
    let Some(r) = st.svc.repo(name) else {
        return Err(match who {
            None => ApiError::from(crate::http::unauthorized()),
            Some(_) => ops::not_found(format!("no repository {name:?}")).into(),
        });
    };
    if !readable(st, who.as_ref(), &r).await? {
        return Err(match who {
            None => ApiError::from(crate::http::unauthorized()),
            Some(_) => ops::forbidden(format!("no read access to {name}")).into(),
        });
    }
    if !r.active {
        return Err(ops::forbidden(DISABLED).into());
    }
    Ok(r)
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BrowseRepo {
    pub name: String,
    pub format: String,
    /// `hosted`, `proxy` or `group`.
    pub kind: String,
    pub visibility: Visibility,
    /// Projects with at least one version.
    pub projects: i64,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BrowseRepoList {
    pub repos: Vec<BrowseRepo>,
    /// `server.baseUrl` when set: the address client settings name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

/// Repositories the caller may list: public ones for anonymous callers,
/// readable ones for signed-in callers. Disabled ones are left out.
#[utoipa::path(
    get, path = "/api/browse/repos", tag = "browse", security((), ("basic" = []), ("bearer" = []), ("session" = [])),
    responses((status = 200, body = BrowseRepoList)),
)]
async fn list_repos(State(st): State<AppState>, headers: HeaderMap) -> ApiResult {
    let who = caller(&st, &headers).await?;
    let counts = st.svc.db.project_counts().await?;
    let repos = listed_repos(&st, who.as_ref())
        .await?
        .into_iter()
        .map(|r| BrowseRepo {
            name: r.name.clone(),
            format: r.format.name().to_string(),
            kind: r.kind.as_str().to_string(),
            visibility: r.settings.visibility,
            projects: counts.get(&r.id).copied().unwrap_or(0),
        })
        .collect();
    Ok(Json(BrowseRepoList {
        repos,
        base_url: st.svc.endpoint.configured_base_url(),
    })
    .into_response())
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BrowseRepoDetail {
    #[serde(flatten)]
    pub summary: BrowseRepo,
    /// Where clients point, relative to the server root: `/repository/<name>/`.
    pub path: String,
    /// `settings.docker.domain`: the host that serves this Docker repository at its root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docker_domain: Option<String>,
    /// A group's members the caller may list, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    /// `settings.page` rendered to HTML (raw HTML shown as text); empty when unset.
    pub page_html: String,
    /// `server.baseUrl` when set: the address client settings name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

/// One repository and its introduction page.
#[utoipa::path(
    get, path = "/api/browse/repos/{repo}", tag = "browse", security((), ("basic" = []), ("bearer" = []), ("session" = [])),
    params(("repo" = String, Path)),
    responses(
        (status = 200, body = BrowseRepoDetail),
        (status = 403, description = "No read access, or the repository is disabled", body = crate::openapi::ApiError),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn show_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult {
    let r = open_repo(&st, &headers, &name).await?;
    let who = caller(&st, &headers).await?;
    let mut members = Vec::new();
    if let Some(g) = &r.settings.group {
        for m in &g.members {
            if let Some(mr) = st.svc.repo(m) {
                if mr.active && visibility::listed(&st.svc.db, who.as_ref(), &mr).await? {
                    members.push(m.clone());
                }
            }
        }
    }
    let counts = st.svc.db.project_counts().await?;
    let page = r.settings.page.clone();
    let page_html = if page.is_empty() {
        String::new()
    } else {
        tokio::task::spawn_blocking(move || markdown::to_html(&page))
            .await
            .map_err(anyhow::Error::from)?
    };
    Ok(Json(BrowseRepoDetail {
        summary: BrowseRepo {
            name: r.name.clone(),
            format: r.format.name().to_string(),
            kind: r.kind.as_str().to_string(),
            visibility: r.settings.visibility,
            projects: counts.get(&r.id).copied().unwrap_or(0),
        },
        path: format!("/repository/{}/", r.name),
        docker_domain: r.settings.docker.as_ref().map(|d| d.domain.clone()),
        members,
        page_html,
        base_url: st.svc.endpoint.configured_base_url(),
    })
    .into_response())
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct ListQuery {
    /// Text in the key, name or description.
    #[serde(default)]
    q: String,
    /// 1 to 200, default 50.
    limit: Option<i64>,
    #[serde(default)]
    offset: i64,
}

pub(crate) fn page_bounds(limit: Option<i64>, offset: i64) -> (i64, i64) {
    (
        limit.unwrap_or(50).clamp(1, 200),
        offset.clamp(0, 1_000_000),
    )
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSummary {
    /// `group:artifact` (maven2), `@scope/name` (npm), crate, package or image name.
    pub key: String,
    pub scope: String,
    pub name: String,
    pub description: String,
    pub license: String,
    pub homepage: String,
    /// The highest stable version (by the format's version order; the newest
    /// for Docker tags), else the highest of any kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    /// The highest pre-release above `latest`, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_pre_release: Option<String>,
    pub versions: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectList {
    pub projects: Vec<ProjectSummary>,
    /// All matches, for paging.
    pub total: i64,
}

/// Highest of `versions` (oldest first) that `keep` accepts.
fn highest<'a>(
    versions: &'a [&'a str],
    order: Option<fn(&str, &str) -> Ordering>,
    keep: impl Fn(&str) -> bool,
) -> Option<&'a str> {
    let mut it = versions.iter().copied().filter(|v| keep(v));
    match order {
        Some(c) => it.max_by(|a, b| c(a, b)),
        None => it.next_back(),
    }
}

fn summary(r: &Repo, p: ProjectRow, versions: &[&VersionRow]) -> ProjectSummary {
    let names: Vec<&str> = versions.iter().map(|v| v.version.as_str()).collect();
    let order = r.format.version_order();
    let stable = highest(&names, order, |v| release_type(v) == ReleaseType::Stable);
    let latest = stable.or_else(|| highest(&names, order, |_| true));
    let pre = highest(&names, order, |v| release_type(v) != ReleaseType::Stable).filter(|pre| {
        match (stable, order) {
            (None, _) => Some(*pre) != latest,
            (Some(s), Some(c)) => c(pre, s) == Ordering::Greater,
            // No order: the newer one.
            (Some(s), None) => {
                names.iter().position(|v| v == pre) > names.iter().position(|v| *v == s)
            }
        }
    });
    ProjectSummary {
        key: p.project_key,
        scope: p.scope,
        name: p.name,
        description: p.description,
        license: p.license,
        homepage: p.homepage,
        latest: latest.map(String::from),
        latest_pre_release: pre.map(String::from),
        versions: p.versions,
        created_at: p.created_at,
        updated_at: p.updated_at,
    }
}

/// A repository's projects by key. Groups have none of their own: their
/// members' projects are found there or by search.
#[utoipa::path(
    get, path = "/api/browse/repos/{repo}/projects", tag = "browse", security((), ("basic" = []), ("bearer" = []), ("session" = [])),
    params(("repo" = String, Path), ListQuery),
    responses(
        (status = 200, body = ProjectList),
        (status = 403, description = "No read access, or the repository is disabled", body = crate::openapi::ApiError),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn list_projects(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<ListQuery>,
) -> ApiResult {
    let r = open_repo(&st, &headers, &name).await?;
    let (limit, offset) = page_bounds(q.limit, q.offset);
    let (rows, total) = st
        .svc
        .db
        .list_projects(r.id, q.q.trim(), limit, offset)
        .await?;
    let ids: Vec<i64> = rows.iter().map(|p| p.id).collect();
    let versions = st.svc.db.project_versions(&ids).await?;
    let mut by_project: HashMap<i64, Vec<&VersionRow>> = HashMap::new();
    for v in &versions {
        by_project.entry(v.project_id).or_default().push(v);
    }
    let projects = rows
        .into_iter()
        .map(|p| {
            let vs = by_project.remove(&p.id).unwrap_or_default();
            summary(&r, p, &vs)
        })
        .collect();
    Ok(Json(ProjectList { projects, total }).into_response())
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct ProjectQuery {
    /// The project key, compared without case.
    key: String,
    /// A version; leave out for the files about the whole project (npm's package document).
    version: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct VersionView {
    pub version: String,
    /// `stable`, `snapshot`, `alpha`, `beta`, `rc` or `pre`.
    #[serde(rename = "type")]
    pub release_type: String,
    pub files: i64,
    /// Bytes in all its files.
    pub size: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDetail {
    #[serde(flatten)]
    pub summary: ProjectSummary,
    /// Highest first (newest first for Docker tags).
    pub version_list: Vec<VersionView>,
    /// Files about the whole project rather than one version.
    pub project_files: Vec<FileRow>,
}

/// Marks each file with its snapshot build ([`FileRow::build`]).
fn with_builds(r: &Repo, mut files: Vec<FileRow>) -> Vec<FileRow> {
    for f in &mut files {
        f.build = r.format.snapshot_build(&f.path).map(|b| build_id(&b.build));
    }
    files
}

/// A sortable build (`20261202.081100-0000000006`) as file names write it.
fn build_id(sortable: &str) -> String {
    match sortable.rsplit_once('-') {
        Some((stamp, n)) => {
            let n = n.trim_start_matches('0');
            format!("{stamp}-{}", if n.is_empty() { "0" } else { n })
        }
        None => sortable.to_string(),
    }
}

async fn find_project(st: &AppState, r: &Repo, key: &str) -> Result<ProjectRow, ApiError> {
    st.svc
        .db
        .project_by_key(r.id, key)
        .await?
        .filter(|p| p.versions > 0)
        .ok_or_else(|| ops::not_found(format!("no project {key:?} in {}", r.name)).into())
}

/// A project with its versions.
#[utoipa::path(
    get, path = "/api/browse/repos/{repo}/project", tag = "browse", security((), ("basic" = []), ("bearer" = []), ("session" = [])),
    params(("repo" = String, Path), ProjectQuery),
    responses(
        (status = 200, body = ProjectDetail),
        (status = 403, description = "No read access, or the repository is disabled", body = crate::openapi::ApiError),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn show_project(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<ProjectQuery>,
) -> ApiResult {
    let r = open_repo(&st, &headers, &name).await?;
    let p = find_project(&st, &r, &q.key).await?;
    let versions = st.svc.db.project_versions(&[p.id]).await?;
    let project_files = with_builds(&r, st.svc.db.project_files(p.id, None).await?);
    let refs: Vec<&VersionRow> = versions.iter().collect();
    let summary = summary(&r, p, &refs);
    let mut version_list: Vec<VersionView> = versions
        .iter()
        .map(|v| VersionView {
            version: v.version.clone(),
            release_type: v.release_type.clone(),
            files: v.files,
            size: v.size,
            created_at: v.created_at,
            updated_at: v.updated_at,
        })
        .collect();
    match r.format.version_order() {
        Some(c) => version_list.sort_by(|a, b| c(&b.version, &a.version)),
        None => version_list.reverse(),
    }
    Ok(Json(ProjectDetail {
        summary,
        version_list,
        project_files,
    })
    .into_response())
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFileList {
    pub files: Vec<FileRow>,
}

/// The files of one version (or, without `version`, of the whole project).
#[utoipa::path(
    get, path = "/api/browse/repos/{repo}/project/files", tag = "browse", security((), ("basic" = []), ("bearer" = []), ("session" = [])),
    params(("repo" = String, Path), ProjectQuery),
    responses(
        (status = 200, body = ProjectFileList),
        (status = 403, description = "No read access, or the repository is disabled", body = crate::openapi::ApiError),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn project_files(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<ProjectQuery>,
) -> ApiResult {
    let r = open_repo(&st, &headers, &name).await?;
    let p = find_project(&st, &r, &q.key).await?;
    let files = with_builds(
        &r,
        st.svc.db.project_files(p.id, q.version.as_deref()).await?,
    );
    if files.is_empty() && q.version.is_some() {
        return Err(ops::not_found("no such version").into());
    }
    Ok(Json(ProjectFileList { files }).into_response())
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct TreeQuery {
    /// A folder: empty for the top, else ending in `/`.
    #[serde(default)]
    path: String,
}

/// Entries listed per folder at most.
const TREE_LIMIT: i64 = 1000;

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BrowseTree {
    pub path: String,
    /// Folders (names ending in `/`) first, then files.
    pub entries: Vec<TreeEntry>,
    /// More than the 1000 entries shown.
    pub truncated: bool,
}

/// The stored files and folders directly in one folder. Proxies show what
/// they have cached; groups hold no files.
#[utoipa::path(
    get, path = "/api/browse/repos/{repo}/tree", tag = "browse", security((), ("basic" = []), ("bearer" = []), ("session" = [])),
    params(("repo" = String, Path), TreeQuery),
    responses(
        (status = 200, body = BrowseTree),
        (status = 400, response = crate::openapi::BadRequest),
        (status = 403, description = "No read access, or the repository is disabled", body = crate::openapi::ApiError),
        (status = 404, response = crate::openapi::NotFound),
    ),
)]
async fn tree(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<TreeQuery>,
) -> ApiResult {
    let r = open_repo(&st, &headers, &name).await?;
    if !(q.path.is_empty() || q.path.ends_with('/')) || q.path.starts_with('/') {
        return Err(ops::bad("path is empty or a folder ending in /").into());
    }
    let mut entries = if r.kind == RepoKind::Group {
        Vec::new()
    } else {
        st.svc.db.tree(r.id, &q.path, TREE_LIMIT + 1).await?
    };
    let truncated = entries.len() as i64 > TREE_LIMIT;
    entries.truncate(TREE_LIMIT as usize);
    Ok(Json(BrowseTree {
        path: q.path,
        entries,
        truncated,
    })
    .into_response())
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct SearchQuery {
    /// A query in the search language (`GET /api/search/fields` lists the fields).
    #[serde(default)]
    query: String,
    /// Plain text in a project's key, name or description; used when `query` is empty.
    #[serde(default)]
    text: String,
    /// 1 to 200, default 50.
    limit: Option<i64>,
    #[serde(default)]
    offset: i64,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub repo: String,
    pub format: String,
    pub key: String,
    pub scope: String,
    pub name: String,
    pub description: String,
    pub license: String,
    pub version: String,
    #[serde(rename = "type")]
    pub release_type: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SearchResults {
    pub results: Vec<SearchHit>,
    /// All matches, for paging.
    pub total: i64,
    /// The query as run (`text` shown in the language).
    pub query: String,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct SearchError {
    pub error: String,
    /// Character offsets of the part of the query at fault.
    pub start: usize,
    pub end: usize,
}

/// Versions in the repositories the caller may list, newest change first.
#[utoipa::path(
    get, path = "/api/search", tag = "browse", security((), ("basic" = []), ("bearer" = []), ("session" = [])),
    params(SearchQuery),
    responses(
        (status = 200, body = SearchResults),
        (status = 400, description = "The query does not parse", body = SearchError),
    ),
)]
async fn search_versions(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SearchQuery>,
) -> ApiResult {
    let who = caller(&st, &headers).await?;
    let (limit, offset) = page_bounds(q.limit, q.offset);
    Ok(
        match search(&st, who.as_ref(), &q.query, &q.text, limit, offset).await? {
            Ok(found) => Json(found).into_response(),
            Err(e) => (axum::http::StatusCode::BAD_REQUEST, Json(e)).into_response(),
        },
    )
}

/// Versions in the repositories `who` may list, newest change first: `query`
/// in the search language, or else plain `text`. A query that does not parse
/// is the inner error.
pub(crate) async fn search(
    st: &AppState,
    who: Option<&Principal>,
    query: &str,
    text: &str,
    limit: i64,
    offset: i64,
) -> anyhow::Result<Result<SearchResults, SearchError>> {
    let (expr, shown) = if !query.trim().is_empty() {
        match search::parse(query) {
            Ok(e) => (e, query.to_string()),
            Err(e) => {
                return Ok(Err(SearchError {
                    error: e.error,
                    start: e.start,
                    end: e.end,
                }))
            }
        }
    } else if !text.trim().is_empty() {
        let t = text.trim().to_string();
        (Some(search::Expr::Text(t.clone())), t)
    } else {
        (None, String::new())
    };
    let ids: Vec<i64> = listed_repos(st, who)
        .await?
        .into_iter()
        .filter(|r| r.kind != RepoKind::Group)
        .map(|r| r.id)
        .collect();
    let (rows, total) = st
        .svc
        .db
        .search_versions(&ids, expr.as_ref(), limit, offset)
        .await?;
    let results = rows
        .into_iter()
        .map(|h| SearchHit {
            repo: h.repo,
            format: h.format,
            key: h.project_key,
            scope: h.scope,
            name: h.name,
            description: h.description,
            license: h.license,
            version: h.version,
            release_type: h.release_type,
            created_at: h.created_at,
            updated_at: h.updated_at,
        })
        .collect();
    Ok(Ok(SearchResults {
        results,
        total,
        query: shown,
    }))
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct SearchField {
    pub name: String,
    pub aliases: Vec<String>,
    /// Takes `>`, `>=`, `<`, `<=` (dates).
    pub orderable: bool,
}

/// The fields of the search language.
#[utoipa::path(
    get, path = "/api/search/fields", tag = "browse", security(()),
    responses((status = 200, body = Vec<SearchField>)),
)]
async fn search_fields() -> Response {
    let fields: Vec<SearchField> = search::FIELDS
        .iter()
        .map(|(f, names)| SearchField {
            name: names[0].to_string(),
            aliases: names[1..].iter().map(|s| s.to_string()).collect(),
            orderable: f.orderable(),
        })
        .collect();
    Json(fields).into_response()
}
