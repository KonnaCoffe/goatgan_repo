//! Users, per-repository grants and API tokens.
//!
//! Token values exist only in the result of [`create_token`]; events and audit
//! records name the token, never its value.

use serde::Deserialize;
use serde_json::json;

use super::{account, authority, bad, conflict, forbidden, not_found, publish_user, OpResult};
use crate::auth::{self, Access, Principal};
use crate::console::views;
use crate::db::{now_unix, User};
use crate::events::{Revoked, Topic};
use crate::permissions::{self, Role};
use crate::service::Service;

/// `^[A-Za-z0-9_][A-Za-z0-9_.@-]{0,63}$`.
pub fn valid_username(n: &str) -> bool {
    let mut chars = n.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && n.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'))
}

fn check_role(role: &str) -> OpResult<()> {
    if Role::parse(role).is_some() {
        Ok(())
    } else {
        let roles = Role::ALL.map(Role::name).join(", ");
        Err(bad(format!("role must be one of {roles}")))
    }
}

/// The trimmed name of a user being created.
pub(super) fn username(n: &str) -> OpResult<String> {
    let n = n.trim();
    if !valid_username(n) {
        return Err(bad(
            "invalid user name (letters, digits, '_', '.', '@', '-'; at most 64)",
        ));
    }
    Ok(n.to_string())
}

pub async fn user(svc: &Service, username: &str) -> OpResult<User> {
    svc.db
        .user_by_name(username)
        .await?
        .ok_or_else(|| not_found(format!("no user {username:?}")))
}

pub(super) async fn hash(password: String) -> OpResult<String> {
    // Argon2 is deliberately slow; keep it off the async workers.
    Ok(
        tokio::task::spawn_blocking(move || auth::hash_password(&password))
            .await
            .map_err(anyhow::Error::from)??,
    )
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewUser {
    pub username: String,
    pub password: String,
    #[serde(default = "reader")]
    pub role: String,
    #[serde(default, rename = "displayName")]
    pub display_name: String,
    #[serde(default)]
    pub email: String,
}

fn reader() -> String {
    "reader".into()
}

pub async fn create_user(svc: &Service, who: &Principal, n: NewUser) -> OpResult<()> {
    let username = username(&n.username)?;
    account::check_password(svc, &n.password)?;
    check_role(&n.role)?;
    authority::manages(who, &n.role)?;
    authority::reaches_account(svc, who, &n.role, None).await?;
    let profile = account::new_profile(&n.display_name, &n.email)?;
    if svc.db.user_by_name(&username).await?.is_some() {
        return Err(conflict(format!("user {username:?} already exists")));
    }
    let h = hash(n.password).await?;
    let created = svc
        .db
        .create_account(&username, &h, &n.role, &profile)
        .await?;
    if created.is_none() {
        return Err(conflict("the user name or email address is already taken"));
    }
    svc.audit(
        &who.username,
        "user.create",
        &format!("{username}: {}", n.role),
    )
    .await;
    publish_user(svc, &username).await;
    Ok(())
}

#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UserChange {
    pub role: Option<String>,
    pub password: Option<String>,
    /// `""` clears it.
    #[serde(rename = "displayName")]
    pub display_name: Option<String>,
    /// `""` clears it.
    pub email: Option<String>,
}

/// Changes a role, password and account details. Nobody can take the admin
/// role from themselves, and the last admin stays an admin. A role or password
/// change closes the user's console connections; a password change also ends
/// their console sessions and open reset links. What the caller may change is
/// up to [`authority`]; a password login may always set its own password and
/// account details, and a token may not set its owner's. Every part is checked
/// before any is written.
pub async fn update_user(
    svc: &Service,
    who: &Principal,
    username: &str,
    c: UserChange,
) -> OpResult<()> {
    let u = user(svc, username).await?;
    let own = u.id == who.user_id;
    let own_details = c.password.is_some() || c.display_name.is_some() || c.email.is_some();
    if own && own_details && who.scopes.is_some() {
        return Err(forbidden(account::NOT_WITH_A_TOKEN));
    }
    let self_service = own && who.scopes.is_none() && own_details && c.role.is_none();
    if !self_service {
        authority::manages(who, &u.role)?;
    }
    if let Some(p) = &c.password {
        account::check_password(svc, p)?;
    }
    let role = c.role.filter(|r| *r != u.role);
    if let Some(r) = &role {
        check_role(r)?;
        if u.role == "admin" {
            if u.id == who.user_id {
                return Err(forbidden("you cannot remove your own admin role"));
            }
            if svc.db.count_admins().await? <= 1 {
                return Err(conflict("cannot demote the last admin"));
            }
        }
    }
    if let Some(r) = &role {
        authority::manages(who, r)?;
    }
    // Whoever sets the address receives the reset mails, so setting it hands
    // out the account just as setting the password does.
    if role.is_some() || c.password.is_some() || c.email.is_some() {
        let after = role.as_deref().unwrap_or(&u.role);
        authority::reaches_account(svc, who, after, Some(&u)).await?;
    }
    let change = account::ProfileChange {
        display_name: c.display_name,
        email: c.email,
    };
    let profile = account::plan_profile(svc, u.id, change).await?;
    account::apply_profile(svc, &who.username, username, profile).await?;
    if let Some(p) = c.password {
        account::change_password(svc, &who.username, u.id, username, p).await?;
    }
    if let Some(r) = role {
        svc.db.set_user_role(u.id, &r).await?;
        svc.events.revoke(Revoked::User(u.id));
        svc.audit(&who.username, "user.role", &format!("{username}: {r}"))
            .await;
    }
    publish_user(svc, username).await;
    Ok(())
}

/// Deletes a user with their tokens and grants and closes their connections.
pub async fn delete_user(svc: &Service, who: &Principal, username: &str) -> OpResult<()> {
    let u = user(svc, username).await?;
    if u.id == who.user_id {
        return Err(forbidden("you cannot delete your own account"));
    }
    authority::manages(who, &u.role)?;
    if u.role == "admin" && svc.db.count_admins().await? <= 1 {
        return Err(conflict("cannot delete the last admin"));
    }
    let tokens = svc.db.user_tokens(u.id).await?;
    svc.db.delete_user(u.id).await?;
    svc.events.revoke(Revoked::User(u.id));
    svc.audit(&who.username, "user.delete", username).await;
    svc.events.publish(
        Topic::Users,
        json!({ "op": "delete", "username": username }),
    );
    for t in tokens {
        svc.events
            .publish(Topic::Tokens, json!({ "op": "delete", "id": t.id }));
    }
    Ok(())
}

pub async fn set_perm(
    svc: &Service,
    who: &Principal,
    username: &str,
    repo: &str,
    perm: &str,
) -> OpResult<()> {
    let level = Access::parse(perm).ok_or_else(|| bad("perm must be read, write or admin"))?;
    let u = user(svc, username).await?;
    let r = super::repos::get(svc, repo)?;
    authority::manages(who, &u.role)?;
    authority::reaches(who, &authority::grant_reach(r.id, level))?;
    svc.db.set_permission(u.id, r.id, perm).await?;
    svc.audit(
        &who.username,
        "perm.set",
        &format!("{username} / {repo}: {perm}"),
    )
    .await;
    publish_user(svc, username).await;
    Ok(())
}

/// Removes a grant; the user falls back to what their role allows.
pub async fn revoke_perm(
    svc: &Service,
    who: &Principal,
    username: &str,
    repo: &str,
) -> OpResult<()> {
    let u = user(svc, username).await?;
    let r = super::repos::get(svc, repo)?;
    authority::manages(who, &u.role)?;
    // Without the grant the role's default applies again, which may be wider.
    let default = match Role::parse(&u.role) {
        Some(Role::Reader | Role::UserManager) | None => Access::Read,
        Some(_) => Access::Write,
    };
    authority::reaches(who, &authority::grant_reach(r.id, default))?;
    if !svc.db.delete_permission(u.id, r.id).await? {
        return Err(not_found(format!("{username} has no grant on {repo}")));
    }
    svc.audit(
        &who.username,
        "perm.revoke",
        &format!("{username} / {repo}"),
    )
    .await;
    publish_user(svc, username).await;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewToken {
    pub username: String,
    pub name: String,
    #[serde(default = "default_scopes")]
    pub scopes: Vec<String>,
    pub expires_in_days: Option<i64>,
    /// Keep the value sealed so an administrator can read it again.
    #[serde(default)]
    pub keep: bool,
}

pub fn default_scopes() -> Vec<String> {
    vec!["read".into(), "write".into()]
}

pub struct CreatedToken {
    pub id: i64,
    pub token: String,
    pub scopes: String,
    pub expires_at: Option<i64>,
}

/// Creates a token. Its scopes are a ceiling: what it can do is the
/// intersection of the scopes and the owner's rights. Names need not be
/// unique; the id identifies a token. A caller
/// that is itself a token cannot ask for more than it holds.
pub async fn create_token(svc: &Service, who: &Principal, n: NewToken) -> OpResult<CreatedToken> {
    let scopes = permissions::parse_requested(&n.scopes, |name| svc.repo(name).map(|r| r.id))
        .map_err(bad)?;
    if !scopes.iter().all(|s| who.holds(*s)) {
        return Err(forbidden("a token cannot create a token with wider scopes"));
    }
    let name = n.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(bad("name is required (at most 100 characters)"));
    }
    let days = n.expires_in_days.unwrap_or(0);
    if !(0..=36_500).contains(&days) {
        return Err(bad("expiresInDays must be between 0 and 36500"));
    }
    let u = user(svc, &n.username).await?;
    authority::issues_token(who, &u, &scopes)?;
    let expires_at = (days > 0).then(|| now_unix() + days * 86_400);
    let token = auth::new_token();
    let hash = auth::hash_token(&token);
    let secret = if n.keep {
        let site = svc
            .site()
            .ok_or_else(|| anyhow::anyhow!("no data folder to keep the token key in"))?;
        Some(svc.vault.seal(&site.data_dir, &token, &hash)?)
    } else {
        None
    };
    let stored = permissions::store(&scopes);
    let id = svc
        .db
        .create_token(u.id, &hash, name, &stored, expires_at, secret.as_deref())
        .await?;
    svc.audit(
        &who.username,
        "token.create",
        &format!("{} / {name}", u.username),
    )
    .await;
    if let Some(t) = svc.db.token(id).await? {
        svc.events.publish(
            Topic::Tokens,
            json!({ "op": "upsert", "token": views::token_view(&t, &views::repo_names(svc)) }),
        );
    }
    Ok(CreatedToken {
        id,
        token,
        scopes: permissions::display(&stored, &views::repo_names(svc)).join(","),
        expires_at,
    })
}

/// The value of a token created with `keep`. Only a password sign-in reads one
/// (a token never reads another token), after the password is given again;
/// wrong passwords count against the client like failed logins.
pub async fn reveal_token(
    svc: &Service,
    who: &Principal,
    id: i64,
    password: &str,
    client: &str,
) -> OpResult<String> {
    if who.scopes.is_some() {
        return Err(forbidden(
            "a token value is shown only to a password sign-in",
        ));
    }
    let t = svc
        .db
        .token(id)
        .await?
        .ok_or_else(|| not_found(format!("no token {id}")))?;
    authority::manages_tokens_of(who, &user(svc, &t.username).await?)?;
    match auth::password_login(&svc.db, &svc.logins, client, &who.username, password).await? {
        Ok(_) => {}
        Err(auth::Denied::Invalid) => return Err(forbidden("the password is wrong")),
        Err(auth::Denied::Throttled(wait)) => {
            return Err(forbidden(format!(
                "too many failed attempts, try again in {} s",
                wait.as_secs().max(1)
            )))
        }
    }
    let (hash, sealed) = svc
        .db
        .token_secret(id)
        .await?
        .ok_or_else(|| not_found("this token's value was not kept"))?;
    let site = svc
        .site()
        .ok_or_else(|| anyhow::anyhow!("no data folder"))?;
    let token = svc.vault.open(&site.data_dir, &sealed, &hash)?;
    svc.audit(
        &who.username,
        "token.reveal",
        &format!("{} / {}", t.username, t.name),
    )
    .await;
    Ok(token)
}

/// Deletes a token; console connections made with it close at once.
/// `owner` (REST path) must match when given.
pub async fn revoke_token(
    svc: &Service,
    who: &Principal,
    id: i64,
    owner: Option<&str>,
) -> OpResult<()> {
    let t = svc
        .db
        .token(id)
        .await?
        .filter(|t| owner.is_none_or(|o| o == t.username))
        .ok_or_else(|| not_found(format!("no token {id}")))?;
    authority::manages_tokens_of(who, &user(svc, &t.username).await?)?;
    if !svc.db.delete_token(id).await? {
        return Err(not_found(format!("no token {id}")));
    }
    svc.events.revoke(Revoked::Token(id));
    svc.audit(
        &who.username,
        "token.revoke",
        &format!("{} / {}", t.username, t.name),
    )
    .await;
    svc.events
        .publish(Topic::Tokens, json!({ "op": "delete", "id": id }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usernames() {
        for ok in ["admin", "ci_bot", "a.b@corp-1", "_x"] {
            assert!(valid_username(ok), "{ok}");
        }
        for bad in ["", "-x", ".x", "a b", "a/b", &"x".repeat(65)] {
            assert!(!valid_username(bad), "{bad}");
        }
    }
}
