//! SQLite metadata: repositories, assets → blobs, negative cache, users, tokens.

use std::path::Path;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{FromRow, SqlitePool};

mod account;
pub use account::Profile;
mod cargo;
mod migrate;
pub use cargo::CrateOwner;
mod oci;
mod project_reads;
mod projects;
pub use project_reads::{FileRow, HitRow, ProjectRow, TreeEntry, VersionRow};
mod repo_active;
mod server_settings;
pub use oci::Referrer;

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[derive(Clone)]
pub struct Db {
    pool: SqlitePool,
}

#[derive(Debug, Clone, FromRow)]
pub struct RepoRow {
    pub id: i64,
    pub name: String,
    pub format: String,
    pub kind: String,
    pub storage: String,
    pub config_json: String,
    pub created_at: i64,
    pub active: bool,
}

#[derive(Debug, Clone, FromRow)]
pub struct Asset {
    pub id: i64,
    pub repo_id: i64,
    pub path: String,
    pub blob_sha256: String,
    pub kind: String,
    pub content_type: String,
    pub size: i64,
    pub origin: String,
    pub cached_at: i64,
    pub expires_at: Option<i64>,
    pub upstream_etag: String,
    pub upstream_last_modified: String,
}

impl Asset {
    pub fn expired(&self, now: i64) -> bool {
        self.expires_at.is_some_and(|e| e <= now)
    }
}

/// Fields of an asset to insert or replace.
pub struct NewAsset<'a> {
    pub repo_id: i64,
    pub path: &'a str,
    pub blob_sha256: &'a str,
    pub kind: &'a str,
    pub content_type: &'a str,
    pub size: i64,
    pub origin: &'a str,
    pub expires_at: Option<i64>,
    pub etag: &'a str,
    pub last_modified: &'a str,
}

#[derive(Debug, Clone, FromRow)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub role: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct TokenOwner {
    pub id: i64,
    pub token_id: i64,
    pub username: String,
    pub role: String,
    pub scopes: String,
    pub expires_at: Option<i64>,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, FromRow, serde::Serialize)]
pub struct AuditEntry {
    pub id: i64,
    pub at: i64,
    pub username: String,
    pub action: String,
    pub target: String,
}

/// Which audit entries to list. Every part left empty matches everything.
#[derive(Debug, Clone, Default)]
pub struct AuditFilter {
    /// Exact user name.
    pub user: Option<String>,
    /// `action` prefixes; an entry matches any of them.
    pub actions: Vec<String>,
    /// Text inside `target`, ignoring ASCII case.
    pub target: Option<String>,
    /// Unix seconds: `at >= since`.
    pub since: Option<i64>,
    /// Unix seconds: `at < until`.
    pub until: Option<i64>,
}

/// Escapes `\`, `%` and `_` for a `LIKE … ESCAPE '\'` pattern.
fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[derive(Debug, Clone, FromRow)]
pub struct UserRow {
    pub id: i64,
    pub username: String,
    pub role: String,
    pub created_at: i64,
    pub display_name: String,
    pub email: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct PermRow {
    pub user_id: i64,
    pub repo: String,
    pub perm: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct TokenRow {
    pub id: i64,
    pub user_id: i64,
    pub username: String,
    pub name: String,
    pub scopes: String,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub last_used_at: Option<i64>,
    /// The value is kept sealed and can be read again (`tokens.reveal`).
    pub kept: bool,
}

macro_rules! token_row {
    () => {
        "SELECT t.id, t.user_id, u.username, t.name, t.scopes, t.created_at, t.expires_at, t.last_used_at,
                t.secret IS NOT NULL AS kept
         FROM api_tokens t JOIN users u ON u.id = t.user_id"
    };
}

/// Stored files and remembered 404s of one repository.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct CacheStats {
    pub assets: i64,
    pub bytes: i64,
    pub negative: i64,
}

macro_rules! asset_cols {
    () => {
        "id, repo_id, path, blob_sha256, kind, content_type, size, origin, cached_at, expires_at, upstream_etag, upstream_last_modified"
    };
}

impl Db {
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        let opts = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts)
            .await?;
        migrate::run(&pool).await?;
        Ok(Self { pool })
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    /// A transaction that reads, then writes. `BEGIN IMMEDIATE` takes the
    /// write lock up front, so it waits (busy timeout) for other writers. A
    /// deferred one would fail with `SQLITE_BUSY_SNAPSHOT` (517) when another
    /// connection committed between its first read and its first write.
    async fn write_tx(&self) -> anyhow::Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
        Ok(self.pool.begin_with("BEGIN IMMEDIATE").await?)
    }

    // ---- repositories ----

    pub async fn create_repo(
        &self,
        name: &str,
        format: &str,
        kind: &str,
        storage: &str,
        config_json: &str,
    ) -> anyhow::Result<(i64, i64)> {
        let now = now_unix();
        let res = sqlx::query("INSERT INTO repositories(name, format, kind, storage, config_json, created_at, updated_at) VALUES (?,?,?,?,?,?,?)")
            .bind(name)
            .bind(format)
            .bind(kind)
            .bind(storage)
            .bind(config_json)
            .bind(now)
            .bind(now)
            .execute(&self.pool)
            .await?;
        let id = res.last_insert_rowid();
        // Empty, so already fully indexed (see `index_new_repos`).
        self.mark_indexed(id).await?;
        Ok((id, now))
    }

    pub async fn update_repo_config(&self, id: i64, config_json: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE repositories SET config_json=?, updated_at=? WHERE id=?")
            .bind(config_json)
            .bind(now_unix())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deletes a repository with its assets, negative cache and grants, and
    /// releases its blob references. Returns blobs of its storage nothing
    /// references any more.
    pub async fn delete_repo(&self, id: i64) -> anyhow::Result<Vec<String>> {
        let mut tx = self.write_tx().await?;
        let (storage,): (String,) = sqlx::query_as("SELECT storage FROM repositories WHERE id=?")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let refs: Vec<(String, i64)> = sqlx::query_as(
            "SELECT blob_sha256, COUNT(*) FROM assets WHERE repo_id=? GROUP BY blob_sha256",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM repositories WHERE id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let mut orphans = Vec::new();
        for (sha, n) in refs {
            sqlx::query("UPDATE blobs SET ref_count=ref_count-? WHERE storage=? AND sha256=?")
                .bind(n)
                .bind(&storage)
                .bind(&sha)
                .execute(&mut *tx)
                .await?;
            let gone =
                sqlx::query("DELETE FROM blobs WHERE storage=? AND sha256=? AND ref_count<=0")
                    .bind(&storage)
                    .bind(&sha)
                    .execute(&mut *tx)
                    .await?;
            if gone.rows_affected() > 0 {
                orphans.push(sha);
            }
        }
        tx.commit().await?;
        Ok(orphans)
    }

    /// Users holding a grant on a repository.
    pub async fn users_with_grant(&self, repo_id: i64) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT u.username FROM repo_permissions p JOIN users u ON u.id = p.user_id WHERE p.repo_id=?",
        )
        .bind(repo_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }

    pub async fn list_repos(&self) -> anyhow::Result<Vec<RepoRow>> {
        Ok(sqlx::query_as(
            "SELECT id, name, format, kind, storage, config_json, created_at, active FROM repositories ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    // ---- assets ----

    pub async fn get_asset(&self, repo_id: i64, path: &str) -> anyhow::Result<Option<Asset>> {
        Ok(sqlx::query_as(concat!(
            "SELECT ",
            asset_cols!(),
            " FROM assets WHERE repo_id=? AND path=?"
        ))
        .bind(repo_id)
        .bind(path)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn list_assets(&self, repo_id: i64, prefix: &str) -> anyhow::Result<Vec<Asset>> {
        // Range scan instead of LIKE so '%' and '_' in paths are literal.
        let upper = format!("{prefix}\u{10FFFF}");
        Ok(sqlx::query_as(concat!(
            "SELECT ",
            asset_cols!(),
            " FROM assets WHERE repo_id=? AND path>=? AND path<? ORDER BY path"
        ))
        .bind(repo_id)
        .bind(prefix)
        .bind(upper)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn count_assets(&self, repo_id: i64, prefix: &str) -> anyhow::Result<i64> {
        let upper = format!("{prefix}\u{10FFFF}");
        let (n,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM assets WHERE repo_id=? AND path>=? AND path<?")
                .bind(repo_id)
                .bind(prefix)
                .bind(upper)
                .fetch_one(&self.pool)
                .await?;
        Ok(n)
    }

    pub async fn cache_stats(&self, repo_id: i64) -> anyhow::Result<CacheStats> {
        let (assets, bytes): (i64, i64) =
            sqlx::query_as("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM assets WHERE repo_id=?")
                .bind(repo_id)
                .fetch_one(&self.pool)
                .await?;
        let (negative,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM negative_cache WHERE repo_id=? AND until>?")
                .bind(repo_id)
                .bind(now_unix())
                .fetch_one(&self.pool)
                .await?;
        Ok(CacheStats {
            assets,
            bytes,
            negative,
        })
    }

    /// Inserts or replaces an asset and keeps blob reference counts. Returns
    /// the sha256 of a blob that is no longer referenced (the caller deletes it).
    pub async fn upsert_asset(&self, a: &NewAsset<'_>) -> anyhow::Result<Option<String>> {
        let mut tx = self.write_tx().await?;
        let now = now_unix();
        let old: Option<(String,)> =
            sqlx::query_as("SELECT blob_sha256 FROM assets WHERE repo_id=? AND path=?")
                .bind(a.repo_id)
                .bind(a.path)
                .fetch_optional(&mut *tx)
                .await?;
        let old = old.map(|o| o.0);
        if old.as_deref() != Some(a.blob_sha256) {
            sqlx::query(
                "INSERT INTO blobs(storage, sha256, size, created_at, ref_count)
                 VALUES ((SELECT storage FROM repositories WHERE id=?),?,?,?,1)
                 ON CONFLICT(storage, sha256) DO UPDATE SET ref_count=ref_count+1",
            )
            .bind(a.repo_id)
            .bind(a.blob_sha256)
            .bind(a.size)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO assets(repo_id, path, blob_sha256, kind, content_type, size, origin, cached_at, expires_at,
                                upstream_etag, upstream_last_modified, last_accessed_at)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT(repo_id, path) DO UPDATE SET blob_sha256=excluded.blob_sha256, kind=excluded.kind,
               content_type=excluded.content_type, size=excluded.size, origin=excluded.origin,
               cached_at=excluded.cached_at, expires_at=excluded.expires_at, upstream_etag=excluded.upstream_etag,
               upstream_last_modified=excluded.upstream_last_modified, last_accessed_at=excluded.last_accessed_at",
        )
        .bind(a.repo_id)
        .bind(a.path)
        .bind(a.blob_sha256)
        .bind(a.kind)
        .bind(a.content_type)
        .bind(a.size)
        .bind(a.origin)
        .bind(now)
        .bind(a.expires_at)
        .bind(a.etag)
        .bind(a.last_modified)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let orphan = match old {
            Some(sha) if sha != a.blob_sha256 => dec_ref(&mut tx, a.repo_id, &sha).await?,
            _ => None,
        };
        tx.commit().await?;
        Ok(orphan)
    }

    /// Marks up to `limit` assets under `prefix` (ids above `after`) as
    /// expired at `now`. Returns how many and the highest id touched.
    pub async fn expire_assets(
        &self,
        repo_id: i64,
        prefix: &str,
        after: i64,
        limit: i64,
        now: i64,
    ) -> anyhow::Result<(u64, Option<i64>)> {
        let upper = format!("{prefix}\u{10FFFF}");
        let ids: Vec<(i64,)> = sqlx::query_as(
            "SELECT id FROM assets WHERE repo_id=? AND path>=? AND path<? AND id>? ORDER BY id LIMIT ?",
        )
        .bind(repo_id)
        .bind(prefix)
        .bind(&upper)
        .bind(after)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let (Some(first), Some(last)) = (ids.first(), ids.last()) else {
            return Ok((0, None));
        };
        let res = sqlx::query(
            "UPDATE assets SET expires_at=? WHERE repo_id=? AND path>=? AND path<? AND id>=? AND id<=?",
        )
        .bind(now)
        .bind(repo_id)
        .bind(prefix)
        .bind(&upper)
        .bind(first.0)
        .bind(last.0)
        .execute(&self.pool)
        .await?;
        Ok((res.rows_affected(), Some(last.0)))
    }

    /// Extends freshness after a 304 revalidation.
    pub async fn touch_asset(&self, id: i64, expires_at: Option<i64>) -> anyhow::Result<()> {
        let now = now_unix();
        sqlx::query("UPDATE assets SET expires_at=?, cached_at=?, last_accessed_at=? WHERE id=?")
            .bind(expires_at)
            .bind(now)
            .bind(now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deletes an asset. `Ok(None)` = not found; `Ok(Some(orphan))` = deleted.
    pub async fn delete_asset(
        &self,
        repo_id: i64,
        path: &str,
    ) -> anyhow::Result<Option<Option<String>>> {
        let mut tx = self.write_tx().await?;
        let sha: Option<(String,)> =
            sqlx::query_as("SELECT blob_sha256 FROM assets WHERE repo_id=? AND path=?")
                .bind(repo_id)
                .bind(path)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((sha,)) = sha else { return Ok(None) };
        let link = projects::link_of(&mut tx, repo_id, path).await?;
        sqlx::query("DELETE FROM assets WHERE repo_id=? AND path=?")
            .bind(repo_id)
            .bind(path)
            .execute(&mut *tx)
            .await?;
        if let Some(l) = link {
            projects::prune(&mut tx, l).await?;
        }
        let orphan = dec_ref(&mut tx, repo_id, &sha).await?;
        tx.commit().await?;
        Ok(Some(orphan))
    }

    // ---- negative cache ----

    pub async fn put_negative(&self, repo_id: i64, path: &str, until: i64) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO negative_cache(repo_id, path, until) VALUES (?,?,?) ON CONFLICT(repo_id, path) DO UPDATE SET until=excluded.until")
            .bind(repo_id)
            .bind(path)
            .bind(until)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Forgets every remembered 404 of a repository. Returns how many were live.
    pub async fn clear_negative(&self, repo_id: i64) -> anyhow::Result<u64> {
        let (live,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM negative_cache WHERE repo_id=? AND until>?")
                .bind(repo_id)
                .bind(now_unix())
                .fetch_one(&self.pool)
                .await?;
        sqlx::query("DELETE FROM negative_cache WHERE repo_id=?")
            .bind(repo_id)
            .execute(&self.pool)
            .await?;
        Ok(live as u64)
    }

    pub async fn is_negative(&self, repo_id: i64, path: &str, now: i64) -> anyhow::Result<bool> {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT until FROM negative_cache WHERE repo_id=? AND path=?")
                .bind(repo_id)
                .bind(path)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.is_some_and(|(until,)| until > now))
    }

    // ---- users and tokens ----

    pub async fn count_users(&self) -> anyhow::Result<i64> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
            .fetch_one(&self.pool)
            .await?;
        Ok(n)
    }

    pub async fn create_user(
        &self,
        username: &str,
        password_hash: &str,
        role: &str,
    ) -> anyhow::Result<i64> {
        let res = sqlx::query(
            "INSERT INTO users(username, password_hash, role, created_at) VALUES (?,?,?,?)",
        )
        .bind(username)
        .bind(password_hash)
        .bind(role)
        .bind(now_unix())
        .execute(&self.pool)
        .await?;
        Ok(res.last_insert_rowid())
    }

    pub async fn user_by_name(&self, username: &str) -> anyhow::Result<Option<User>> {
        Ok(
            sqlx::query_as("SELECT id, username, password_hash, role FROM users WHERE username=?")
                .bind(username)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn create_token(
        &self,
        user_id: i64,
        token_hash: &str,
        name: &str,
        scopes: &str,
        expires_at: Option<i64>,
        secret: Option<&str>,
    ) -> anyhow::Result<i64> {
        let res = sqlx::query("INSERT INTO api_tokens(user_id, token_hash, name, scopes, expires_at, created_at, secret) VALUES (?,?,?,?,?,?,?)")
            .bind(user_id)
            .bind(token_hash)
            .bind(name)
            .bind(scopes)
            .bind(expires_at)
            .bind(now_unix())
            .bind(secret)
            .execute(&self.pool)
            .await?;
        Ok(res.last_insert_rowid())
    }

    pub async fn token(&self, id: i64) -> anyhow::Result<Option<TokenRow>> {
        Ok(sqlx::query_as(concat!(token_row!(), " WHERE t.id=?"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn user_tokens(&self, user_id: i64) -> anyhow::Result<Vec<TokenRow>> {
        Ok(
            sqlx::query_as(concat!(token_row!(), " WHERE t.user_id=? ORDER BY t.id"))
                .bind(user_id)
                .fetch_all(&self.pool)
                .await?,
        )
    }

    /// A token's hash and kept (sealed) value, if it has one.
    pub async fn token_secret(&self, id: i64) -> anyhow::Result<Option<(String, String)>> {
        Ok(sqlx::query_as(
            "SELECT token_hash, secret FROM api_tokens WHERE id=? AND secret IS NOT NULL",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Deletes a token. Returns whether it existed.
    pub async fn delete_token(&self, id: i64) -> anyhow::Result<bool> {
        let res = sqlx::query("DELETE FROM api_tokens WHERE id=?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn touch_token(&self, id: i64, at: i64) -> anyhow::Result<()> {
        sqlx::query("UPDATE api_tokens SET last_used_at=? WHERE id=?")
            .bind(at)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_user_role(&self, id: i64, role: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE users SET role=? WHERE id=?")
            .bind(role)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deletes a user; tokens and grants go with it (foreign keys).
    pub async fn delete_user(&self, id: i64) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM users WHERE id=?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn count_admins(&self) -> anyhow::Result<i64> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users WHERE role='admin'")
            .fetch_one(&self.pool)
            .await?;
        Ok(n)
    }

    pub async fn set_permission(
        &self,
        user_id: i64,
        repo_id: i64,
        perm: &str,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO repo_permissions(user_id, repo_id, perm) VALUES (?,?,?)
             ON CONFLICT(user_id, repo_id) DO UPDATE SET perm=excluded.perm",
        )
        .bind(user_id)
        .bind(repo_id)
        .bind(perm)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Removes a grant. Returns whether there was one.
    pub async fn delete_permission(&self, user_id: i64, repo_id: i64) -> anyhow::Result<bool> {
        let res = sqlx::query("DELETE FROM repo_permissions WHERE user_id=? AND repo_id=?")
            .bind(user_id)
            .bind(repo_id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn token_owner(&self, token_hash: &str) -> anyhow::Result<Option<TokenOwner>> {
        Ok(sqlx::query_as(
            "SELECT u.id, t.id AS token_id, u.username, u.role, t.scopes, t.expires_at, t.last_used_at
             FROM api_tokens t JOIN users u ON u.id = t.user_id WHERE t.token_hash=?",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn repo_permission(
        &self,
        user_id: i64,
        repo_id: i64,
    ) -> anyhow::Result<Option<String>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT perm FROM repo_permissions WHERE user_id=? AND repo_id=?")
                .bind(user_id)
                .bind(repo_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|r| r.0))
    }

    pub async fn list_users(&self) -> anyhow::Result<Vec<UserRow>> {
        Ok(sqlx::query_as(
            "SELECT id, username, role, created_at, display_name, email FROM users \
                 ORDER BY username",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn list_permissions(&self) -> anyhow::Result<Vec<PermRow>> {
        Ok(sqlx::query_as(
            "SELECT p.user_id, r.name AS repo, p.perm FROM repo_permissions p
             JOIN repositories r ON r.id = p.repo_id ORDER BY r.name",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn list_tokens(&self) -> anyhow::Result<Vec<TokenRow>> {
        Ok(
            sqlx::query_as(concat!(token_row!(), " ORDER BY u.username, t.id"))
                .fetch_all(&self.pool)
                .await?,
        )
    }

    pub async fn audit(
        &self,
        username: &str,
        action: &str,
        target: &str,
    ) -> anyhow::Result<AuditEntry> {
        let at = now_unix();
        let res =
            sqlx::query("INSERT INTO audit_log(at, username, action, target) VALUES (?,?,?,?)")
                .bind(at)
                .bind(username)
                .bind(action)
                .bind(target)
                .execute(&self.pool)
                .await?;
        Ok(AuditEntry {
            id: res.last_insert_rowid(),
            at,
            username: username.into(),
            action: action.into(),
            target: target.into(),
        })
    }

    /// Up to `limit` audit entries older than `before` (all when `None`)
    /// that pass `filter`, newest first.
    pub async fn audit_page(
        &self,
        limit: i64,
        before: Option<i64>,
        filter: &AuditFilter,
    ) -> anyhow::Result<Vec<AuditEntry>> {
        let mut q = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT id, at, username, action, target FROM audit_log WHERE id < ",
        );
        q.push_bind(before.unwrap_or(i64::MAX));
        if let Some(user) = &filter.user {
            q.push(" AND username = ").push_bind(user.clone());
        }
        if !filter.actions.is_empty() {
            q.push(" AND (");
            for (i, prefix) in filter.actions.iter().enumerate() {
                if i > 0 {
                    q.push(" OR ");
                }
                q.push("action LIKE ")
                    .push_bind(format!("{}%", like_escape(prefix)))
                    .push(" ESCAPE '\\'");
            }
            q.push(")");
        }
        if let Some(target) = &filter.target {
            // SQLite's LIKE ignores ASCII case.
            q.push(" AND target LIKE ")
                .push_bind(format!("%{}%", like_escape(target)))
                .push(" ESCAPE '\\'");
        }
        if let Some(since) = filter.since {
            q.push(" AND at >= ").push_bind(since);
        }
        if let Some(until) = filter.until {
            q.push(" AND at < ").push_bind(until);
        }
        q.push(" ORDER BY id DESC LIMIT ").push_bind(limit);
        Ok(q.build_query_as().fetch_all(&self.pool).await?)
    }

    /// The newest `limit` audit entries, oldest first.
    pub async fn recent_audit(&self, limit: i64) -> anyhow::Result<Vec<AuditEntry>> {
        let mut v: Vec<AuditEntry> = sqlx::query_as(
            "SELECT id, at, username, action, target FROM audit_log ORDER BY id DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        v.reverse();
        Ok(v)
    }
}

/// Drops one reference to `sha` in the storage of repository `repo_id`.
async fn dec_ref(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    repo_id: i64,
    sha: &str,
) -> anyhow::Result<Option<String>> {
    let (storage,): (String,) = sqlx::query_as("SELECT storage FROM repositories WHERE id=?")
        .bind(repo_id)
        .fetch_one(&mut **tx)
        .await?;
    sqlx::query("UPDATE blobs SET ref_count=ref_count-1 WHERE storage=? AND sha256=?")
        .bind(&storage)
        .bind(sha)
        .execute(&mut **tx)
        .await?;
    let (rc,): (i64,) = sqlx::query_as("SELECT ref_count FROM blobs WHERE storage=? AND sha256=?")
        .bind(&storage)
        .bind(sha)
        .fetch_one(&mut **tx)
        .await?;
    if rc <= 0 {
        sqlx::query("DELETE FROM blobs WHERE storage=? AND sha256=?")
            .bind(&storage)
            .bind(sha)
            .execute(&mut **tx)
            .await?;
        return Ok(Some(sha.to_string()));
    }
    Ok(None)
}

/// A live console session and its user (the role is read fresh every time,
/// so a demotion applies to the next request).
#[derive(Debug, Clone, FromRow)]
pub struct SessionUser {
    pub session_id: i64,
    pub user_id: i64,
    pub username: String,
    pub role: String,
}

// ---- console sessions ----
impl Db {
    /// Stores a session (by the hash of its cookie value) and drops expired ones.
    pub async fn create_session(
        &self,
        id_hash: &str,
        user_id: i64,
        expires_at: i64,
    ) -> anyhow::Result<()> {
        let now = now_unix();
        sqlx::query("DELETE FROM console_sessions WHERE expires_at <= ?")
            .bind(now)
            .execute(&self.pool)
            .await?;
        sqlx::query(
            "INSERT INTO console_sessions (id_hash, user_id, created_at, expires_at) VALUES (?, ?, ?, ?)",
        )
        .bind(id_hash)
        .bind(user_id)
        .bind(now)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn session_user(&self, id_hash: &str) -> anyhow::Result<Option<SessionUser>> {
        Ok(sqlx::query_as(
            "SELECT s.id AS session_id, u.id AS user_id, u.username, u.role
             FROM console_sessions s JOIN users u ON u.id = s.user_id
             WHERE s.id_hash=? AND s.expires_at > ?",
        )
        .bind(id_hash)
        .bind(now_unix())
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Deletes one session; returns its id if it existed.
    pub async fn delete_session(&self, id_hash: &str) -> anyhow::Result<Option<i64>> {
        let row: Option<(i64,)> =
            sqlx::query_as("DELETE FROM console_sessions WHERE id_hash=? RETURNING id")
                .bind(id_hash)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|r| r.0))
    }
}

/// The columns cleanup policies decide on.
#[derive(Debug, Clone, FromRow)]
pub struct CleanupRow {
    pub id: i64,
    pub path: String,
    pub blob_sha256: String,
    pub size: i64,
    pub last_accessed_at: i64,
}

macro_rules! cleanup_cols {
    () => {
        "id, path, blob_sha256, size, last_accessed_at"
    };
}

/// A blob whose `ref_count` disagrees with the assets pointing at it.
#[derive(Debug, Clone, FromRow)]
pub struct RefMismatch {
    pub sha256: String,
    pub size: i64,
    pub ref_count: i64,
    pub actual: i64,
}

/// Files and bytes per repository (`assets`), for metrics.
#[derive(Debug, Clone, FromRow)]
pub struct RepoUsage {
    pub repo_id: i64,
    pub assets: i64,
    pub bytes: i64,
}

// ---- cleanup, GC and metrics ----
impl Db {
    /// Writes collected download times in one transaction. A time never moves
    /// backwards (a fresher upload or fetch may have set it meanwhile).
    pub async fn mark_accessed(
        &self,
        times: &std::collections::HashMap<i64, i64>,
    ) -> anyhow::Result<()> {
        if times.is_empty() {
            return Ok(());
        }
        let mut tx = self.write_tx().await?;
        for (id, at) in times {
            sqlx::query("UPDATE assets SET last_accessed_at=? WHERE id=? AND last_accessed_at<?")
                .bind(at)
                .bind(id)
                .bind(at)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Assets with id above `after`, in id order.
    pub async fn assets_page(
        &self,
        repo_id: i64,
        after: i64,
        limit: i64,
    ) -> anyhow::Result<Vec<CleanupRow>> {
        Ok(sqlx::query_as(concat!(
            "SELECT ",
            cleanup_cols!(),
            " FROM assets WHERE repo_id=? AND id>? ORDER BY id LIMIT ?"
        ))
        .bind(repo_id)
        .bind(after)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Assets last used before `cutoff`, with id above `after`, in id order.
    pub async fn unused_assets(
        &self,
        repo_id: i64,
        cutoff: i64,
        after: i64,
        limit: i64,
    ) -> anyhow::Result<Vec<CleanupRow>> {
        Ok(sqlx::query_as(concat!(
            "SELECT ",
            cleanup_cols!(),
            " FROM assets WHERE repo_id=? AND last_accessed_at<? AND id>? ORDER BY id LIMIT ?"
        ))
        .bind(repo_id)
        .bind(cutoff)
        .bind(after)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Assets least recently used first, after the `(last_accessed_at, id)` cursor.
    pub async fn assets_by_access(
        &self,
        repo_id: i64,
        after: (i64, i64),
        limit: i64,
    ) -> anyhow::Result<Vec<CleanupRow>> {
        Ok(sqlx::query_as(concat!(
            "SELECT ",
            cleanup_cols!(),
            " FROM assets WHERE repo_id=? AND (last_accessed_at>? OR (last_accessed_at=? AND id>?))
              ORDER BY last_accessed_at, id LIMIT ?"
        ))
        .bind(repo_id)
        .bind(after.0)
        .bind(after.0)
        .bind(after.1)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn cleanup_row(
        &self,
        repo_id: i64,
        path: &str,
    ) -> anyhow::Result<Option<CleanupRow>> {
        Ok(sqlx::query_as(concat!(
            "SELECT ",
            cleanup_cols!(),
            " FROM assets WHERE repo_id=? AND path=?"
        ))
        .bind(repo_id)
        .bind(path)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Deletes an asset only if it still holds `sha256` and, when given, was
    /// last used before `used_before`. `Ok(None)` = left alone (changed, used
    /// or gone); `Ok(Some(orphan))` = deleted.
    pub async fn delete_asset_if(
        &self,
        repo_id: i64,
        path: &str,
        sha256: &str,
        used_before: Option<i64>,
    ) -> anyhow::Result<Option<Option<String>>> {
        let mut tx = self.write_tx().await?;
        let row: Option<(String, i64)> = sqlx::query_as(
            "SELECT blob_sha256, last_accessed_at FROM assets WHERE repo_id=? AND path=?",
        )
        .bind(repo_id)
        .bind(path)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((sha, used)) = row else {
            return Ok(None);
        };
        if sha != sha256 || used_before.is_some_and(|b| used >= b) {
            return Ok(None);
        }
        let link = projects::link_of(&mut tx, repo_id, path).await?;
        sqlx::query("DELETE FROM assets WHERE repo_id=? AND path=?")
            .bind(repo_id)
            .bind(path)
            .execute(&mut *tx)
            .await?;
        if let Some(l) = link {
            projects::prune(&mut tx, l).await?;
        }
        let orphan = dec_ref(&mut tx, repo_id, &sha).await?;
        tx.commit().await?;
        Ok(Some(orphan))
    }

    /// Up to `limit` known blob ids of `storage` in `(after, upto]` (open ends when `None`), ascending.
    pub async fn blob_ids(
        &self,
        storage: &str,
        after: Option<&str>,
        upto: Option<&str>,
        limit: i64,
    ) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT sha256 FROM blobs WHERE storage=? AND sha256>? AND (? IS NULL OR sha256<=?)
             ORDER BY sha256 LIMIT ?",
        )
        .bind(storage)
        .bind(after.unwrap_or(""))
        .bind(upto)
        .bind(upto)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }

    pub async fn blob_known(&self, storage: &str, sha256: &str) -> anyhow::Result<bool> {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM blobs WHERE storage=? AND sha256=?")
                .bind(storage)
                .bind(sha256)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.is_some())
    }

    /// Blobs of `storage` whose reference count is wrong or that nothing refers to.
    pub async fn blob_ref_mismatches(&self, storage: &str) -> anyhow::Result<Vec<RefMismatch>> {
        Ok(sqlx::query_as(
            "SELECT b.sha256, b.size, b.ref_count, COUNT(a.id) AS actual FROM blobs b
             LEFT JOIN (assets a JOIN repositories r ON r.id = a.repo_id AND r.storage = ?)
               ON a.blob_sha256 = b.sha256
             WHERE b.storage = ?
             GROUP BY b.sha256 HAVING b.ref_count != COUNT(a.id) OR COUNT(a.id) = 0",
        )
        .bind(storage)
        .bind(storage)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Recounts one blob's references. Returns its size if nothing refers to
    /// it any more (the row is then gone and the caller deletes the content).
    pub async fn recount_blob(&self, storage: &str, sha256: &str) -> anyhow::Result<Option<i64>> {
        let mut tx = self.write_tx().await?;
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM assets a JOIN repositories r ON r.id = a.repo_id
             WHERE a.blob_sha256=? AND r.storage=?",
        )
        .bind(sha256)
        .bind(storage)
        .fetch_one(&mut *tx)
        .await?;
        let size: Option<(i64,)> =
            sqlx::query_as("SELECT size FROM blobs WHERE storage=? AND sha256=?")
                .bind(storage)
                .bind(sha256)
                .fetch_optional(&mut *tx)
                .await?;
        let gone = if n == 0 {
            sqlx::query("DELETE FROM blobs WHERE storage=? AND sha256=?")
                .bind(storage)
                .bind(sha256)
                .execute(&mut *tx)
                .await?;
            size.map(|s| s.0)
        } else {
            sqlx::query("UPDATE blobs SET ref_count=? WHERE storage=? AND sha256=?")
                .bind(n)
                .bind(storage)
                .bind(sha256)
                .execute(&mut *tx)
                .await?;
            None
        };
        tx.commit().await?;
        Ok(gone)
    }

    /// Distinct stored contents of `storage`: count and bytes.
    pub async fn blob_totals(&self, storage: &str) -> anyhow::Result<(i64, i64)> {
        Ok(
            sqlx::query_as("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM blobs WHERE storage=?")
                .bind(storage)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Distinct stored contents per storage: name, count and bytes. Storages
    /// without content are absent.
    pub async fn blob_totals_by_storage(&self) -> anyhow::Result<Vec<(String, i64, i64)>> {
        Ok(sqlx::query_as(
            "SELECT storage, COUNT(*), COALESCE(SUM(size), 0) FROM blobs GROUP BY storage",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Storage names repositories use, for the check against the configuration.
    pub async fn repo_storages(&self) -> anyhow::Result<Vec<(String, String)>> {
        Ok(
            sqlx::query_as("SELECT name, storage FROM repositories ORDER BY name")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    pub async fn repo_usage(&self) -> anyhow::Result<Vec<RepoUsage>> {
        Ok(sqlx::query_as(
            "SELECT repo_id, COUNT(*) AS assets, COALESCE(SUM(size), 0) AS bytes FROM assets GROUP BY repo_id",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The latest time each target was audited with `action`.
    pub async fn last_audit(&self, action: &str) -> anyhow::Result<Vec<(String, i64)>> {
        Ok(
            sqlx::query_as("SELECT target, MAX(at) FROM audit_log WHERE action=? GROUP BY target")
                .bind(action)
                .fetch_all(&self.pool)
                .await?,
        )
    }

    /// Up to `limit` `repository/path` names of the assets holding a blob.
    pub async fn blob_assets(
        &self,
        storage: &str,
        sha256: &str,
        limit: i64,
    ) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT r.name || '/' || a.path FROM assets a JOIN repositories r ON r.id = a.repo_id
             WHERE a.blob_sha256=? AND r.storage=? ORDER BY r.name, a.path LIMIT ?",
        )
        .bind(sha256)
        .bind(storage)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }
}
