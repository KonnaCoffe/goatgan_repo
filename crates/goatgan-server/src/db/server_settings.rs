//! The `server_settings` table: console changes that win over the configuration file.

use super::sql::q;
use super::{now_unix, Db};

impl Db {
    pub async fn server_setting(&self, key: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(String,)> = q(r#"SELECT value FROM server_settings WHERE "key"=?"#)
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.0))
    }

    /// `None` removes the row, so the file's value applies again.
    pub async fn set_server_setting(
        &self,
        key: &str,
        value: Option<&str>,
        by: &str,
    ) -> anyhow::Result<()> {
        match value {
            Some(v) => {
                q(self.dialect().upsert(
                    "server_settings",
                    &[
                        (r#""key""#, "?"),
                        ("value", "?"),
                        ("updated_at", "?"),
                        ("updated_by", "?"),
                    ],
                    &[r#""key""#],
                    &[("value", None), ("updated_at", None), ("updated_by", None)],
                ))
                .bind(key)
                .bind(v)
                .bind(now_unix())
                .bind(by)
                .execute(&self.pool)
                .await?;
            }
            None => {
                q(r#"DELETE FROM server_settings WHERE "key"=?"#)
                    .bind(key)
                    .execute(&self.pool)
                    .await?;
            }
        }
        Ok(())
    }
}

impl Db {
    /// Versions of the migrations applied to this database (`0001_init.sql` is 1).
    pub async fn applied_migrations(&self) -> anyhow::Result<Vec<i64>> {
        let rows: Vec<(i64,)> =
            q("SELECT version FROM _sqlx_migrations WHERE success = 1 ORDER BY version")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }
}
