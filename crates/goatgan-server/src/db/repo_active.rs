//! The `repositories.active` column.

use super::sql::q;
use super::{now_unix, Db};

impl Db {
    pub async fn set_repo_active(&self, id: i64, active: bool) -> anyhow::Result<()> {
        q("UPDATE repositories SET active=?, updated_at=? WHERE id=?")
            .bind(active)
            .bind(now_unix())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
