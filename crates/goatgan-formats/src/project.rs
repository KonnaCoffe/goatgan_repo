//! What a stored file says about the project it belongs to (docs/architecture.md
//! 11.3). The server keeps the project and version tables; formats only read
//! paths and file contents ([`crate::Format::index_file`]).

use std::cmp::Ordering;

/// Descriptors larger than this are indexed without their contents.
pub const MAX_DESCRIPTOR: u64 = 64 << 20;

/// A stored file's place among projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Indexed {
    /// Unique within a repository, compared without case: `group:artifact`
    /// (maven2), `@scope/name` (npm), the crate, package or image name.
    pub key: String,
    /// Maven group, npm scope, image namespace; empty otherwise.
    pub scope: String,
    pub name: String,
    /// `None` for documents about the whole project (an npm packument).
    pub version: Option<String>,
    /// Read from the file when [`crate::Format::describes`] it.
    pub info: Option<ProjectInfo>,
}

/// Descriptive fields of a project. Empty = the file does not say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectInfo {
    pub description: String,
    pub license: String,
    pub homepage: String,
}

/// How a version is meant to be used, from its name ([`release_type`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseType {
    Stable,
    Snapshot,
    Alpha,
    Beta,
    Rc,
    /// Other pre-releases: `dev`, `preview`, `nightly`, milestones (`M1`), ...
    Pre,
}

impl ReleaseType {
    pub const ALL: [ReleaseType; 6] = [
        Self::Stable,
        Self::Snapshot,
        Self::Alpha,
        Self::Beta,
        Self::Rc,
        Self::Pre,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Snapshot => "snapshot",
            Self::Alpha => "alpha",
            Self::Beta => "beta",
            Self::Rc => "rc",
            Self::Pre => "pre",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|t| t.as_str().eq_ignore_ascii_case(s))
    }
}

/// Words that mark a pre-release other than alpha, beta and RC.
const PRE_WORDS: &[&str] = &[
    "dev",
    "pre",
    "preview",
    "nightly",
    "canary",
    "next",
    "m",
    "milestone",
    "ea",
    "incubating",
    "experimental",
];

/// Classifies a version by the words in it, the same way for every format:
/// `1.0-SNAPSHOT`, `2.0.0-alpha.1`, `1.0-beta2`, `3.1.0-RC1`, `1.0.0-rc.1`,
/// `5.0-M1`. Words are runs of letters, so `alpine` or `jre` are no marker.
/// The first marker in the order snapshot, alpha, beta, rc, other wins.
///
/// A whole word decides, so `1.0-RC1` is an RC.
pub fn release_type(version: &str) -> ReleaseType {
    let lower = version.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|w| !w.is_empty())
        .collect();
    let has = |w: &[&str]| words.iter().any(|x| w.contains(x));
    if has(&["snapshot"]) {
        ReleaseType::Snapshot
    } else if has(&["alpha"]) {
        ReleaseType::Alpha
    } else if has(&["beta"]) {
        ReleaseType::Beta
    } else if has(&["rc", "cr"]) {
        ReleaseType::Rc
    } else if has(PRE_WORDS) {
        ReleaseType::Pre
    } else {
        ReleaseType::Stable
    }
}

/// The version a project's descriptive fields come from: the highest stable
/// one, else the highest of all. `cmp` = `None` (no order, Docker tags) means
/// the last one in `versions`, which the caller lists oldest first.
pub fn latest(versions: &[String], cmp: Option<fn(&str, &str) -> Ordering>) -> Option<&str> {
    let pick = |stable_only: bool| {
        let mut it = versions
            .iter()
            .filter(|v| !stable_only || release_type(v) == ReleaseType::Stable);
        match cmp {
            Some(c) => it.max_by(|a, b| c(a, b)),
            None => it.next_back(),
        }
    };
    pick(true).or_else(|| pick(false)).map(String::as_str)
}

/// Keeps a field to a sane length for lists and search.
pub(crate) fn clip(mut s: String, max: usize) -> String {
    if let Some((i, _)) = s.char_indices().nth(max) {
        s.truncate(i);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_types() {
        for (v, t) in [
            ("1.0", ReleaseType::Stable),
            ("33.0.0-jre", ReleaseType::Stable),
            ("3.19-alpine", ReleaseType::Stable),
            ("latest", ReleaseType::Stable),
            ("1.0.Final", ReleaseType::Stable),
            ("1.0-SNAPSHOT", ReleaseType::Snapshot),
            ("2.0.0-alpha.1", ReleaseType::Alpha),
            ("1.0-beta2", ReleaseType::Beta),
            ("3.1.0-RC1", ReleaseType::Rc),
            ("1.0.0-rc.1", ReleaseType::Rc),
            ("2.0.0.CR1", ReleaseType::Rc),
            ("5.0-M1", ReleaseType::Pre),
            ("1.0.0-dev.3", ReleaseType::Pre),
            ("19.0.0-canary-abc", ReleaseType::Pre),
            ("1.0-alpha-SNAPSHOT", ReleaseType::Snapshot),
        ] {
            assert_eq!(release_type(v), t, "{v}");
        }
    }

    #[test]
    fn latest_prefers_stable() {
        let vs: Vec<String> = ["1.0", "2.0-rc1", "1.5"].map(String::from).to_vec();
        let cmp: fn(&str, &str) -> Ordering = |a, b| a.cmp(b);
        assert_eq!(latest(&vs, Some(cmp)), Some("1.5"));
        assert_eq!(latest(&vs[1..2], Some(cmp)), Some("2.0-rc1"));
        assert_eq!(latest(&vs, None), Some("1.5"));
        assert_eq!(latest(&[], Some(cmp)), None);
    }
}
