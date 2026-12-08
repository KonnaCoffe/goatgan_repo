//! Reads of projects, versions and their files for browsing and search.
//! Callers pass the repositories the caller may see; nothing here checks rights.

use serde::Serialize;

use super::sql::{from_row, like_escape, q, Arg, Dialect, FromRow, Row};
use super::{Db, IN_CHUNK};
use crate::search::{self, Expr};

#[derive(Debug, Clone)]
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
from_row!(ProjectRow {
    id,
    repo_id,
    project_key,
    scope,
    name,
    description,
    license,
    homepage,
    created_at,
    updated_at,
    versions
});

#[derive(Debug, Clone)]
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
from_row!(VersionRow {
    id,
    project_id,
    version,
    release_type,
    created_at,
    updated_at,
    files,
    size
});

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FileRow {
    pub path: String,
    pub size: i64,
    pub content_type: String,
    /// When it was stored (Unix seconds).
    pub stored_at: i64,
    /// The snapshot build it belongs to, as in its name (`20261202.081100-6`);
    /// absent outside timestamped snapshots. Filled in by `browse`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
}
impl FromRow for FileRow {
    fn from_row(r: &Row) -> anyhow::Result<Self> {
        Ok(FileRow {
            path: r.get("path")?,
            size: r.get("size")?,
            content_type: r.get("content_type")?,
            stored_at: r.get("stored_at")?,
            build: None,
        })
    }
}

/// One entry of a folder listing: a file, or a folder (`name` ends in `/`)
/// with the count and size of everything below it.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TreeEntry {
    pub name: String,
    pub files: i64,
    pub size: i64,
    pub stored_at: i64,
}
from_row!(TreeEntry {
    name,
    files,
    size,
    stored_at
});

/// A search hit: one version.
#[derive(Debug, Clone)]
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
from_row!(HitRow {
    repo,
    format,
    project_key,
    scope,
    name,
    description,
    license,
    version,
    release_type,
    created_at,
    updated_at
});

const PROJECT_COLS: &str = "p.id, p.repo_id, p.project_key, p.scope, p.name, p.description, \
    p.license, p.homepage, p.created_at, p.updated_at, \
    (SELECT COUNT(*) FROM project_versions v WHERE v.project_id=p.id) AS versions";

fn version_cols(d: Dialect) -> String {
    format!(
        "v.id, v.project_id, v.version, v.release_type, v.created_at, v.updated_at, \
         (SELECT COUNT(*) FROM project_assets pa WHERE pa.version_id=v.id) AS files, \
         (SELECT {} FROM project_assets pa JOIN assets a ON a.id=pa.asset_id \
          WHERE pa.version_id=v.id) AS size",
        d.int("COALESCE(SUM(a.size),0)")
    )
}

/// `col IN (…)` for many values, split so no list is too long.
fn in_lists(col: &str, ids: &[i64], args: &mut Vec<Arg>) -> String {
    if ids.is_empty() {
        return "1=0".into();
    }
    let parts: Vec<String> = ids
        .chunks(IN_CHUNK)
        .map(|c| {
            args.extend(c.iter().map(|&id| Arg::I64(id)));
            format!("{col} IN {}", Dialect::in_list(c.len()))
        })
        .collect();
    format!("({})", parts.join(" OR "))
}

impl Db {
    /// Projects with versions, per repository id.
    pub async fn project_counts(&self) -> anyhow::Result<std::collections::HashMap<i64, i64>> {
        let rows: Vec<(i64, i64)> = q("SELECT p.repo_id, COUNT(*) FROM projects p
             WHERE EXISTS (SELECT 1 FROM project_versions v WHERE v.project_id=p.id)
             GROUP BY p.repo_id")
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
        let d = self.dialect();
        let mut cond = String::from(
            "p.repo_id=? AND EXISTS (SELECT 1 FROM project_versions v WHERE v.project_id=p.id)",
        );
        let mut args = vec![Arg::I64(repo_id)];
        if !filter.is_empty() {
            let like = format!("%{}%", like_escape(filter));
            cond.push_str(&format!(
                " AND ({} OR {} OR {})",
                d.ilike("p.project_key"),
                d.ilike("p.name"),
                d.ilike("p.description")
            ));
            args.extend(std::iter::repeat_n(Arg::Str(like), 3));
        }
        let rows = q(format!(
            "SELECT {PROJECT_COLS} FROM projects p WHERE {cond} ORDER BY p.project_key"
        ))
        .bind_all(args.clone())
        .page(limit, offset)
        .fetch_all(&self.pool)
        .await?;
        let (total,): (i64,) = q(format!("SELECT COUNT(*) FROM projects p WHERE {cond}"))
            .bind_all(args)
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
        q(format!(
            "SELECT {PROJECT_COLS} FROM projects p WHERE p.repo_id=? AND {}",
            self.dialect().ci_key_eq("p.project_key")
        ))
        .bind(repo_id)
        .bind(key)
        .fetch_optional(&self.pool)
        .await
    }

    /// Versions of the given projects, oldest first.
    pub async fn project_versions(&self, project_ids: &[i64]) -> anyhow::Result<Vec<VersionRow>> {
        if project_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut args = Vec::new();
        let cond = in_lists("v.project_id", project_ids, &mut args);
        q(format!(
            "SELECT {} FROM project_versions v WHERE {cond} ORDER BY v.created_at, v.id",
            version_cols(self.dialect())
        ))
        .bind_all(args)
        .fetch_all(&self.pool)
        .await
    }

    /// Files of one version, or (`version` = `None`) the files about the
    /// whole project, by path.
    pub async fn project_files(
        &self,
        project_id: i64,
        version: Option<&str>,
    ) -> anyhow::Result<Vec<FileRow>> {
        let which = match version {
            None => "pa.version_id IS NULL",
            Some(_) => "v.version=?",
        };
        let mut query = q(format!(
            "SELECT a.path, a.size, a.content_type, a.cached_at AS stored_at
             FROM project_assets pa JOIN assets a ON a.id=pa.asset_id
             LEFT JOIN project_versions v ON v.id=pa.version_id
             WHERE pa.project_id=? AND {which}
             ORDER BY a.path"
        ))
        .bind(project_id);
        if let Some(v) = version {
            query = query.bind(v);
        }
        query.fetch_all(&self.pool).await
    }

    /// The entries directly below `folder` (`""` or ending in `/`), folders
    /// first, at most `limit`.
    pub async fn tree(
        &self,
        repo_id: i64,
        folder: &str,
        limit: i64,
    ) -> anyhow::Result<Vec<TreeEntry>> {
        let d = self.dialect();
        let slash = d.position("rest", "'/'");
        let sql = format!(
            "SELECT name, COUNT(*) AS files, {size} AS size, MAX(cached_at) AS stored_at
             FROM (SELECT CASE WHEN {slash}>0 THEN {first} ELSE rest END AS name, size, cached_at
                   FROM (SELECT {rest} AS rest, size, cached_at FROM assets
                         WHERE repo_id=? AND path>=? AND path<?) x) y
             GROUP BY name
             ORDER BY CASE WHEN {last}='/' THEN 0 ELSE 1 END, name",
            size = d.int("SUM(size)"),
            first = d.left("rest", &slash),
            rest = d.substr_from("path", "?"),
            last = d.last_char("name"),
        );
        q(sql)
            .bind(folder.chars().count() as i64 + 1)
            .bind(repo_id)
            .bind(folder)
            .bind(super::upper_bound(folder))
            .limit(limit)
            .fetch_all(&self.pool)
            .await
    }

    /// Versions matching `q` in the repositories `repo_ids`, newest change
    /// first, with the number of all matches.
    pub async fn search_versions(
        &self,
        repo_ids: &[i64],
        query: Option<&Expr>,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<(Vec<HitRow>, i64)> {
        let d = self.dialect();
        let mut args = Vec::new();
        let mut cond = in_lists("r.id", repo_ids, &mut args);
        if let Some(e) = query {
            cond = format!("{cond} AND {}", search::to_sql(e, d, &mut args));
        }
        let from = "FROM project_versions v JOIN projects p ON p.id=v.project_id \
            JOIN repositories r ON r.id=p.repo_id";
        let rows = q(format!(
            "SELECT r.name AS repo, r.format, p.project_key, p.scope, p.name, p.description, p.license, \
             v.version, v.release_type, v.created_at, v.updated_at {from} WHERE {cond} \
             ORDER BY v.updated_at DESC, v.id DESC"
        ))
        .bind_all(args.clone())
        .page(limit, offset)
        .fetch_all(&self.pool)
        .await?;
        let (total,): (i64,) = q(format!("SELECT COUNT(*) {from} WHERE {cond}"))
            .bind_all(args)
            .fetch_one(&self.pool)
            .await?;
        Ok((rows, total))
    }
}
