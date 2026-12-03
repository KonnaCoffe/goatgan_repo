//! Reads of projects, versions and their files for browsing and search.
//! Callers pass the repositories the caller may see; nothing here checks rights.

use serde::Serialize;
// Dynamic SQL here is built from constants and `search::to_sql`, which
// binds every value as a parameter.
use sqlx::{AssertSqlSafe, FromRow};

use super::Db;
use crate::search::{self, Bind, Expr};

#[derive(Debug, Clone, FromRow)]
pub struct ProjectRow {
    pub id: i64,
    pub repo_id: i64,
    pub project_key: String,
    pub scope: String,
    pub name: String,
    pub description: String,
    pub license: String,
    pub homepage: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// Versions with files.
    pub versions: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct VersionRow {
    pub id: i64,
    pub project_id: i64,
    pub version: String,
    pub release_type: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub files: i64,
    pub size: i64,
}

#[derive(Debug, Clone, FromRow, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FileRow {
    pub path: String,
    pub size: i64,
    pub content_type: String,
    /// When it was stored (Unix seconds).
    pub stored_at: i64,
    /// The snapshot build it belongs to, as in its name (`20261202.081100-6`);
    /// absent outside timestamped snapshots. Filled in by `browse`.
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
}

/// One entry of a folder listing: a file, or a folder (`name` ends in `/`)
/// with the count and size of everything below it.
#[derive(Debug, Clone, FromRow, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TreeEntry {
    pub name: String,
    pub files: i64,
    pub size: i64,
    pub stored_at: i64,
}

/// A search hit: one version.
#[derive(Debug, Clone, FromRow)]
pub struct HitRow {
    pub repo: String,
    pub format: String,
    pub project_key: String,
    pub scope: String,
    pub name: String,
    pub description: String,
    pub license: String,
    pub version: String,
    pub release_type: String,
    pub created_at: i64,
    pub updated_at: i64,
}

const PROJECT_COLS: &str = "p.id, p.repo_id, p.project_key, p.scope, p.name, p.description, \
    p.license, p.homepage, p.created_at, p.updated_at, \
    (SELECT COUNT(*) FROM project_versions v WHERE v.project_id=p.id) AS versions";

const VERSION_COLS: &str =
    "v.id, v.project_id, v.version, v.release_type, v.created_at, v.updated_at, \
    (SELECT COUNT(*) FROM project_assets pa WHERE pa.version_id=v.id) AS files, \
    (SELECT COALESCE(SUM(a.size),0) FROM project_assets pa JOIN assets a ON a.id=pa.asset_id \
     WHERE pa.version_id=v.id) AS size";

fn escape_like(s: &str) -> String {
    let mut out = String::from("%");
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

impl Db {
    /// Projects with versions, per repository id.
    pub async fn project_counts(&self) -> anyhow::Result<std::collections::HashMap<i64, i64>> {
        let rows: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT p.repo_id, COUNT(*) FROM projects p
             WHERE EXISTS (SELECT 1 FROM project_versions v WHERE v.project_id=p.id)
             GROUP BY p.repo_id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// A repository's projects that have versions, by key; `filter` finds
    /// text in the key, name or description. Returns the page and the total.
    pub async fn list_projects(
        &self,
        repo_id: i64,
        filter: &str,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<(Vec<ProjectRow>, i64)> {
        let like = escape_like(filter);
        let cond =
            "p.repo_id=? AND EXISTS (SELECT 1 FROM project_versions v WHERE v.project_id=p.id) \
            AND (?='' OR p.project_key LIKE ? ESCAPE '\\' OR p.name LIKE ? ESCAPE '\\' \
            OR p.description LIKE ? ESCAPE '\\')";
        let rows = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {PROJECT_COLS} FROM projects p WHERE {cond} ORDER BY p.project_key LIMIT ? OFFSET ?"
        )))
        .bind(repo_id)
        .bind(filter)
        .bind(&like)
        .bind(&like)
        .bind(&like)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        let (total,): (i64,) = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM projects p WHERE {cond}"
        )))
        .bind(repo_id)
        .bind(filter)
        .bind(&like)
        .bind(&like)
        .bind(&like)
        .fetch_one(&self.pool)
        .await?;
        Ok((rows, total))
    }

    /// A project by key, compared without case.
    pub async fn project_by_key(
        &self,
        repo_id: i64,
        key: &str,
    ) -> anyhow::Result<Option<ProjectRow>> {
        Ok(sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {PROJECT_COLS} FROM projects p WHERE p.repo_id=? AND p.project_key=?"
        )))
        .bind(repo_id)
        .bind(key)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Versions of the given projects, oldest first.
    pub async fn project_versions(&self, project_ids: &[i64]) -> anyhow::Result<Vec<VersionRow>> {
        if project_ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {VERSION_COLS} FROM project_versions v \
             WHERE v.project_id IN (SELECT value FROM json_each(?)) ORDER BY v.created_at, v.id"
        )))
        .bind(serde_json::to_string(project_ids)?)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Files of one version, or (`version` = `None`) the files about the
    /// whole project, by path.
    pub async fn project_files(
        &self,
        project_id: i64,
        version: Option<&str>,
    ) -> anyhow::Result<Vec<FileRow>> {
        Ok(sqlx::query_as(
            "SELECT a.path, a.size, a.content_type, a.cached_at AS stored_at
             FROM project_assets pa JOIN assets a ON a.id=pa.asset_id
             LEFT JOIN project_versions v ON v.id=pa.version_id
             WHERE pa.project_id=? AND ((? IS NULL AND pa.version_id IS NULL) OR v.version=?)
             ORDER BY a.path",
        )
        .bind(project_id)
        .bind(version)
        .bind(version)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The entries directly below `folder` (`""` or ending in `/`), folders
    /// first, at most `limit`.
    pub async fn tree(
        &self,
        repo_id: i64,
        folder: &str,
        limit: i64,
    ) -> anyhow::Result<Vec<TreeEntry>> {
        let upper = format!("{folder}\u{10FFFF}");
        Ok(sqlx::query_as(
            "SELECT CASE WHEN instr(rest,'/')>0 THEN substr(rest,1,instr(rest,'/')) ELSE rest END AS name,
                    COUNT(*) AS files, SUM(size) AS size, MAX(cached_at) AS stored_at
             FROM (SELECT substr(path, ?) AS rest, size, cached_at FROM assets
                   WHERE repo_id=? AND path>=? AND path<?)
             GROUP BY name
             ORDER BY (substr(name,-1)='/') DESC, name LIMIT ?",
        )
        .bind(folder.chars().count() as i64 + 1)
        .bind(repo_id)
        .bind(folder)
        .bind(&upper)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Versions matching `q` in the repositories `repo_ids`, newest change
    /// first, with the number of all matches.
    pub async fn search_versions(
        &self,
        repo_ids: &[i64],
        q: Option<&Expr>,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<(Vec<HitRow>, i64)> {
        let mut binds = vec![Bind::Text(serde_json::to_string(repo_ids)?)];
        let mut cond = "r.id IN (SELECT value FROM json_each(?))".to_string();
        if let Some(q) = q {
            cond = format!("{cond} AND {}", search::to_sql(q, &mut binds));
        }
        let from = "FROM project_versions v JOIN projects p ON p.id=v.project_id \
            JOIN repositories r ON r.id=p.repo_id";
        let list = format!(
            "SELECT r.name AS repo, r.format, p.project_key, p.scope, p.name, p.description, p.license, \
             v.version, v.release_type, v.created_at, v.updated_at {from} WHERE {cond} \
             ORDER BY v.updated_at DESC, v.id DESC LIMIT ? OFFSET ?"
        );
        let mut rows = sqlx::query_as::<_, HitRow>(AssertSqlSafe(list));
        for b in &binds {
            rows = match b {
                Bind::Text(t) => rows.bind(t.clone()),
                Bind::Int(n) => rows.bind(*n),
            };
        }
        let rows = rows.bind(limit).bind(offset).fetch_all(&self.pool).await?;
        let count = format!("SELECT COUNT(*) {from} WHERE {cond}");
        let mut total = sqlx::query_as::<_, (i64,)>(AssertSqlSafe(count));
        for b in &binds {
            total = match b {
                Bind::Text(t) => total.bind(t.clone()),
                Bind::Int(n) => total.bind(*n),
            };
        }
        let (total,) = total.fetch_one(&self.pool).await?;
        Ok((rows, total))
    }
}
