//! Keeping account management from raising anyone's rights. Two rules:
//!
//! * the caller's **role** decides whose account it may touch ([`Role::manages`]);
//! * a **token** hands out no more than it reaches: setting a password, a role
//!   or a grant gives away what the account can then do, and a password login
//!   has no scope ceiling.

use super::{forbidden, OpResult};
use crate::auth::{Access, Principal};
use crate::db::User;
use crate::permissions::{RepoAction, Role, Scope};
use crate::service::Service;

/// `who`'s role may create, change or delete accounts with `role`.
pub fn manages(who: &Principal, role: &str) -> OpResult<()> {
    let allowed = match (who.role_kind(), Role::parse(role)) {
        (Some(own), Some(target)) => own.manages(target),
        (own, None) => own == Some(Role::Admin),
        (None, Some(_)) => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(forbidden(format!(
            "your role may not manage {role} accounts"
        )))
    }
}

/// The caller's credentials reach every one of `wanted`.
pub fn reaches(who: &Principal, wanted: &[Scope]) -> OpResult<()> {
    if wanted.iter().all(|s| who.holds(*s)) {
        Ok(())
    } else {
        Err(forbidden(
            "a token cannot hand out more than its own scopes reach",
        ))
    }
}

/// What a grant of `level` on a repository lets an account do there.
pub fn grant_reach(repo_id: i64, level: Access) -> Vec<Scope> {
    let on = |action| Scope::Repo {
        id: repo_id,
        action,
    };
    match level {
        Access::Read => vec![on(RepoAction::Read)],
        Access::Write | Access::Admin => vec![on(RepoAction::Read), on(RepoAction::Write)],
    }
}

/// The credentials reach an account of `role` with `user`'s grants.
pub async fn reaches_account(
    svc: &Service,
    who: &Principal,
    role: &str,
    user: Option<&User>,
) -> OpResult<()> {
    if who.scopes.is_none() {
        return Ok(());
    }
    // A role this version does not know counts as the widest.
    let mut wanted = Role::parse(role).unwrap_or(Role::Admin).reach();
    if let Some(u) = user {
        for p in svc.db.list_permissions().await? {
            if p.user_id != u.id {
                continue;
            }
            if let Some(r) = svc.repo(&p.repo) {
                wanted.extend(grant_reach(
                    r.id,
                    Access::parse(&p.perm).unwrap_or(Access::Admin),
                ));
            }
        }
    }
    reaches(who, &wanted)
}

/// Tokens are managed on one's own account or on accounts the role manages.
pub fn manages_tokens_of(who: &Principal, owner: &User) -> OpResult<()> {
    if owner.id == who.user_id {
        return Ok(());
    }
    manages(who, &owner.role)
}

/// A new token of `owner` with `scopes`. Only an administrator puts
/// management scopes on someone else's token: they would do nothing now and
/// come alive if the owner were promoted.
pub fn issues_token(who: &Principal, owner: &User, scopes: &[Scope]) -> OpResult<()> {
    manages_tokens_of(who, owner)?;
    let contents = |s: &Scope| {
        matches!(
            s,
            Scope::Read
                | Scope::Write
                | Scope::Repo {
                    action: RepoAction::Read | RepoAction::Write,
                    ..
                }
        )
    };
    if owner.id != who.user_id
        && who.role_kind() != Some(Role::Admin)
        && !scopes.iter().all(contents)
    {
        return Err(forbidden(
            "only an administrator gives another user's token management scopes",
        ));
    }
    Ok(())
}
