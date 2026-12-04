//! Projects and versions: links from stored files, kept as
//! files come and go. Reads for browsing and search are in `project_reads`.

use std::cmp::Ordering;

use goatgan_formats::project::{self, Indexed};

use super::backend::Tx;
use super::sql::{from_row, q};
use super::{now_unix, Db};

/// Where a file was linked before it went, so emptied rows can go too.
#[derive(Debug, Clone, Copy)]
pub(super) struct Link {
    project_id: i64,
    version_id: Option<i64>,
}
from_row!(Link { project_id, version_id });

impl Db {
    /// Files `path` of `repo_id` under the project (and version) `ix` names
    /// and applies what it describes. A file no longer stored is skipped:
    /// `Ok(false)`. `order` ranks versions to find the latest
    /// ([`project::latest`]), whose descriptor sets the project's fields.
    pub async fn index_asset(
        &self,
        repo_id: i64,
        path: &str,
        ix: &Indexed,
        order: Option<fn(&str, &str) -> Ordering>,
    ) -> anyhow::Result<bool> {
        let mut tx = self.write_tx().await?;
        let asset: Option<(i64,)> =
            q("SELECT id FROM assets WHERE repo_id=? AND path=?")
                .bind(repo_id)
                .bind(path)
                .fetch_optional(&mut tx)
                .await?;
        let Some((asset_id,)) = asset else {
            return Ok(false);
        };
        let old: Option<Link> =
            q("SELECT project_id, version_id FROM project_assets WHERE asset_id=?")
                .bind(asset_id)
                .fetch_optional(&mut tx)
                .await?;
        let now = now_unix();
        let d = self.dialect();
        // Keys compare without case, so the row is found the same way in
        // every database before a new one is made.
        let found: Option<(i64,)> = q(format!(
            "SELECT id FROM projects WHERE repo_id=? AND {}",
            d.ci_key_eq("project_key")
        ))
        .bind(repo_id)
        .bind(&ix.key)
        .fetch_optional(&mut tx)
        .await?;
        let project_id = match found {
            Some((id,)) => {
                q("UPDATE projects SET updated_at=? WHERE id=?")
                    .bind(now)
                    .bind(id)
                    .execute(&mut tx)
                    .await?;
                id
            }
            None => {
                q("INSERT INTO projects(repo_id, project_key, scope, name, created_at, updated_at)
                   VALUES (?,?,?,?,?,?)")
                .bind(repo_id)
                .bind(&ix.key)
                .bind(&ix.scope)
                .bind(&ix.name)
                .bind(now)
                .bind(now)
                .insert_id(&mut tx)
                .await?
            }
        };
        let version_id = match &ix.version {
            None => None,
            Some(v) => {
                q(d.upsert(
                    "project_versions",
                    &[
                        ("project_id", "?"),
                        ("version", "?"),
                        ("release_type", "?"),
                        ("created_at", "?"),
                        ("updated_at", "?"),
                    ],
                    &["project_id", "version"],
                    &[("updated_at", None)],
                ))
                .bind(project_id)
                .bind(v)
                .bind(project::release_type(v).as_str())
                .bind(now)
                .bind(now)
                .execute(&mut tx)
                .await?;
                let (id,): (i64,) =
                    q("SELECT id FROM project_versions WHERE project_id=? AND version=?")
                        .bind(project_id)
                        .bind(v)
                        .fetch_one(&mut tx)
                        .await?;
                Some(id)
            }
        };
        q(d.upsert(
            "project_assets",
            &[("asset_id", "?"), ("project_id", "?"), ("version_id", "?")],
            &["asset_id"],
            &[("project_id", None), ("version_id", None)],
        ))
        .bind(asset_id)
        .bind(project_id)
        .bind(version_id)
        .execute(&mut tx)
        .await?;
        if let Some(old) = old {
            prune(&mut tx, old).await?;
        }
        if let Some(info) = &ix.info {
            let describes_latest = match &ix.version {
                None => true,
                Some(v) => {
                    let versions: Vec<(String,)> = q(
                        "SELECT version FROM project_versions WHERE project_id=? ORDER BY created_at, id",
                    )
                    .bind(project_id)
                    .fetch_all(&mut tx)
                    .await?;
                    let versions: Vec<String> = versions.into_iter().map(|v| v.0).collect();
                    project::latest(&versions, order) == Some(v.as_str())
                }
            };
            if describes_latest {
                q("UPDATE projects SET description=?, license=?, homepage=? WHERE id=?")
                    .bind(&info.description)
                    .bind(&info.license)
                    .bind(&info.homepage)
                    .bind(project_id)
                    .execute(&mut tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Forgets a repository's projects before indexing it again.
    pub async fn clear_projects(&self, repo_id: i64) -> anyhow::Result<()> {
        let mut tx = self.write_tx().await?;
        q("DELETE FROM project_index_state WHERE repo_id=?")
            .bind(repo_id)
            .execute(&mut tx)
            .await?;
        q("DELETE FROM project_assets WHERE project_id IN (SELECT id FROM projects WHERE repo_id=?)")
            .bind(repo_id)
            .execute(&mut tx)
            .await?;
        q("DELETE FROM projects WHERE repo_id=?")
            .bind(repo_id)
            .execute(&mut tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn mark_indexed(&self, repo_id: i64) -> anyhow::Result<()> {
        q(self.dialect().upsert(
            "project_index_state",
            &[("repo_id", "?"), ("indexed_at", "?")],
            &["repo_id"],
            &[("indexed_at", None)],
        ))
        .bind(repo_id)
        .bind(now_unix())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Repositories never indexed as a whole: new ones, and those whose
    /// reindex was interrupted.
    pub async fn unindexed_repos(&self) -> anyhow::Result<Vec<i64>> {
        let rows: Vec<(i64,)> = q(
            "SELECT id FROM repositories r
             WHERE NOT EXISTS (SELECT 1 FROM project_index_state s WHERE s.repo_id=r.id)
             ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }
}

/// The link of the asset at `path`, read before it is deleted.
pub(super) async fn link_of(
    tx: &mut Tx,
    repo_id: i64,
    path: &str,
) -> anyhow::Result<Option<Link>> {
    q("SELECT pa.project_id, pa.version_id FROM project_assets pa
       JOIN assets a ON a.id=pa.asset_id WHERE a.repo_id=? AND a.path=?")
    .bind(repo_id)
    .bind(path)
    .fetch_optional(&mut *tx)
    .await
}

/// Drops the version and project of a former link once no file links to them.
pub(super) async fn prune(tx: &mut Tx, l: Link) -> anyhow::Result<()> {
    if let Some(v) = l.version_id {
        q(
            "DELETE FROM project_versions WHERE id=?
             AND NOT EXISTS (SELECT 1 FROM project_assets WHERE version_id=?)",
        )
        .bind(v)
        .bind(v)
        .execute(&mut *tx)
        .await?;
    }
    q(
        "DELETE FROM projects WHERE id=?
         AND NOT EXISTS (SELECT 1 FROM project_assets WHERE project_id=?)",
    )
    .bind(l.project_id)
    .bind(l.project_id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}
