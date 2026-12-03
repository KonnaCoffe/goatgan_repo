//! Account details, password changes and password reset links.

use sqlx::{FromRow, Sqlite, Transaction};

use super::{now_unix, Db, User};

#[derive(Debug, Clone, Default, FromRow)]
pub struct Profile {
    pub display_name: String,
    pub email: String,
}

/// `Ok(None)` where a unique index refused the row.
fn unless_taken<T>(r: Result<T, sqlx::Error>) -> anyhow::Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e)
            if e.as_database_error()
                .is_some_and(|d| d.is_unique_violation()) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

/// Everything a new password ends: console sessions and reset links.
async fn replace_password(
    tx: &mut Transaction<'_, Sqlite>,
    user_id: i64,
    hash: &str,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE users SET password_hash=? WHERE id=?")
        .bind(hash)
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM console_sessions WHERE user_id=?")
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM password_resets WHERE user_id=?")
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

impl Db {
    pub async fn profile(&self, user_id: i64) -> anyhow::Result<Option<Profile>> {
        Ok(
            sqlx::query_as("SELECT display_name, email FROM users WHERE id=?")
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// The user an address belongs to, ignoring ASCII case.
    pub async fn user_by_email(&self, email: &str) -> anyhow::Result<Option<User>> {
        Ok(sqlx::query_as(
            "SELECT id, username, password_hash, role FROM users \
             WHERE email <> '' AND email = ? COLLATE NOCASE",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Creates a user with account details. `None`: the name or address is taken.
    pub async fn create_account(
        &self,
        username: &str,
        password_hash: &str,
        role: &str,
        profile: &Profile,
    ) -> anyhow::Result<Option<i64>> {
        let res = sqlx::query(
            "INSERT INTO users(username, password_hash, role, display_name, email, created_at) \
             VALUES (?,?,?,?,?,?)",
        )
        .bind(username)
        .bind(password_hash)
        .bind(role)
        .bind(&profile.display_name)
        .bind(&profile.email)
        .bind(now_unix())
        .execute(&self.pool)
        .await;
        Ok(unless_taken(res)?.map(|r| r.last_insert_rowid()))
    }

    /// Creates an admin only while there is no user at all. One statement, so
    /// of two callers at once one creates the user and the other gets `false`.
    pub async fn create_first_admin(
        &self,
        username: &str,
        password_hash: &str,
        profile: &Profile,
    ) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "INSERT INTO users(username, password_hash, role, display_name, email, created_at) \
             SELECT ?, ?, 'admin', ?, ?, ? WHERE NOT EXISTS (SELECT 1 FROM users)",
        )
        .bind(username)
        .bind(password_hash)
        .bind(&profile.display_name)
        .bind(&profile.email)
        .bind(now_unix())
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    /// Stores account details; a new address ends the reset links sent to the
    /// old one. `false`: the address is taken.
    pub async fn set_profile(&self, user_id: i64, profile: &Profile) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "DELETE FROM password_resets WHERE user_id=? \
             AND EXISTS (SELECT 1 FROM users WHERE id=? AND email <> ?)",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(&profile.email)
        .execute(&mut *tx)
        .await?;
        let res = sqlx::query("UPDATE users SET display_name=?, email=? WHERE id=?")
            .bind(&profile.display_name)
            .bind(&profile.email)
            .bind(user_id)
            .execute(&mut *tx)
            .await;
        if unless_taken(res)?.is_none() {
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Sets a password and ends the user's sessions and reset links.
    pub async fn change_password(&self, user_id: i64, hash: &str) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        replace_password(&mut tx, user_id, hash).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Stores a reset link (by the hash of its token) and drops expired ones.
    /// `false`: the user no longer has the address the link is going to.
    pub async fn create_password_reset(
        &self,
        token_hash: &str,
        user_id: i64,
        email: &str,
        expires_at: i64,
    ) -> anyhow::Result<bool> {
        sqlx::query("DELETE FROM password_resets WHERE expires_at <= ?")
            .bind(now_unix())
            .execute(&self.pool)
            .await?;
        let res = sqlx::query(
            "INSERT INTO password_resets(token_hash, user_id, expires_at) \
             SELECT ?, id, ? FROM users WHERE id=? AND email=?",
        )
        .bind(token_hash)
        .bind(expires_at)
        .bind(user_id)
        .bind(email)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    /// Whether a reset link is there and not expired.
    pub async fn password_reset_open(&self, token_hash: &str) -> anyhow::Result<bool> {
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT user_id FROM password_resets WHERE token_hash=? AND expires_at > ?",
        )
        .bind(token_hash)
        .bind(now_unix())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.is_some())
    }

    /// Uses a reset link: takes it and sets the password in one transaction, so
    /// a link works once however many requests carry it. Returns the user, or
    /// `None` for an unknown, used or expired link.
    pub async fn use_password_reset(
        &self,
        token_hash: &str,
        password_hash: &str,
    ) -> anyhow::Result<Option<(i64, String)>> {
        let mut tx = self.pool.begin().await?;
        let row: Option<(i64,)> = sqlx::query_as(
            "DELETE FROM password_resets WHERE token_hash=? AND expires_at > ? RETURNING user_id",
        )
        .bind(token_hash)
        .bind(now_unix())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((user_id,)) = row else {
            return Ok(None);
        };
        replace_password(&mut tx, user_id, password_hash).await?;
        let (username,): (String,) = sqlx::query_as("SELECT username FROM users WHERE id=?")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some((user_id, username)))
    }

    /// Deletes every API token of a user; returns their ids.
    pub async fn delete_user_tokens(&self, user_id: i64) -> anyhow::Result<Vec<i64>> {
        let rows: Vec<(i64,)> =
            sqlx::query_as("DELETE FROM api_tokens WHERE user_id=? RETURNING id")
                .bind(user_id)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }
}
