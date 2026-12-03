//! The `server_settings` table: console changes that win over the configuration file.

use super::{now_unix, Db};

impl Db {
    pub async fn server_setting(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT value FROM server_settings WHERE key=?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?,
        )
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
                sqlx::query(
                    "INSERT INTO server_settings(key, value, updated_at, updated_by) VALUES (?,?,?,?) \
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value, \
                     updated_at=excluded.updated_at, updated_by=excluded.updated_by",
                )
                .bind(key)
                .bind(v)
                .bind(now_unix())
                .bind(by)
                .execute(&self.pool)
                .await?;
            }
            None => {
                sqlx::query("DELETE FROM server_settings WHERE key=?")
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
        Ok(sqlx::query_scalar(
            "SELECT version FROM _sqlx_migrations WHERE success = 1 ORDER BY version",
        )
        .fetch_all(&self.pool)
        .await?)
    }
}
