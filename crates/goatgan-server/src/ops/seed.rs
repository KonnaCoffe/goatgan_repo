//! Seeding: repositories, users, grants and tokens from one file
//! (docs/architecture.md 8.7). The configuration file's `repositories` go
//! through the same code at every start.
//!
//! Anything whose name is already taken is skipped, never changed. The whole
//! file is checked before anything is made; what can only be checked while
//! making it (a group's members, rule overrides) fails that one item, and
//! what depends on it is skipped.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{account, bad, repos, users, OpError, OpResult};
use crate::auth::{Access, Principal};
use crate::config::{RepoConfig, RepoKind};
use crate::permissions::{self, Role};
use crate::service::Service;

/// A seed file.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Seed {
    #[serde(default)]
    pub repositories: Vec<RepoConfig>,
    #[serde(default)]
    pub users: Vec<SeedUser>,
    #[serde(default)]
    pub tokens: Vec<SeedToken>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SeedUser {
    pub name: String,
    #[serde(default = "reader")]
    pub role: String,
    pub password: Secret,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub email: String,
    /// Repository name → `read`, `write` or `admin`.
    #[serde(default)]
    pub permissions: HashMap<String, String>,
}

fn reader() -> String {
    "reader".into()
}

/// Where a password comes from. A seed file read by `goatgan seed` names an
/// environment variable or a file; one sent over REST carries the value.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Secret {
    pub env: Option<String>,
    pub file: Option<PathBuf>,
    pub value: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SeedToken {
    pub user: String,
    pub name: String,
    #[serde(default = "users::default_scopes")]
    pub scopes: Vec<String>,
    pub expires_in_days: Option<i64>,
    /// Keep the value sealed so an administrator can read it again.
    #[serde(default)]
    pub keep: bool,
}

/// Who sends the seed, which decides where passwords may come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// `goatgan seed --file`: `env` or `file`.
    Cli,
    /// `POST /api/admin/seed`: `value` only; the server's environment and
    /// files are not the caller's.
    Rest,
    /// The configuration file's `repositories`.
    Config,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    /// `repository`, `user`, `permission` or `token`.
    pub kind: &'static str,
    /// The repository, user or token name; `user / repo` for a grant.
    pub name: String,
    /// `created`, `skipped` (the name is taken, or what it needs failed),
    /// `failed`, or with `dryRun` `wouldCreate`.
    pub outcome: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// A new token's value: shown this once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, utoipa::ToSchema)]
pub struct Report {
    pub items: Vec<Item>,
}

impl Report {
    pub fn failed(&self) -> usize {
        self.items.iter().filter(|i| i.outcome == "failed").count()
    }

    fn push(
        &mut self,
        kind: &'static str,
        name: impl Into<String>,
        outcome: &'static str,
        reason: impl Into<String>,
    ) {
        self.items.push(Item {
            kind,
            name: name.into(),
            outcome,
            reason: reason.into(),
            token: None,
        });
    }
}

/// The administrator acting for the command line and the configuration file.
pub fn system_principal(name: &str) -> Principal {
    Principal {
        user_id: 0,
        username: name.into(),
        role: Role::Admin.name().into(),
        scopes: None,
        token_id: None,
        session_id: None,
    }
}

/// A checked seed: passwords read, and what already exists marked.
pub struct Plan {
    seed: Seed,
    passwords: Vec<String>,
    repo_exists: Vec<bool>,
    user_exists: Vec<bool>,
    token_exists: Vec<bool>,
}

/// Every problem in `seed`, or the plan to make it.
pub async fn check(svc: &Service, seed: Seed, source: Source) -> Result<Plan, Vec<String>> {
    let mut problems = Vec::new();
    let mut p = |s: String| problems.push(s);

    // Repositories.
    let mut file_repos: HashMap<&str, &str> = HashMap::new();
    for r in &seed.repositories {
        if !repos::valid_name(&r.name) {
            p(format!("repository {:?}: invalid name", r.name));
        }
        if svc.format(&r.format).is_none() {
            p(format!(
                "repository {}: unknown format {:?}",
                r.name, r.format
            ));
        }
        match (&r.storage, r.kind) {
            (Some(_), RepoKind::Group) => {
                p(format!("repository {}: a group takes no storage", r.name))
            }
            (Some(st), _) if !svc.stores.contains(st) => {
                p(format!("repository {}: no storage {st:?}", r.name))
            }
            _ => {}
        }
        if file_repos.insert(&r.name, &r.format).is_some() {
            p(format!("repository {}: listed twice", r.name));
        }
    }
    let exists_repo = |name: &str| svc.repo(name).is_some() || file_repos.contains_key(name);
    for r in &seed.repositories {
        if r.kind == RepoKind::Group && svc.repo(&r.name).is_none() {
            for m in r.settings.group.iter().flat_map(|g| &g.members) {
                if !exists_repo(m) {
                    p(format!(
                        "repository {}: member {m:?} does not exist",
                        r.name
                    ));
                }
            }
        }
    }

    // Users and their grants.
    let mut passwords = Vec::new();
    let mut file_users = HashSet::new();
    let mut user_exists = Vec::new();
    for u in &seed.users {
        let who = format!("user {:?}", u.name);
        if let Err(e) = users::username(&u.name) {
            p(format!("{who}: {}", e.message));
        }
        if !file_users.insert(u.name.trim()) {
            p(format!("{who}: listed twice"));
        }
        if Role::parse(&u.role).is_none() {
            let roles = Role::ALL.map(Role::name).join(", ");
            p(format!("{who}: role must be one of {roles}"));
        }
        if let Err(e) = account::new_profile(&u.display_name, &u.email) {
            p(format!("{who}: {}", e.message));
        }
        let exists = matches!(svc.db.user_by_name(u.name.trim()).await, Ok(Some(_)));
        user_exists.push(exists);
        let password = match read_secret(&u.password, source) {
            Ok(v) => v,
            Err(e) => {
                p(format!("{who}: password: {e}"));
                String::new()
            }
        };
        if !exists && !password.is_empty() {
            if let Err(e) = account::check_password(svc, &password) {
                p(format!("{who}: password: {}", e.message));
            }
        }
        passwords.push(password);
        for (repo, perm) in &u.permissions {
            if !exists_repo(repo) {
                p(format!("{who}: permission on {repo:?}: no such repository"));
            }
            if Access::parse(perm).is_none() {
                p(format!(
                    "{who}: permission on {repo}: must be read, write or admin"
                ));
            }
        }
    }

    // Tokens.
    let tokens = svc.db.list_tokens().await.unwrap_or_default();
    let mut token_exists = Vec::new();
    for t in &seed.tokens {
        let who = format!("token {:?} of {:?}", t.name, t.user);
        let in_db = matches!(svc.db.user_by_name(&t.user).await, Ok(Some(_)));
        if !in_db && !file_users.contains(t.user.as_str()) {
            p(format!("{who}: no such user"));
        }
        if t.name.trim().is_empty() || t.name.trim().chars().count() > 100 {
            p(format!("{who}: name is required (at most 100 characters)"));
        }
        // Repository scopes may name repositories this file makes.
        if let Err(e) = permissions::parse_requested(&t.scopes, |n| exists_repo(n).then_some(0)) {
            p(format!("{who}: {e}"));
        }
        if !(0..=36_500).contains(&t.expires_in_days.unwrap_or(0)) {
            p(format!("{who}: expiresInDays must be between 0 and 36500"));
        }
        token_exists.push(
            tokens
                .iter()
                .any(|x| x.username == t.user && x.name == t.name.trim()),
        );
    }

    if !problems.is_empty() {
        return Err(problems);
    }
    let repo_exists = seed
        .repositories
        .iter()
        .map(|r| svc.repo(&r.name).is_some())
        .collect();
    Ok(Plan {
        seed,
        passwords,
        repo_exists,
        user_exists,
        token_exists,
    })
}

fn read_secret(s: &Secret, source: Source) -> Result<String, String> {
    let given = [s.env.is_some(), s.file.is_some(), s.value.is_some()];
    if given.iter().filter(|g| **g).count() != 1 {
        return Err("give exactly one of env, file and value".into());
    }
    let v =
        match (source, s) {
            (Source::Rest, Secret { value: Some(v), .. }) => v.clone(),
            (Source::Rest, _) => return Err("a seed sent over REST gives the value".into()),
            (_, Secret { value: Some(_), .. }) => return Err(
                "name an environment variable (env) or a file (file) instead of writing the value"
                    .into(),
            ),
            (_, Secret { env: Some(k), .. }) => {
                std::env::var(k).map_err(|_| format!("environment variable {k} is not set"))?
            }
            (_, Secret { file: Some(f), .. }) => std::fs::read_to_string(f)
                .map_err(|e| format!("{}: {e}", f.display()))?
                .lines()
                .next()
                .unwrap_or_default()
                .to_string(),
            _ => unreachable!("one of the three is given"),
        };
    if v.is_empty() {
        return Err("empty".into());
    }
    Ok(v)
}

/// What [`apply`] would do, without doing it.
pub fn preview(plan: &Plan) -> Report {
    let mut r = Report::default();
    let o = |exists: bool| if exists { "skipped" } else { "wouldCreate" };
    for (rc, e) in plan.seed.repositories.iter().zip(&plan.repo_exists) {
        r.push(
            "repository",
            &rc.name,
            o(*e),
            if *e { "exists" } else { "" },
        );
    }
    for (u, e) in plan.seed.users.iter().zip(&plan.user_exists) {
        r.push("user", u.name.trim(), o(*e), if *e { "exists" } else { "" });
        for repo in sorted_keys(&u.permissions) {
            r.push(
                "permission",
                format!("{} / {repo}", u.name.trim()),
                o(*e),
                if *e { "the user exists" } else { "" },
            );
        }
    }
    for (t, e) in plan.seed.tokens.iter().zip(&plan.token_exists) {
        r.push(
            "token",
            format!("{} / {}", t.user, t.name.trim()),
            o(*e),
            if *e { "exists" } else { "" },
        );
    }
    r
}

fn sorted_keys(m: &HashMap<String, String>) -> Vec<&String> {
    let mut k: Vec<_> = m.keys().collect();
    k.sort();
    k
}

/// Makes what the plan says, in order: repositories (groups last), users
/// with their grants, tokens.
pub async fn apply(svc: &Service, plan: Plan, by: &Principal) -> Report {
    let mut r = Report::default();
    let Plan {
        seed,
        passwords,
        repo_exists,
        user_exists,
        token_exists,
    } = plan;

    let mut failed_repos = HashSet::new();
    let mut order: Vec<_> = seed.repositories.into_iter().zip(repo_exists).collect();
    order.sort_by_key(|(rc, _)| rc.kind == RepoKind::Group);
    for (rc, exists) in order {
        if exists {
            r.push("repository", &rc.name, "skipped", "exists");
            continue;
        }
        let missing = rc
            .settings
            .group
            .iter()
            .flat_map(|g| &g.members)
            .find(|m| failed_repos.contains(*m))
            .cloned();
        if let Some(m) = missing {
            r.push(
                "repository",
                &rc.name,
                "skipped",
                format!("member {m} failed"),
            );
            failed_repos.insert(rc.name);
            continue;
        }
        let name = rc.name.clone();
        let n = repos::NewRepo {
            name: rc.name,
            format: rc.format,
            kind: rc.kind,
            storage: rc.storage,
            settings: rc.settings,
        };
        match repos::create(svc, &by.username, n).await {
            Ok(_) => r.push("repository", name, "created", ""),
            Err(e) => {
                r.push("repository", &name, "failed", e.message);
                failed_repos.insert(name);
            }
        }
    }

    let mut failed_users = HashSet::new();
    for ((u, password), exists) in seed.users.into_iter().zip(passwords).zip(user_exists) {
        let name = u.name.trim().to_string();
        let grants = sorted_keys(&u.permissions)
            .into_iter()
            .map(|k| (k.clone(), u.permissions[k].clone()))
            .collect::<Vec<_>>();
        if exists {
            r.push("user", &name, "skipped", "exists");
            for (repo, _) in grants {
                r.push(
                    "permission",
                    format!("{name} / {repo}"),
                    "skipped",
                    "the user exists",
                );
            }
            continue;
        }
        let made = users::create_user(
            svc,
            by,
            users::NewUser {
                username: name.clone(),
                password,
                role: u.role,
                display_name: u.display_name,
                email: u.email,
            },
        )
        .await;
        if let Err(e) = made {
            r.push("user", &name, "failed", e.message);
            failed_users.insert(name.clone());
            for (repo, _) in grants {
                r.push(
                    "permission",
                    format!("{name} / {repo}"),
                    "skipped",
                    "the user failed",
                );
            }
            continue;
        }
        r.push("user", &name, "created", "");
        for (repo, perm) in grants {
            let what = format!("{name} / {repo}");
            if failed_repos.contains(&repo) {
                r.push(
                    "permission",
                    what,
                    "skipped",
                    format!("repository {repo} failed"),
                );
                continue;
            }
            match users::set_perm(svc, by, &name, &repo, &perm).await {
                Ok(()) => r.push("permission", what, "created", ""),
                Err(e) => r.push("permission", what, "failed", e.message),
            }
        }
    }

    for (t, exists) in seed.tokens.into_iter().zip(token_exists) {
        let what = format!("{} / {}", t.user, t.name.trim());
        if exists {
            r.push("token", what, "skipped", "exists");
            continue;
        }
        if failed_users.contains(&t.user) {
            r.push("token", what, "skipped", format!("user {} failed", t.user));
            continue;
        }
        let made = users::create_token(
            svc,
            by,
            users::NewToken {
                username: t.user,
                name: t.name,
                scopes: t.scopes,
                expires_in_days: t.expires_in_days,
                keep: t.keep,
            },
        )
        .await;
        match made {
            Ok(c) => r.items.push(Item {
                kind: "token",
                name: what,
                outcome: "created",
                reason: String::new(),
                token: Some(c.token),
            }),
            Err(e) => r.push("token", what, "failed", e.message),
        }
    }
    r
}

/// Parses a seed file (YAML, or JSON which is YAML too).
pub fn parse(text: &str) -> OpResult<Seed> {
    serde_yaml::from_str(text).map_err(|e| bad(format!("seed: {e}")))
}

/// Checks and, unless `dry_run`, applies: the one entry point for the command
/// line and REST. Problems come back as one `bad_request`.
pub async fn run(
    svc: &Service,
    seed: Seed,
    source: Source,
    by: &Principal,
    dry_run: bool,
) -> OpResult<Report> {
    let plan = check(svc, seed, source).await.map_err(|ps| OpError {
        code: super::Code::BadRequest,
        message: format!(
            "the seed has problems; nothing was made:\n- {}",
            ps.join("\n- ")
        ),
    })?;
    if dry_run {
        return Ok(preview(&plan));
    }
    Ok(apply(svc, plan, by).await)
}
