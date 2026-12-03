//! Account details, passwords and the first administrator, shared by the admin
//! operations ([`super::users`]) and self-service ([`crate::account`]).
//! Audit records name what changed, never an address or a password.

use serde_json::json;

use super::{bad, conflict, not_found, publish_user, users, OpResult};
use crate::db::Profile;
use crate::events::{Revoked, Topic};
use crate::service::Service;

const MAX_DISPLAY_NAME: usize = 100;
/// A leaked token must not take its owner's account over or lock them out.
pub const NOT_WITH_A_TOKEN: &str =
    "changing your account needs your password or a console session, not an API token";

/// Every path that sets a password checks it here.
pub fn check_password(svc: &Service, password: &str) -> OpResult<()> {
    svc.accounts.password_rules().check(password).map_err(bad)
}

fn display_name(s: &str) -> OpResult<String> {
    let s = s.trim();
    if s.chars().count() > MAX_DISPLAY_NAME || s.chars().any(char::is_control) {
        return Err(bad(
            "invalid display name (at most 100 characters, no control characters)",
        ));
    }
    Ok(s.to_string())
}

fn email(s: &str) -> OpResult<String> {
    let s = s.trim();
    if !s.is_empty() && s.parse::<lettre::Address>().is_err() {
        return Err(bad("invalid email address"));
    }
    Ok(s.to_string())
}

fn email_taken() -> super::OpError {
    conflict("another account has this email address")
}

pub async fn profile(svc: &Service, user_id: i64) -> OpResult<Profile> {
    svc.db
        .profile(user_id)
        .await?
        .ok_or_else(|| not_found("no such user"))
}

/// Parts left out stay; `""` clears one.
#[derive(Debug, Default)]
pub struct ProfileChange {
    pub display_name: Option<String>,
    pub email: Option<String>,
}

/// A checked change, not yet stored.
pub(super) struct PlannedProfile {
    user_id: i64,
    next: Profile,
    changed: Vec<&'static str>,
}

/// Checks a change and whether the address is free, writing nothing, so that a
/// request changing several things can refuse before it applies any of them.
pub(super) async fn plan_profile(
    svc: &Service,
    user_id: i64,
    c: ProfileChange,
) -> OpResult<PlannedProfile> {
    let now = profile(svc, user_id).await?;
    let mut next = now.clone();
    let mut changed = Vec::new();
    if let Some(v) = c.display_name {
        next.display_name = display_name(&v)?;
        if next.display_name != now.display_name {
            changed.push("displayName");
        }
    }
    if let Some(v) = c.email {
        next.email = email(&v)?;
        if next.email != now.email {
            changed.push("email");
            if !next.email.is_empty()
                && svc
                    .db
                    .user_by_email(&next.email)
                    .await?
                    .is_some_and(|u| u.id != user_id)
            {
                return Err(email_taken());
            }
        }
    }
    Ok(PlannedProfile {
        user_id,
        next,
        changed,
    })
}

pub(super) async fn apply_profile(
    svc: &Service,
    who: &str,
    username: &str,
    p: PlannedProfile,
) -> OpResult<()> {
    if p.changed.is_empty() {
        return Ok(());
    }
    if !svc.db.set_profile(p.user_id, &p.next).await? {
        return Err(email_taken());
    }
    svc.audit(
        who,
        "user.profile",
        &format!("{username}: {}", p.changed.join(", ")),
    )
    .await;
    publish_user(svc, username).await;
    Ok(())
}

pub async fn set_profile(
    svc: &Service,
    who: &str,
    username: &str,
    c: ProfileChange,
) -> OpResult<()> {
    let u = users::user(svc, username).await?;
    let planned = plan_profile(svc, u.id, c).await?;
    apply_profile(svc, who, username, planned).await
}

/// Checks the rules, stores the password, and logs the user out everywhere:
/// console sessions and connections end, open reset links stop working. API
/// tokens keep working.
pub async fn change_password(
    svc: &Service,
    who: &str,
    user_id: i64,
    username: &str,
    password: String,
) -> OpResult<()> {
    check_password(svc, &password)?;
    let hash = users::hash(password).await?;
    svc.db.change_password(user_id, &hash).await?;
    svc.events.revoke(Revoked::User(user_id));
    svc.audit(who, "user.password", username).await;
    Ok(())
}

/// Sets the password of whoever holds this reset link, using the link up.
/// `None`: the link is unknown, used or expired. A password that breaks the
/// rules leaves the link usable.
pub async fn reset_password(
    svc: &Service,
    token_hash: &str,
    password: String,
) -> OpResult<Option<String>> {
    // Argon2 only runs for a real link.
    if !svc.db.password_reset_open(token_hash).await? {
        return Ok(None);
    }
    check_password(svc, &password)?;
    let hash = users::hash(password).await?;
    let Some((user_id, username)) = svc.db.use_password_reset(token_hash, &hash).await? else {
        return Ok(None);
    };
    svc.events.revoke(Revoked::User(user_id));
    svc.audit(&username, "user.password.reset", &username).await;
    Ok(Some(username))
}

/// Deletes every API token of a user; console connections made with them close.
pub async fn revoke_all_tokens(svc: &Service, user_id: i64, username: &str) -> OpResult<u64> {
    let ids = svc.db.delete_user_tokens(user_id).await?;
    for &id in &ids {
        svc.events.revoke(Revoked::Token(id));
        svc.events
            .publish(Topic::Tokens, json!({ "op": "delete", "id": id }));
    }
    let n = ids.len() as u64;
    svc.audit(username, "token.revokeAll", &format!("{username}: {n}"))
        .await;
    Ok(n)
}

pub struct FirstAdmin {
    pub username: String,
    pub password: String,
    pub display_name: String,
    pub email: String,
}

/// Creates an administrator if there is no user yet. `false`: there is one.
pub async fn create_first_admin(svc: &Service, a: FirstAdmin) -> OpResult<bool> {
    let username = users::username(&a.username)?;
    check_password(svc, &a.password)?;
    let profile = Profile {
        display_name: display_name(&a.display_name)?,
        email: email(&a.email)?,
    };
    let hash = users::hash(a.password).await?;
    if !svc
        .db
        .create_first_admin(&username, &hash, &profile)
        .await?
    {
        return Ok(false);
    }
    tracing::info!(user = %username, "first administrator created with the setup code");
    svc.audit(&username, "user.create", &format!("{username}: admin"))
        .await;
    publish_user(svc, &username).await;
    Ok(true)
}

/// The checked account details of a user being created.
pub(super) fn new_profile(name: &str, address: &str) -> OpResult<Profile> {
    Ok(Profile {
        display_name: display_name(name)?,
        email: email(address)?,
    })
}
