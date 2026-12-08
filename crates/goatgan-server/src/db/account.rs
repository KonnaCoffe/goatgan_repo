//! Account details, password changes and password reset links.

use super::backend::Tx;
use super::sql::{from_row, is_unique_violation, q};
use super::{now_unix, Db, User};

#[derive(Debug, Clone, Default)]
pub struct Profile {
    pub display_name: String,
    pub email: String,
}
from_row!(Profile {
    display_name,
    email
});

/// `Ok(None)` where a unique index refused the row.
fn unless_taken<T>(r: anyhow::Result<T>) -> anyhow::Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if is_unique_violation(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Everything a new password ends: console sessions and reset links.
async fn replace_password(tx: &mut Tx, user_id: i64, hash: &str) -> anyhow::Result<()> {
    q("UPDATE users SET password_hash=? WHERE id=?")
        .bind(hash)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    q("DELETE FROM console_sessions WHERE user_id=?")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    q("DELETE FROM password_resets WHERE user_id=?")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

impl Db {
    pub async fn profile(&self, user_id: i64) -> anyhow::Result<Option<Profile>> {
        q("SELECT display_name, email FROM users WHERE id=?")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
    }

    /// The user an address belongs to, ignoring ASCII case.
    pub async fn user_by_email(&self, email: &str) -> anyhow::Result<Option<User>> {
        q(format!(
            "SELECT id, username, password_hash, role FROM users WHERE email <> '' AND {}",
            self.dialect().ci_key_eq("email")
        ))
        .bind(email)
        .fetch_optional(&self.pool)
        .await
    }

    /// Creates a user with account details. `None`: the name or address is taken.
    pub async fn create_account(
        &self,
        username: &str,
        password_hash: &str,
        role: &str,
        profile: &Profile,
    ) -> anyhow::Result<Option<i64>> {
        q(
            "INSERT INTO users(username, password_hash, role, display_name, email, created_at) \
           VALUES (?,?,?,?,?,?)",
        )
        .bind(username)
        .bind(password_hash)
        .bind(role)
        .bind(&profile.display_name)
        .bind(&profile.email)
        .bind(now_unix())
        .insert_id_unless_taken(&self.pool)
        .await
    }

    /// Creates an admin only while there is no user at all. One statement, so
    /// of two callers at once one creates the user and the other gets `false`.
    pub async fn create_first_admin(
        &self,
        username: &str,
        password_hash: &str,
        profile: &Profile,
    ) -> anyhow::Result<bool> {
        let res = q(format!(
            "INSERT INTO users(username, password_hash, role, display_name, email, created_at) \
             SELECT ?, ?, 'admin', ?, ?, ?{} WHERE NOT EXISTS (SELECT 1 FROM users)",
            self.dialect().no_table()
        ))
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
        let mut tx = self.tx().await?;
        q("DELETE FROM password_resets WHERE user_id=? \
             AND EXISTS (SELECT 1 FROM users WHERE id=? AND email <> ?)")
        .bind(user_id)
        .bind(user_id)
        .bind(&profile.email)
        .execute(&mut tx)
        .await?;
        let res = q("UPDATE users SET display_name=?, email=? WHERE id=?")
            .bind(&profile.display_name)
            .bind(&profile.email)
            .bind(user_id)
            .execute(&mut tx)
            .await;
        if unless_taken(res)?.is_none() {
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Sets a password and ends the user's sessions and reset links.
    pub async fn change_password(&self, user_id: i64, hash: &str) -> anyhow::Result<()> {
        let mut tx = self.tx().await?;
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
        q("DELETE FROM password_resets WHERE expires_at <= ?")
            .bind(now_unix())
            .execute(&self.pool)
            .await?;
        let res = q(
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
        let row: Option<(i64,)> =
            q("SELECT user_id FROM password_resets WHERE token_hash=? AND expires_at > ?")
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
        let mut tx = self.write_tx().await?;
        let d = self.dialect();
        let row: Option<(i64,)> = q(format!(
            "SELECT user_id FROM {} WHERE token_hash=? AND expires_at > ?{}",
            d.locked("password_resets"),
            d.for_update()
        ))
        .bind(token_hash)
        .bind(now_unix())
        .fetch_optional(&mut tx)
        .await?;
        let Some((user_id,)) = row else {
            return Ok(None);
        };
        // Taking the row is what makes the link work once: of two requests
        // at once, one deletes it and the other finds nothing to delete.
        let taken = q("DELETE FROM password_resets WHERE token_hash=?")
            .bind(token_hash)
            .execute(&mut tx)
            .await?;
        if taken.rows_affected() == 0 {
            return Ok(None);
        }
        replace_password(&mut tx, user_id, password_hash).await?;
        let (username,): (String,) = q("SELECT username FROM users WHERE id=?")
            .bind(user_id)
            .fetch_one(&mut tx)
            .await?;
        tx.commit().await?;
        Ok(Some((user_id, username)))
    }

    /// Deletes every API token of a user; returns their ids.
    pub async fn delete_user_tokens(&self, user_id: i64) -> anyhow::Result<Vec<i64>> {
        let mut tx = self.write_tx().await?;
        let rows: Vec<(i64,)> = q("SELECT id FROM api_tokens WHERE user_id=?")
            .bind(user_id)
            .fetch_all(&mut tx)
            .await?;
        q("DELETE FROM api_tokens WHERE user_id=?")
            .bind(user_id)
            .execute(&mut tx)
            .await?;
        tx.commit().await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }
}
