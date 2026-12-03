//! Who reads a repository without signing in, and whose lists show it
//! (docs/architecture.md 3.4).
//!
//! | visibility | anonymous reads | anonymous lists and searches |
//! |---|---|---|
//! | public | yes | shown |
//! | hidden | yes | left out |
//! | private | no | left out |
//!
//! Signed-in callers see and read what their rights allow, whatever the value.
//! Disabling a repository (`Repo::active`) is separate: it refuses everything.

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use utoipa::ToSchema;

use crate::auth::{Access, Principal};
use crate::db::Db;
use crate::service::Repo;

/// The answer to any request for a disabled repository (`403`).
pub const DISABLED: &str = "repository is disabled";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Public,
    Hidden,
    #[default]
    Private,
}

impl Visibility {
    pub fn anonymous_read(self) -> bool {
        self != Self::Private
    }
}

/// Whether lists and searches may show `repo`, and what it holds, to `user`.
/// It says nothing about [`Repo::active`].
pub async fn listed(db: &Db, user: Option<&Principal>, repo: &Repo) -> anyhow::Result<bool> {
    match user {
        None => Ok(repo.settings.visibility == Visibility::Public),
        Some(u) => u.can(db, repo.id, Access::Read).await,
    }
}

/// How a [`Visibility`] is written in repository settings. `anonymousRead` is
/// what releases before `visibility` wrote and clients may still send: `true`
/// means public, `false` or nothing private. Only hidden needs the second key,
/// so public and private settings read as they always did.
#[derive(Debug, Default, Serialize, Deserialize, ToSchema)]
#[serde(default, rename_all = "camelCase")]
pub struct VisibilityKeys {
    /// Whether callers without credentials may read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anonymous_read: Option<bool>,
    /// `hidden` reads like public but stays out of anonymous lists and
    /// searches. Send it without `anonymousRead`, or with the matching value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
}

/// `#[serde(flatten, with = "...")]` for a [`Visibility`] field.
pub(crate) mod keys {
    use super::*;

    pub fn serialize<S: Serializer>(v: &Visibility, s: S) -> Result<S::Ok, S::Error> {
        VisibilityKeys {
            anonymous_read: v.anonymous_read().then_some(true),
            visibility: (*v == Visibility::Hidden).then_some(*v),
        }
        .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Visibility, D::Error> {
        let k = VisibilityKeys::deserialize(d)?;
        match (k.anonymous_read, k.visibility) {
            (Some(read), Some(v)) if read != v.anonymous_read() => Err(D::Error::custom(format!(
                "anonymousRead {read} contradicts visibility {}: send only one of them",
                serde_json::json!(v)
            ))),
            (_, Some(v)) => Ok(v),
            (Some(true), None) => Ok(Visibility::Public),
            (_, None) => Ok(Visibility::Private),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::RepoSettings;
    use serde_json::json;

    use super::Visibility;

    #[test]
    fn settings_round_trip() {
        for (stored, visibility, written) in [
            (json!({}), Visibility::Private, json!({})),
            (
                json!({ "anonymousRead": false }),
                Visibility::Private,
                json!({}),
            ),
            (
                json!({ "anonymousRead": true }),
                Visibility::Public,
                json!({ "anonymousRead": true }),
            ),
            (
                json!({ "visibility": "hidden" }),
                Visibility::Hidden,
                json!({ "anonymousRead": true, "visibility": "hidden" }),
            ),
        ] {
            let s: RepoSettings = serde_json::from_value(stored.clone()).unwrap();
            assert_eq!(s.visibility, visibility, "{stored}");
            assert_eq!(serde_json::to_value(&s).unwrap(), written, "{stored}");
        }
    }
}
