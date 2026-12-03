//! Users, passwords and scoped API tokens.
//!
//! Roles: `admin` (everything), `system_manager` (repositories and server
//! settings, read + write everywhere), `user_manager` (users and tokens),
//! `deployer` (read + write everywhere unless a per-repository grant says
//! otherwise), `reader` (read). A token carries scopes, and its effective
//! rights are the intersection of its owner's rights and its scopes (a scope
//! is a ceiling, never a grant). The vocabulary is in
//! [`crate::permissions`].

use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use base64::Engine;
use sha2::{Digest, Sha256};

use crate::db::{now_unix, Db, User};
use crate::permissions::{self, Permission, RepoAction, Role, Scope};
use crate::throttle::Limiter;

pub const TOKEN_PREFIX: &str = "goatgan_";
/// `lastUsedAt` is written at most this often (seconds) per token.
const LAST_USED_EVERY: i64 = 60;

/// A level of access to a repository's contents, as in repository grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    Read,
    Write,
    Admin,
}

impl Access {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
}

/// An authenticated principal.
#[derive(Debug, Clone)]
pub struct Principal {
    pub user_id: i64,
    pub username: String,
    pub role: String,
    /// `None` = password login (no ceiling); `Some` = token scopes.
    pub scopes: Option<Vec<Scope>>,
    /// The token that authenticated this principal, if any.
    pub token_id: Option<i64>,
    /// The console session that authenticated this principal, if any.
    pub session_id: Option<i64>,
}

impl Principal {
    /// A password login: the role is the only ceiling.
    pub fn password(user: User) -> Self {
        Self {
            user_id: user.id,
            username: user.username,
            role: user.role,
            scopes: None,
            token_id: None,
            session_id: None,
        }
    }

    /// Whether the credentials reach `wanted`, whatever the role allows.
    pub fn holds(&self, wanted: Scope) -> bool {
        self.scopes
            .as_ref()
            .is_none_or(|held| permissions::covers(held, wanted))
    }

    /// [`holds`](Self::holds) for `action` in one repository; `None` stands
    /// for every repository.
    pub fn holds_in(&self, repo_id: Option<i64>, action: RepoAction) -> bool {
        self.holds(match repo_id {
            Some(id) => Scope::Repo { id, action },
            None => action.everywhere(),
        })
    }

    /// `None` for a role this version does not know: no management rights.
    pub fn role_kind(&self) -> Option<Role> {
        Role::parse(&self.role)
    }

    /// The whole of the administrator's rights, which the console needs.
    pub fn is_admin(&self) -> bool {
        self.role_kind() == Some(Role::Admin) && self.holds(Scope::Admin)
    }

    /// Whether this principal has the management permission `p`.
    pub fn may(&self, p: Permission) -> bool {
        self.role_kind().is_some_and(|r| r.has(p)) && self.holds(Scope::Only(p))
    }

    /// Whether this principal may change the settings of a repository
    /// (`None`: of any repository, as `repo:edit` allows).
    pub fn may_edit(&self, repo_id: Option<i64>) -> bool {
        self.role_kind()
            .is_some_and(|r| r.has(Permission::RepoEdit))
            && self.holds_in(repo_id, RepoAction::Edit)
    }

    /// Whether this principal may perform `need` on repository `repo_id`.
    pub async fn can(&self, db: &Db, repo_id: i64, need: Access) -> anyhow::Result<bool> {
        let held = match need {
            Access::Read => self.holds_in(Some(repo_id), RepoAction::Read),
            Access::Write => self.holds_in(Some(repo_id), RepoAction::Write),
            Access::Admin => self.holds(Scope::Admin),
        };
        if !held {
            return Ok(false);
        }
        if matches!(self.role_kind(), Some(Role::Admin | Role::SystemManager)) {
            return Ok(true);
        }
        let granted = match db.repo_permission(self.user_id, repo_id).await? {
            Some(p) => Access::parse(&p).unwrap_or(Access::Read),
            None if self.role_kind() == Some(Role::Deployer) => Access::Write,
            None => Access::Read,
        };
        Ok(granted >= need)
    }
}

pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("system random source");
    b
}

pub fn hash_password(password: &str) -> anyhow::Result<String> {
    let hash: PasswordHash = Argon2::default()
        .hash_password_with_salt(password.as_bytes(), &random_bytes::<16>())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(hash.to_string())
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| {
        Argon2::default()
            .verify_password(password.as_bytes(), &h)
            .is_ok()
    })
}

/// Tokens are high-entropy, so a fast hash is enough to store them.
pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub fn new_token() -> String {
    format!(
        "{TOKEN_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes::<32>())
    )
}

pub fn new_password() -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes::<18>())
}

/// Why credentials were not accepted.
#[derive(Debug, PartialEq, Eq)]
pub enum Denied {
    /// Wrong, expired or malformed credentials.
    Invalid,
    /// Too many wrong passwords from this client for this user name; try
    /// again after the wait. The password was not checked.
    Throttled(std::time::Duration),
}

/// Resolves `Authorization: Basic user:secret` where secret is a password or a token,
/// or `Authorization: Bearer goatgan_...`. Wrong passwords count against
/// `client` in `limiter`, as console logins do; tokens are too long to guess.
pub async fn authenticate(
    db: &Db,
    limiter: &Limiter,
    client: &str,
    header: &str,
) -> anyhow::Result<Result<Principal, Denied>> {
    let (user, secret) = if let Some(b) = header.strip_prefix("Basic ") {
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b.trim()) else {
            return Ok(Err(Denied::Invalid));
        };
        let Ok(raw) = String::from_utf8(raw) else {
            return Ok(Err(Denied::Invalid));
        };
        let Some((u, p)) = raw.split_once(':') else {
            return Ok(Err(Denied::Invalid));
        };
        (Some(u.to_string()), p.to_string())
    } else if let Some(t) = header.strip_prefix("Bearer ") {
        (None, t.trim().to_string())
    } else {
        return Ok(Err(Denied::Invalid));
    };

    if secret.starts_with(TOKEN_PREFIX) {
        let Some(owner) = db.token_owner(&hash_token(&secret)).await? else {
            return Ok(Err(Denied::Invalid));
        };
        if owner.expires_at.is_some_and(|e| e <= now_unix()) {
            return Ok(Err(Denied::Invalid));
        }
        // With Basic, the user name must be the owner's (or empty, like npm's _authToken).
        if user
            .as_deref()
            .is_some_and(|u| !u.is_empty() && u != owner.username)
        {
            return Ok(Err(Denied::Invalid));
        }
        let now = now_unix();
        if owner
            .last_used_at
            .is_none_or(|t| now - t >= LAST_USED_EVERY)
        {
            // Best effort: a failed bookkeeping write must not fail the request.
            if let Err(e) = db.touch_token(owner.token_id, now).await {
                tracing::warn!(err = %e, "record token use");
            }
        }
        return Ok(Ok(Principal {
            user_id: owner.id,
            username: owner.username,
            role: owner.role,
            scopes: Some(permissions::parse_stored(&owner.scopes).unwrap_or_default()),
            token_id: Some(owner.token_id),
            session_id: None,
        }));
    }
    let Some(user) = user else {
        return Ok(Err(Denied::Invalid));
    };
    Ok(password_login(db, limiter, client, &user, &secret)
        .await?
        .map(Principal::password))
}

/// Checks a password with failed-attempt throttling: wrong passwords count
/// against `client` and the user name in `limiter`.
pub async fn password_login(
    db: &Db,
    limiter: &Limiter,
    client: &str,
    username: &str,
    password: &str,
) -> anyhow::Result<Result<User, Denied>> {
    if let Some(wait) = limiter.check(client, username) {
        return Ok(Err(Denied::Throttled(wait)));
    }
    let Some(u) = check_password(db, username, password).await? else {
        limiter.failure(client, username);
        tracing::info!(user = %username, client = %client, "password authentication failed");
        return Ok(Err(Denied::Invalid));
    };
    limiter.success(client, username);
    Ok(Ok(u))
}

/// Console sessions last this long (seconds) from login.
pub const SESSION_TTL: i64 = 12 * 3600;

/// A new console session id: the cookie value. Only its hash is stored.
pub fn new_session_id() -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes::<32>())
}

/// Resolves a console session cookie value. Sessions are password logins
/// without a scope ceiling, for administrators only. The role is the user's
/// current one, and a session whose user stopped being an administrator holds
/// no scope at all, so it does not carry another role's management rights.
pub async fn session_principal(db: &Db, session: &str) -> anyhow::Result<Option<Principal>> {
    Ok(db
        .session_user(&hash_token(session))
        .await?
        .map(|s| Principal {
            user_id: s.user_id,
            username: s.username,
            scopes: (Role::parse(&s.role) != Some(Role::Admin)).then(Vec::new),
            role: s.role,
            token_id: None,
            session_id: Some(s.session_id),
        }))
}

/// Checks a user's password. Unknown users cost the same Argon2
/// run as known ones, so timing does not tell which user names exist.
pub async fn check_password(
    db: &Db,
    username: &str,
    password: &str,
) -> anyhow::Result<Option<User>> {
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let user = db.user_by_name(username).await?;
    let (pw, hash) = (
        password.to_string(),
        user.as_ref().map(|u| u.password_hash.clone()),
    );
    // Argon2 is deliberately slow; keep it off the async workers.
    let ok = tokio::task::spawn_blocking(move || {
        let hash = hash.unwrap_or_else(|| {
            DUMMY
                .get_or_init(|| hash_password("goatgan-dummy-password").unwrap_or_default())
                .clone()
        });
        verify_password(&pw, &hash)
    })
    .await?;
    Ok(user.filter(|_| ok))
}

/// Creates the `admin` user while there is none. The password comes from
/// `GOATGAN_ADMIN_PASSWORD` or is generated and written to `<data>/admin.password`.
pub async fn bootstrap_admin(db: &Db, data_dir: &std::path::Path) -> anyhow::Result<()> {
    if db.count_users().await? > 0 {
        return Ok(());
    }
    let password = match std::env::var("GOATGAN_ADMIN_PASSWORD") {
        Ok(p) if !p.is_empty() => p,
        _ => {
            let p = new_password();
            let file = data_dir.join("admin.password");
            std::fs::write(&file, format!("{p}\n"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
            }
            tracing::info!(file = %file.display(), "created admin user; password written to file");
            p
        }
    };
    db.create_user("admin", &hash_password(&password)?, "admin")
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_and_tokens() {
        let h = hash_password("s3cret").unwrap();
        assert!(verify_password("s3cret", &h));
        assert!(!verify_password("nope", &h));
        let t = new_token();
        assert!(t.starts_with(TOKEN_PREFIX) && t.len() > 40);
        assert_ne!(t, new_token());
    }

    #[test]
    fn scope_is_a_ceiling() {
        let p = Principal {
            user_id: 1,
            username: "a".into(),
            role: "admin".into(),
            scopes: Some(vec![Scope::Read]),
            token_id: Some(1),
            session_id: None,
        };
        assert!(!p.is_admin());
        assert!(!p.may(Permission::UserRead));
        assert!(p.holds_in(Some(1), RepoAction::Read));
        assert!(!p.holds_in(Some(1), RepoAction::Write));
    }
}
