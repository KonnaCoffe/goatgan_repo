//! Who may make a management request. Every `/api/admin/*` handler starts
//! with one of these; the table is in docs/architecture.md, 3.7. What a
//! caller may do to a particular account is checked by the operations
//! themselves (`ops::authority`).

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

use crate::auth::Principal;
use crate::config::{RepoKind, RepoSettings};
use crate::http::{principal, text, unauthorized};
use crate::permissions::{Permission, RepoAction, Scope};
use crate::service::{Repo, Service};

/// Any signed-in caller; anonymous requests get 401.
pub(crate) async fn caller(svc: &Service, headers: &HeaderMap) -> Result<Principal, Response> {
    principal(svc, headers).await?.ok_or_else(unauthorized)
}

/// 403 naming what is missing, unless `ok`.
pub(crate) fn need(ok: bool, what: &str) -> Result<(), Response> {
    if ok {
        return Ok(());
    }
    Err(text(
        StatusCode::FORBIDDEN,
        format!("forbidden: this needs {what}"),
    ))
}

/// A caller with the management permission `p`.
pub(crate) async fn permitted(
    svc: &Service,
    headers: &HeaderMap,
    p: Permission,
) -> Result<Principal, Response> {
    let who = caller(svc, headers).await?;
    need(who.may(p), &format!("the {} permission", p.name()))?;
    Ok(who)
}

/// The id of repository `name`. A name nobody has leaves `None`, which only a
/// caller with the right in every repository passes (and then gets the 404).
fn repo_id(svc: &Service, name: &str) -> Option<i64> {
    svc.repo(name).map(|r| r.id)
}

/// A caller who may see repository `name`'s settings.
pub(crate) async fn viewer(
    svc: &Service,
    headers: &HeaderMap,
    name: &str,
) -> Result<Principal, Response> {
    let who = caller(svc, headers).await?;
    need(
        who.may(Permission::SystemRead) || who.may_edit(repo_id(svc, name)),
        "the system:read or repo:edit permission",
    )?;
    Ok(who)
}

/// A caller who may change repository `name`.
pub(crate) async fn editor(
    svc: &Service,
    headers: &HeaderMap,
    name: &str,
) -> Result<Principal, Response> {
    let who = caller(svc, headers).await?;
    need(who.may_edit(repo_id(svc, name)), "the repo:edit permission")?;
    Ok(who)
}

/// An [`editor`] who also reaches the repository's files, for requests that
/// store or delete them.
pub(crate) async fn content_editor(
    svc: &Service,
    headers: &HeaderMap,
    name: &str,
) -> Result<Principal, Response> {
    let who = editor(svc, headers, name).await?;
    need(
        who.holds_in(repo_id(svc, name), RepoAction::Write),
        "the write scope",
    )?;
    Ok(who)
}

/// A caller who may edit at least one repository.
pub(crate) async fn some_editor(svc: &Service, headers: &HeaderMap) -> Result<Principal, Response> {
    let who = caller(svc, headers).await?;
    need(
        who.may_edit(None) || svc.repos().iter().any(|r| who.may_edit(Some(r.id))),
        "the repo:edit permission",
    )?;
    Ok(who)
}

/// A new cleanup schedule on `old` deletes files later, so it takes the same
/// `write` scope as running a cleanup.
pub(crate) fn cleanup_reach(
    who: &Principal,
    old: &Repo,
    settings: &RepoSettings,
) -> Result<(), Response> {
    if settings.cleanup.is_none() || settings.cleanup == old.settings.cleanup {
        return Ok(());
    }
    need(
        who.holds_in(Some(old.id), RepoAction::Write),
        "the write scope to change the cleanup policy",
    )
}

/// A Docker domain takes a host name's whole registry, other repositories'
/// images included, so only administrators give one.
pub(crate) fn domain_reach(
    who: &Principal,
    old: Option<&Repo>,
    settings: &RepoSettings,
) -> Result<(), Response> {
    let name = |s: &RepoSettings| {
        let d = s.docker.as_ref().map_or("", |d| d.domain.trim());
        d.to_ascii_lowercase()
    };
    let new = name(settings);
    if new.is_empty() || old.is_some_and(|o| name(&o.settings) == new) {
        return Ok(());
    }
    need(who.is_admin(), "the admin role to set a Docker domain")
}

/// A group serves its members' files to whoever may read the group, so a
/// token that defines one must reach everything the group would serve.
/// Settings of other kinds of repository pass.
pub(crate) fn group_reach(
    svc: &Service,
    who: &Principal,
    kind: RepoKind,
    settings: &RepoSettings,
) -> Result<(), Response> {
    if kind != RepoKind::Group {
        return Ok(());
    }
    let mut todo: Vec<String> = settings
        .group
        .iter()
        .flat_map(|g| g.members.clone())
        .collect();
    let mut seen = std::collections::HashSet::new();
    while let Some(name) = todo.pop() {
        // Unknown members are the operation's to refuse.
        let Some(r) = svc.repo(&name) else { continue };
        if !seen.insert(r.id) {
            continue;
        }
        need(
            who.holds(Scope::Repo {
                id: r.id,
                action: RepoAction::Read,
            }),
            &format!("read access to the group member {name:?}"),
        )?;
        todo.extend(r.settings.group.iter().flat_map(|g| g.members.clone()));
    }
    Ok(())
}
