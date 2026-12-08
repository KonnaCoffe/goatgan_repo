//! Cargo crate owners and descriptions. Crate names are
//! stored lowercase, the way the index file path spells them.

use std::collections::HashMap;

use super::sql::{from_row, q};
use super::{now_unix, Db};

#[derive(Debug, Clone)]
pub struct CrateOwner {
    pub user_id: i64,
    pub username: String,
}
from_row!(CrateOwner { user_id, username });

impl Db {
    /// The owners of a crate, by username. Empty for crates nobody owns.
    pub async fn crate_owners(&self, repo_id: i64, krate: &str) -> anyhow::Result<Vec<CrateOwner>> {
        q("SELECT o.user_id, u.username FROM cargo_crate_owners o \
             JOIN users u ON u.id = o.user_id \
             WHERE o.repo_id=? AND o.crate=? ORDER BY u.username")
        .bind(repo_id)
        .bind(krate)
        .fetch_all(&self.pool)
        .await
    }

    pub async fn add_crate_owners(
        &self,
        repo_id: i64,
        krate: &str,
        user_ids: &[i64],
    ) -> anyhow::Result<()> {
        let d = self.dialect();
        let mut tx = self.tx().await?;
        for id in user_ids {
            q(d.insert_ignore(
                "cargo_crate_owners",
                &[
                    ("repo_id", "?"),
                    ("crate", "?"),
                    ("user_id", "?"),
                    ("created_at", "?"),
                ],
                &["repo_id", "crate", "user_id"],
            ))
            .bind(repo_id)
            .bind(krate)
            .bind(id)
            .bind(now_unix())
            .execute(&mut tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn remove_crate_owners(
        &self,
        repo_id: i64,
        krate: &str,
        user_ids: &[i64],
    ) -> anyhow::Result<()> {
        let mut tx = self.tx().await?;
        for id in user_ids {
            q("DELETE FROM cargo_crate_owners WHERE repo_id=? AND crate=? AND user_id=?")
                .bind(repo_id)
                .bind(krate)
                .bind(id)
                .execute(&mut tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Remembers the description of the latest published version.
    pub async fn set_crate_description(
        &self,
        repo_id: i64,
        krate: &str,
        description: &str,
    ) -> anyhow::Result<()> {
        q(self.dialect().upsert(
            "cargo_crates",
            &[("repo_id", "?"), ("crate", "?"), ("description", "?")],
            &["repo_id", "crate"],
            &[("description", None)],
        ))
        .bind(repo_id)
        .bind(krate)
        .bind(description)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Crate (lowercase) → description, for every published crate of a repository.
    pub async fn crate_descriptions(
        &self,
        repo_id: i64,
    ) -> anyhow::Result<HashMap<String, String>> {
        let rows: Vec<(String, String)> =
            q("SELECT crate, description FROM cargo_crates WHERE repo_id=?")
                .bind(repo_id)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().collect())
    }

    /// Stored paths of a given kind (`index` for Cargo index files).
    pub async fn asset_paths_of_kind(
        &self,
        repo_id: i64,
        kind: &str,
    ) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> =
            q("SELECT path FROM assets WHERE repo_id=? AND kind=? ORDER BY path")
                .bind(repo_id)
                .bind(kind)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(|(p,)| p).collect())
    }
}
