//! The vocabulary of authorization: management permissions, roles and token
//! scopes. [`crate::auth::Principal`] combines them: a right is the owner's
//! role (and repository grants) intersected with the token's scopes.
//! The table of what each request needs is in docs/architecture.md, 3.7.

use std::collections::HashMap;

/// A management right that a role gives and a token scope may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Permission {
    RepoCreate,
    RepoDelete,
    /// Settings and maintenance of repositories (bound to one repository as a
    /// [`Scope::Repo`] edit).
    RepoEdit,
    UserRead,
    UserCreate,
    /// Roles, passwords, repository grants and tokens of other users.
    UserEdit,
    UserDelete,
    SystemRead,
    SystemEdit,
}

impl Permission {
    pub const ALL: [Permission; 9] = [
        Self::RepoCreate,
        Self::RepoDelete,
        Self::RepoEdit,
        Self::UserRead,
        Self::UserCreate,
        Self::UserEdit,
        Self::UserDelete,
        Self::SystemRead,
        Self::SystemEdit,
    ];

    /// The scope's name.
    pub fn name(self) -> &'static str {
        match self {
            Self::RepoCreate => "repo:create",
            Self::RepoDelete => "repo:delete",
            Self::RepoEdit => "repo:edit",
            Self::UserRead => "user:read",
            Self::UserCreate => "user:create",
            Self::UserEdit => "user:edit",
            Self::UserDelete => "user:delete",
            Self::SystemRead => "system:read",
            Self::SystemEdit => "system:edit",
        }
    }
}

/// What a scope bound to one repository allows there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RepoAction {
    Read,
    Write,
    Edit,
}

impl RepoAction {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "edit" => Some(Self::Edit),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Edit => "edit",
        }
    }

    /// The scope that allows this in every repository.
    pub fn everywhere(self) -> Scope {
        match self {
            Self::Read => Scope::Read,
            Self::Write => Scope::Write,
            Self::Edit => Scope::Only(Permission::RepoEdit),
        }
    }
}

/// One entry of a token's scope list. The order of the variants is the order
/// scopes are stored and listed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    /// Read every repository.
    Read,
    /// Write (and delete) in every repository; does not include reading.
    Write,
    /// Everything, the console included.
    Admin,
    Only(Permission),
    /// One action in one repository, by id: ids are never reused, so the scope
    /// ends with its repository.
    Repo {
        id: i64,
        action: RepoAction,
    },
}

impl Scope {
    /// A name that does not depend on a repository.
    fn global(s: &str) -> Option<Self> {
        match s {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "admin" => Some(Self::Admin),
            _ => Permission::ALL
                .into_iter()
                .find(|p| p.name() == s)
                .map(Self::Only),
        }
    }

    /// As stored in `api_tokens.scopes`; repository scopes are `repo#<id>:<action>`.
    fn stored(self) -> String {
        match self {
            Self::Read => "read".into(),
            Self::Write => "write".into(),
            Self::Admin => "admin".into(),
            Self::Only(p) => p.name().into(),
            Self::Repo { id, action } => format!("repo#{id}:{}", action.name()),
        }
    }

    fn parse_stored(s: &str) -> Option<Self> {
        if let Some(rest) = s.strip_prefix("repo#") {
            let (id, action) = rest.split_once(':')?;
            return Some(Self::Repo {
                id: id.parse().ok()?,
                action: RepoAction::parse(action)?,
            });
        }
        Self::global(s)
    }
}

fn names<'a>(list: impl IntoIterator<Item = &'a str>) -> impl Iterator<Item = &'a str> {
    list.into_iter()
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn canonical(mut scopes: Vec<Scope>) -> Vec<Scope> {
    scopes.sort();
    scopes.dedup();
    scopes
}

/// A token's stored scope list. `None` if any entry is unknown: such a token
/// gets no rights rather than a guess.
pub fn parse_stored(s: &str) -> Option<Vec<Scope>> {
    names([s]).map(Scope::parse_stored).collect()
}

pub fn store(scopes: &[Scope]) -> String {
    let names: Vec<String> = scopes.iter().map(|s| s.stored()).collect();
    names.join(",")
}

/// Scope names as a client writes them (`repo:<name>:<action>` for one
/// repository), in canonical order. `Err` says what is wrong.
pub fn parse_requested(
    requested: &[String],
    repo_id: impl Fn(&str) -> Option<i64>,
) -> Result<Vec<Scope>, String> {
    let mut out = Vec::new();
    for name in names(requested.iter().map(String::as_str)) {
        let scope = match Scope::global(name) {
            Some(s) => s,
            None => {
                let (repo, action) = name
                    .strip_prefix("repo:")
                    .and_then(|r| r.rsplit_once(':'))
                    .and_then(|(repo, a)| Some((repo, RepoAction::parse(a)?)))
                    .ok_or_else(|| unknown(name))?;
                let id = repo_id(repo).ok_or_else(|| format!("no repository {repo:?}"))?;
                Scope::Repo { id, action }
            }
        };
        out.push(scope);
    }
    if out.is_empty() {
        return Err("at least one scope is required".into());
    }
    Ok(canonical(out))
}

fn unknown(name: &str) -> String {
    let fine: Vec<&str> = Permission::ALL.iter().map(|p| p.name()).collect();
    format!(
        "unknown scope {name:?}; use read, write, admin, {} or repo:<name>:read|write|edit",
        fine.join(", ")
    )
}

/// The names to show for stored scopes. Scopes of deleted repositories are left out.
pub fn display(stored: &str, repo_names: &HashMap<i64, String>) -> Vec<String> {
    names([stored])
        .filter_map(|s| match Scope::parse_stored(s) {
            Some(Scope::Repo { id, action }) => repo_names
                .get(&id)
                .map(|name| format!("repo:{name}:{}", action.name())),
            _ => Some(s.to_string()),
        })
        .collect()
}

/// Whether a token holding `held` may do what `wanted` stands for.
pub fn covers(held: &[Scope], wanted: Scope) -> bool {
    held.contains(&Scope::Admin)
        || held.contains(&wanted)
        || matches!(wanted, Scope::Repo { action, .. } if held.contains(&action.everywhere()))
}

/// A user's role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Admin,
    SystemManager,
    UserManager,
    Deployer,
    Reader,
}

impl Role {
    pub const ALL: [Role; 5] = [
        Self::Admin,
        Self::SystemManager,
        Self::UserManager,
        Self::Deployer,
        Self::Reader,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.name() == s)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::SystemManager => "system_manager",
            Self::UserManager => "user_manager",
            Self::Deployer => "deployer",
            Self::Reader => "reader",
        }
    }

    /// Whether the role gives the management permission `p`.
    pub fn has(self, p: Permission) -> bool {
        use Permission::*;
        match self {
            Self::Admin => true,
            Self::SystemManager => matches!(
                p,
                RepoCreate | RepoDelete | RepoEdit | SystemRead | SystemEdit
            ),
            Self::UserManager => matches!(p, UserRead | UserCreate | UserEdit | UserDelete),
            Self::Deployer | Self::Reader => false,
        }
    }

    /// Whether a user of this role may create, change or delete accounts of
    /// `target`. Only an administrator handles the management roles, so a
    /// user manager cannot raise anyone to its own level or above.
    pub fn manages(self, target: Role) -> bool {
        match self {
            Self::Admin => true,
            Self::UserManager => matches!(target, Self::Deployer | Self::Reader),
            Self::SystemManager | Self::Deployer | Self::Reader => false,
        }
    }

    /// What an account of this role can do without repository grants: what a
    /// token must reach to hand such an account out.
    pub fn reach(self) -> Vec<Scope> {
        if self == Self::Admin {
            return vec![Scope::Admin];
        }
        let content: &[Scope] = match self {
            Self::SystemManager | Self::Deployer => &[Scope::Read, Scope::Write],
            _ => &[Scope::Read],
        };
        let managed = Permission::ALL
            .into_iter()
            .filter(|p| self.has(*p))
            .map(Scope::Only);
        content.iter().copied().chain(managed).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(name: &str) -> Option<i64> {
        match name {
            "a" => Some(1),
            "b" => Some(2),
            _ => None,
        }
    }

    fn ask(s: &[&str]) -> Result<Vec<Scope>, String> {
        let s: Vec<String> = s.iter().map(|s| s.to_string()).collect();
        parse_requested(&s, ids)
    }

    #[test]
    fn requested_scopes_are_stored_in_canonical_order() {
        let scopes = ask(&["repo:b:edit", "write, read", "user:edit", "read"]).unwrap();
        assert_eq!(store(&scopes), "read,write,user:edit,repo#2:edit");
        assert_eq!(parse_stored(&store(&scopes)), Some(scopes));
        assert_eq!(store(&ask(&["admin"]).unwrap()), "admin");
        for bad in [
            &["root"][..],
            &["repo:ghost:read"],
            &["repo#1:read"],
            &[" "],
        ] {
            assert!(ask(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_unknown_stored_entry_voids_the_list() {
        assert_eq!(parse_stored("read,root"), None);
        assert_eq!(parse_stored(""), Some(Vec::new()));
    }

    #[test]
    fn deleted_repositories_drop_out_of_the_names() {
        let names = HashMap::from([(2, "b".to_string())]);
        assert_eq!(
            display("read,repo#1:read,repo#2:write", &names),
            ["read", "repo:b:write"]
        );
    }

    #[test]
    fn covering() {
        let repo = |id, action| Scope::Repo { id, action };
        let write = [Scope::Write];
        assert!(covers(&write, repo(1, RepoAction::Write)));
        assert!(!covers(&write, Scope::Read));
        assert!(!covers(&write, repo(1, RepoAction::Read)));
        let one = [repo(1, RepoAction::Edit)];
        assert!(!covers(&one, repo(2, RepoAction::Edit)));
        assert!(!covers(&one, Scope::Only(Permission::RepoEdit)));
        assert!(covers(&[Scope::Admin], Scope::Only(Permission::UserDelete)));
        let all: Vec<Scope> = Permission::ALL.map(Scope::Only).into();
        assert!(!covers(&all, Scope::Admin));
    }
}
