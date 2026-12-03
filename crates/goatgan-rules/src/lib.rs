//! Declarative, first-match-wins path policy that describes how a repository
//! format treats artifact paths (cache TTL, redeploy, group merging).

use std::collections::HashMap;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("parse rules: {0}")]
    Yaml(#[from] serde_yaml::Error),
    #[error("rules {set}: {msg}")]
    Invalid { set: String, msg: String },
}

/// A cache TTL. `never` = immutable, `inherit` = use the policy of the file a
/// sidecar (checksum, signature) belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Ttl {
    #[default]
    Unset,
    Never,
    Inherit,
    For(Duration),
}

impl Ttl {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "never" => Ok(Ttl::Never),
            "inherit" => Ok(Ttl::Inherit),
            _ => parse_duration(s).map(Ttl::For),
        }
    }
}

/// Parses Go-style durations used in rule files: `10m`, `1h30m`, `45s`, `500ms`.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let bad = || format!("invalid duration {s:?}");
    if s.is_empty() {
        return Err(bad());
    }
    let mut total = Duration::ZERO;
    let mut rest = s;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?;
        if digits == 0 {
            return Err(bad());
        }
        let n: u32 = rest[..digits].parse().map_err(|_| bad())?;
        rest = &rest[digits..];
        let unit_len = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        let unit = match &rest[..unit_len] {
            "ms" => Duration::from_millis(1),
            "s" => Duration::from_secs(1),
            "m" => Duration::from_secs(60),
            "h" => Duration::from_secs(3600),
            _ => return Err(bad()),
        };
        total += unit * n;
        rest = &rest[unit_len..];
    }
    Ok(total)
}

impl<'de> Deserialize<'de> for Ttl {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ttl::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Redeploy {
    #[default]
    Allow,
    Deny,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachePolicy {
    #[serde(default)]
    pub ttl: Ttl,
    pub serve_stale_on_error: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WritePolicy {
    pub redeploy: Option<Redeploy>,
    /// `false` rejects uploads to matching paths (a release-only Maven
    /// repository turns this off for the `snapshot` rule). Unset = allowed.
    pub allow: Option<bool>,
    /// Uploads to matching paths must authenticate with an API token, not a
    /// password. Unset = either works.
    pub require_token: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GroupPolicy {
    /// Names a merger implemented by the format; empty = first hit wins.
    pub merge: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NegativeCachePolicy {
    #[serde(default)]
    pub ttl: Ttl,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    pub id: String,
    #[serde(rename = "match")]
    pub pattern: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub cache: CachePolicy,
    #[serde(default)]
    pub write: WritePolicy,
    #[serde(default)]
    pub group: GroupPolicy,
    #[serde(default)]
    pub negative_cache: NegativeCachePolicy,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Spec {
    name: String,
    #[serde(default)]
    upstream_defaults: UpstreamDefaults,
    #[serde(default)]
    rules: Vec<Rule>,
}

#[derive(Debug, Default, Deserialize)]
struct UpstreamDefaults {
    #[serde(default)]
    url: String,
}

/// Per-repository patch of a rule, keyed by rule id.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Override {
    pub cache: Option<CachePolicy>,
    pub write: Option<WritePolicy>,
    pub group: Option<GroupPolicy>,
    pub negative_cache: Option<NegativeCachePolicy>,
}

pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_secs(300);

/// The resolved decision for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub rule_id: String,
    pub kind: String,
    pub ttl: Ttl,
    pub serve_stale_on_error: bool,
    pub allow_redeploy: bool,
    /// Whether the path may be uploaded at all.
    pub allow_write: bool,
    /// Whether uploads must use an API token.
    pub require_token: bool,
    pub merge: Option<String>,
    pub negative_ttl: Duration,
}

#[derive(Debug, Clone)]
struct Compiled {
    rule: Rule,
    re: Regex,
}

/// A compiled, immutable list of rules.
#[derive(Debug, Clone)]
pub struct RuleSet {
    pub name: String,
    pub upstream: String,
    rules: Vec<Compiled>,
}

impl RuleSet {
    pub fn parse(yaml: &str) -> Result<Self, Error> {
        let spec: Spec = serde_yaml::from_str(yaml)?;
        let invalid = |msg: String| Error::Invalid {
            set: spec.name.clone(),
            msg,
        };
        if spec.name.is_empty() {
            return Err(invalid("name is required".into()));
        }
        if spec.rules.is_empty() {
            return Err(invalid("at least one rule required".into()));
        }
        let mut rules: Vec<Compiled> = Vec::with_capacity(spec.rules.len());
        for (i, rule) in spec.rules.iter().enumerate() {
            if rule.id.is_empty() {
                return Err(invalid(format!("rule #{i} has no id")));
            }
            if rules.iter().any(|c| c.rule.id == rule.id) {
                return Err(invalid(format!("duplicate rule id {:?}", rule.id)));
            }
            let re = Regex::new(&format!("^(?:{})$", rule.pattern))
                .map_err(|e| invalid(format!("rule {:?}: bad match: {e}", rule.id)))?;
            rules.push(Compiled {
                rule: rule.clone(),
                re,
            });
        }
        Ok(RuleSet {
            name: spec.name.clone(),
            upstream: spec.upstream_defaults.url,
            rules,
        })
    }

    /// Returns a copy with per-rule overrides applied. Unknown rule ids are an
    /// error so typos do not silently disable policy.
    pub fn with_overrides(&self, ov: &HashMap<String, Override>) -> Result<Self, Error> {
        if let Some(id) = ov
            .keys()
            .find(|id| !self.rules.iter().any(|c| &c.rule.id == *id))
        {
            return Err(Error::Invalid {
                set: self.name.clone(),
                msg: format!("override for unknown rule {id:?}"),
            });
        }
        let mut out = self.clone();
        for c in &mut out.rules {
            let Some(o) = ov.get(&c.rule.id) else {
                continue;
            };
            if let Some(cache) = &o.cache {
                if cache.ttl != Ttl::Unset {
                    c.rule.cache.ttl = cache.ttl;
                }
                if cache.serve_stale_on_error.is_some() {
                    c.rule.cache.serve_stale_on_error = cache.serve_stale_on_error;
                }
            }
            if let Some(w) = &o.write {
                if w.redeploy.is_some() {
                    c.rule.write.redeploy = w.redeploy;
                }
                if w.allow.is_some() {
                    c.rule.write.allow = w.allow;
                }
                if w.require_token.is_some() {
                    c.rule.write.require_token = w.require_token;
                }
            }
            if let Some(m) = o.group.as_ref().and_then(|g| g.merge.clone()) {
                c.rule.group.merge = Some(m);
            }
            if let Some(n) = &o.negative_cache {
                if n.ttl != Ttl::Unset {
                    c.rule.negative_cache.ttl = n.ttl;
                }
            }
        }
        Ok(out)
    }

    /// Policy of the first rule matching `path`; `None` means deny by default.
    pub fn matches(&self, path: &str) -> Option<Policy> {
        self.rules.iter().find(|c| c.re.is_match(path)).map(|c| {
            let r = &c.rule;
            Policy {
                rule_id: r.id.clone(),
                kind: r.kind.clone(),
                ttl: r.cache.ttl,
                serve_stale_on_error: r.cache.serve_stale_on_error.unwrap_or(false),
                allow_redeploy: r.write.redeploy != Some(Redeploy::Deny),
                allow_write: r.write.allow != Some(false),
                require_token: r.write.require_token == Some(true),
                merge: r.group.merge.clone().filter(|m| !m.is_empty()),
                negative_ttl: match r.negative_cache.ttl {
                    Ttl::For(d) => d,
                    _ => DEFAULT_NEGATIVE_TTL,
                },
            }
        })
    }

    pub fn rule_ids(&self) -> Vec<&str> {
        self.rules.iter().map(|c| c.rule.id.as_str()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAVEN: &str = include_str!("../../../formats/maven2.yaml");

    #[test]
    fn first_match_wins() {
        let rs = RuleSet::parse(MAVEN).unwrap();
        assert_eq!(
            rs.matches("a/b/1.0/b-1.0.jar.sha1").unwrap().rule_id,
            "checksum"
        );
        assert_eq!(
            rs.matches("a/b/maven-metadata.xml")
                .unwrap()
                .merge
                .as_deref(),
            Some("maven-metadata")
        );
        let snap = rs.matches("a/b/1.0-SNAPSHOT/b-1.0-20240101.jar").unwrap();
        assert_eq!(snap.rule_id, "snapshot");
        assert_eq!(snap.ttl, Ttl::For(Duration::from_secs(600)));
        let rel = rs.matches("a/b/1.0/b-1.0.jar").unwrap();
        assert!(!rel.allow_redeploy);
        assert_eq!(rel.ttl, Ttl::Never);
    }

    #[test]
    fn overrides_patch_and_reject_unknown() {
        let rs = RuleSet::parse(MAVEN).unwrap();
        let mut ov = HashMap::new();
        ov.insert(
            "release".to_string(),
            Override {
                write: Some(WritePolicy {
                    redeploy: Some(Redeploy::Allow),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(
            rs.with_overrides(&ov)
                .unwrap()
                .matches("a/b/1/b-1.jar")
                .unwrap()
                .allow_redeploy
        );
        ov.insert("relase".to_string(), Override::default());
        assert!(rs.with_overrides(&ov).is_err());
    }

    #[test]
    fn write_rules_default_open_and_override_per_rule() {
        let rs = RuleSet::parse(MAVEN).unwrap();
        let snap = "a/b/1.0-SNAPSHOT/b-1.0-SNAPSHOT.jar";
        let p = rs.matches(snap).unwrap();
        assert!(p.allow_write && !p.require_token);

        let ov: HashMap<String, Override> = serde_yaml::from_str(
            "snapshot: { write: { allow: false } }
release: { write: { requireToken: true } }",
        )
        .unwrap();
        let rs = rs.with_overrides(&ov).unwrap();
        assert!(!rs.matches(snap).unwrap().allow_write);
        let rel = rs.matches("a/b/1.0/b-1.0.jar").unwrap();
        assert!(rel.allow_write && rel.require_token);
        // An override that sets one write field keeps the others.
        assert!(!rel.allow_redeploy);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert!(parse_duration("10").is_err());
        assert!(parse_duration("m").is_err());
    }
}
