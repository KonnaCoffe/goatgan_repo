//! Docker / OCI images. The registry protocol (OCI Distribution v2) is served
//! by the server (`goatgan-server/src/oci.rs`); this module owns what does not
//! need HTTP: the storage layout, name/tag/digest rules, manifest parsing,
//! the upstream request for a stored path and the group tag-list merge.
//!
//! Stored asset paths for image `team/app` (see `formats/docker.yaml`):
//!
//! ```text
//! team/app/_blobs/sha256/<hex>       layers and image configs
//! team/app/_manifests/sha256/<hex>   manifests and indexes by digest
//! team/app/_tags/<tag>               the manifest a tag points to (same bytes, same blob)
//! team/app/_taglist.json             {"name", "tags"}
//! team/app/_referrers/sha256/<hex>   referrers index of a subject (proxies cache the upstream's)
//! ```
//!
//! Name components never start with `_`, so the markers cannot clash with a name.

use async_trait::async_trait;
use goatgan_rules::RuleSet;
use serde_json::Value;

use crate::{Coordinates, Format, RepoAccess, UpstreamRequest};

pub const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";

/// Manifest media types this registry stores and serves.
pub const MANIFEST_TYPES: [&str; 4] = [OCI_INDEX, OCI_MANIFEST, DOCKER_LIST, DOCKER_MANIFEST];

/// Largest manifest accepted (the size most registries use).
pub const MAX_MANIFEST: usize = 4 << 20;

const BLOBS: &str = "/_blobs/sha256/";
const MANIFESTS: &str = "/_manifests/sha256/";
const TAGS: &str = "/_tags/";
const TAGLIST: &str = "/_taglist.json";
const REFERRERS: &str = "/_referrers/sha256/";

/// Whether `name` is a valid OCI repository name
/// (`[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*(/[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*)*`).
pub fn valid_name(name: &str) -> bool {
    name.len() <= 255 && name.split('/').all(valid_component)
}

fn valid_component(c: &str) -> bool {
    let b = c.as_bytes();
    let alnum = |x: u8| x.is_ascii_lowercase() || x.is_ascii_digit();
    if b.is_empty() || !alnum(b[0]) || !alnum(b[b.len() - 1]) {
        return false;
    }
    let mut i = 0;
    while i < b.len() {
        if alnum(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && !alnum(b[i]) {
            i += 1;
        }
        let sep = &c[start..i];
        if !(sep == "." || sep == "_" || sep == "__" || sep.bytes().all(|x| x == b'-')) {
            return false;
        }
    }
    true
}

/// `[a-zA-Z0-9_][a-zA-Z0-9._-]{0,127}`
pub fn valid_tag(tag: &str) -> bool {
    let b = tag.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && (b[0].is_ascii_alphanumeric() || b[0] == b'_')
        && b.iter()
            .all(|x| x.is_ascii_alphanumeric() || matches!(x, b'_' | b'.' | b'-'))
}

/// `sha256:<64 lowercase hex>` → the hex part. Other algorithms are not supported.
pub fn parse_digest(d: &str) -> Option<&str> {
    let hex = d.strip_prefix("sha256:")?;
    (hex.len() == 64
        && hex
            .bytes()
            .all(|x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x)))
    .then_some(hex)
}

/// A manifest reference: a tag or a digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reference {
    Tag(String),
    /// sha256 hex.
    Digest(String),
}

impl Reference {
    pub fn parse(s: &str) -> Option<Self> {
        if s.contains(':') {
            parse_digest(s).map(|h| Reference::Digest(h.to_string()))
        } else {
            valid_tag(s).then(|| Reference::Tag(s.to_string()))
        }
    }

    /// The stored path of this reference in image `name`.
    pub fn path(&self, name: &str) -> String {
        match self {
            Reference::Tag(t) => tag_path(name, t),
            Reference::Digest(h) => manifest_path(name, h),
        }
    }
}

pub fn blob_path(name: &str, hex: &str) -> String {
    format!("{name}{BLOBS}{hex}")
}

pub fn manifest_path(name: &str, hex: &str) -> String {
    format!("{name}{MANIFESTS}{hex}")
}

pub fn tag_path(name: &str, tag: &str) -> String {
    format!("{name}{TAGS}{tag}")
}

pub fn tags_prefix(name: &str) -> String {
    format!("{name}{TAGS}")
}

pub fn taglist_path(name: &str) -> String {
    format!("{name}{TAGLIST}")
}

/// Where a proxy caches the upstream's referrers index for subject `hex`.
pub fn referrers_path(name: &str, hex: &str) -> String {
    format!("{name}{REFERRERS}{hex}")
}

/// What a stored path is, with the image name it belongs to.
#[derive(Debug, PartialEq, Eq)]
enum Stored<'a> {
    Blob(&'a str, &'a str),
    Manifest(&'a str, &'a str),
    Tag(&'a str, &'a str),
    TagList(&'a str),
    Referrers(&'a str, &'a str),
}

fn classify(p: &str) -> Option<Stored<'_>> {
    if let Some(name) = p.strip_suffix(TAGLIST) {
        return Some(Stored::TagList(name));
    }
    let split = |marker: &str| {
        let i = p.find(marker)?;
        let rest = &p[i + marker.len()..];
        (!rest.contains('/')).then(|| (&p[..i], rest))
    };
    if let Some((n, h)) = split(BLOBS) {
        Some(Stored::Blob(n, h))
    } else if let Some((n, h)) = split(MANIFESTS) {
        Some(Stored::Manifest(n, h))
    } else if let Some((n, h)) = split(REFERRERS) {
        Some(Stored::Referrers(n, h))
    } else {
        split(TAGS).map(|(n, t)| Stored::Tag(n, t))
    }
}

/// What a client sent or an upstream served as a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub media_type: String,
    /// Blobs it needs (config and layers; foreign layers with `urls` excluded), sha256 hex.
    pub blobs: Vec<String>,
    /// Manifests an index lists, sha256 hex.
    pub manifests: Vec<String>,
    /// The manifest this one refers to (`subject`), sha256 hex.
    pub subject: Option<String>,
    /// `artifactType`, else the config's media type (image manifests).
    pub artifact_type: Option<String>,
    /// `annotations`, when it is a non-empty object.
    pub annotations: Option<Value>,
}

impl Manifest {
    pub fn is_index(&self) -> bool {
        self.media_type == OCI_INDEX || self.media_type == DOCKER_LIST
    }
}

/// The media type of a stored manifest: its `mediaType` field, else what its shape says.
pub fn media_type(data: &[u8]) -> String {
    let v: Value = serde_json::from_slice(data).unwrap_or(Value::Null);
    match v.get("mediaType").and_then(Value::as_str) {
        Some(m) => m.to_string(),
        None if v.get("manifests").is_some() => OCI_INDEX.into(),
        None => OCI_MANIFEST.into(),
    }
}

/// Parses and checks a pushed manifest. `content_type` is the request's
/// Content-Type; it decides the type when the document has no `mediaType`.
pub fn parse_manifest(data: &[u8], content_type: Option<&str>) -> Result<Manifest, String> {
    if data.len() > MAX_MANIFEST {
        return Err(format!("manifest larger than {MAX_MANIFEST} bytes"));
    }
    let v: Value = serde_json::from_slice(data).map_err(|e| format!("not JSON: {e}"))?;
    if v.get("schemaVersion").and_then(Value::as_i64) != Some(2) {
        return Err("schemaVersion must be 2".into());
    }
    let header = content_type
        .map(|c| c.split(';').next().unwrap_or_default().trim())
        .filter(|c| MANIFEST_TYPES.contains(c));
    let media_type = match (v.get("mediaType").and_then(Value::as_str), header) {
        (Some(m), Some(h)) if m != h => {
            return Err(format!("mediaType {m} does not match Content-Type {h}"));
        }
        (Some(m), _) => m.to_string(),
        (None, Some(h)) => h.to_string(),
        (None, None) if v.get("manifests").is_some() => OCI_INDEX.into(),
        (None, None) => OCI_MANIFEST.into(),
    };
    if !MANIFEST_TYPES.contains(&media_type.as_str()) {
        return Err(format!("unsupported manifest type {media_type}"));
    }
    let digest_of = |d: &Value| -> Result<String, String> {
        let s = d.get("digest").and_then(Value::as_str).unwrap_or_default();
        parse_digest(s)
            .map(str::to_string)
            .ok_or_else(|| format!("unsupported digest {s:?}"))
    };
    let list = |key: &str| {
        v.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let str_of = |d: Option<&Value>, key: &str| {
        d.and_then(|d| d.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let mut m = Manifest {
        subject: v.get("subject").map(digest_of).transpose()?,
        artifact_type: str_of(Some(&v), "artifactType"),
        annotations: v
            .get("annotations")
            .filter(|a| a.as_object().is_some_and(|o| !o.is_empty()))
            .cloned(),
        media_type,
        blobs: Vec::new(),
        manifests: Vec::new(),
    };
    if m.is_index() {
        for d in list("manifests") {
            m.manifests.push(digest_of(&d)?);
        }
    } else {
        let config = v.get("config").ok_or("manifest has no config")?;
        m.blobs.push(digest_of(config)?);
        if m.artifact_type.is_none() {
            m.artifact_type = str_of(Some(config), "mediaType");
        }
        for d in list("layers") {
            let foreign = d
                .get("urls")
                .and_then(Value::as_array)
                .is_some_and(|u| !u.is_empty());
            if !foreign {
                m.blobs.push(digest_of(&d)?);
            }
        }
    }
    Ok(m)
}

/// The descriptor a referrers index lists for manifest `hex`.
pub fn referrer(m: &Manifest, hex: &str, size: u64) -> Value {
    let mut d = serde_json::json!({
        "mediaType": m.media_type,
        "digest": format!("sha256:{hex}"),
        "size": size,
    });
    if let Some(t) = &m.artifact_type {
        d["artifactType"] = t.clone().into();
    }
    if let Some(a) = &m.annotations {
        d["annotations"] = a.clone();
    }
    d
}

/// An OCI image index listing `manifests`: the referrers API response.
pub fn referrers_index(manifests: Vec<Value>) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": OCI_INDEX,
        "manifests": manifests,
    }))
    .unwrap_or_default()
}

/// The descriptors of a referrers index (an upstream's answer).
pub fn referrers_of(data: &[u8]) -> anyhow::Result<Vec<Value>> {
    let v: Value = serde_json::from_slice(data)?;
    Ok(match v.get("manifests") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    })
}

/// `{"name", "tags"}` with the tags sorted and deduplicated.
pub fn tag_list(name: &str, mut tags: Vec<String>) -> Vec<u8> {
    tags.sort();
    tags.dedup();
    serde_json::to_vec(&serde_json::json!({ "name": name, "tags": tags })).unwrap_or_default()
}

/// The tags of a tag-list document (`tags` may be `null` upstream).
pub fn tags_of(data: &[u8]) -> anyhow::Result<Vec<String>> {
    let v: Value = serde_json::from_slice(data)?;
    Ok(v.get("tags")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default())
}

fn is_docker_hub(upstream_url: &str) -> bool {
    let host = upstream_url
        .split_once("://")
        .map_or(upstream_url, |(_, r)| r)
        .split(['/', ':'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        host.as_str(),
        "registry-1.docker.io" | "docker.io" | "index.docker.io" | "registry.hub.docker.com"
    )
}

pub struct Docker {
    rules: RuleSet,
}

impl Docker {
    pub fn new(rules: RuleSet) -> Self {
        Self { rules }
    }
}

#[async_trait]
impl Format for Docker {
    fn name(&self) -> &str {
        &self.rules.name
    }

    fn rules(&self) -> &RuleSet {
        &self.rules
    }

    fn package_of(&self, path: &str) -> Option<String> {
        let (Stored::Blob(image, _)
        | Stored::Manifest(image, _)
        | Stored::Tag(image, _)
        | Stored::TagList(image)
        | Stored::Referrers(image, _)) = classify(path)?;
        Some(image.into())
    }

    fn parse_coordinates(&self, path: &str) -> Option<Coordinates> {
        let Some(Stored::Tag(name, tag)) = classify(path) else {
            return None;
        };
        let (namespace, image) = name.rsplit_once('/').unwrap_or(("", name));
        Some(Coordinates {
            namespace: namespace.into(),
            name: image.into(),
            version: tag.into(),
        })
    }

    fn validates(&self, path: &str) -> bool {
        matches!(classify(path), Some(Stored::Manifest(..) | Stored::Tag(..)))
    }

    /// Plain uploads (`PUT /repository/...`, imports) must be real manifests.
    fn validate_upload(&self, _path: &str, data: &[u8]) -> Result<(), String> {
        parse_manifest(data, None).map(|_| ())
    }

    fn merge(&self, merger: &str, parts: &[Vec<u8>]) -> Option<anyhow::Result<Vec<u8>>> {
        if merger != "oci-tags" {
            return None;
        }
        Some((|| {
            let mut name = String::new();
            let mut tags = Vec::new();
            for p in parts {
                if name.is_empty() {
                    let v: Value = serde_json::from_slice(p)?;
                    name = v["name"].as_str().unwrap_or_default().to_string();
                }
                tags.extend(tags_of(p)?);
            }
            Ok(tag_list(&name, tags))
        })())
    }

    /// Keeps `<image>/_taglist.json` in step with the image's tags.
    async fn on_changed(&self, repo: &dyn RepoAccess, path: &str) -> anyhow::Result<()> {
        let name = match classify(path) {
            Some(Stored::Tag(name, _) | Stored::TagList(name)) => name,
            _ => return Ok(()),
        };
        let prefix = tags_prefix(name);
        let tags: Vec<String> = repo
            .list(&prefix)
            .await?
            .into_iter()
            .filter_map(|p| p.strip_prefix(&prefix).map(str::to_string))
            .filter(|t| !t.contains('/'))
            .collect();
        let list = taglist_path(name);
        if tags.is_empty() {
            return repo.delete(&list).await;
        }
        repo.write(&list, tag_list(name, tags)).await
    }

    fn content_sha256(&self, path: &str) -> Option<String> {
        match classify(path)? {
            Stored::Blob(_, h) | Stored::Manifest(_, h) => Some(h.to_string()),
            _ => None,
        }
    }

    fn upstream_request(&self, upstream_url: &str, path: &str) -> UpstreamRequest {
        let Some(stored) = classify(path) else {
            return UpstreamRequest {
                path: path.into(),
                headers: Vec::new(),
            };
        };
        let name = match stored {
            Stored::Blob(n, _)
            | Stored::Manifest(n, _)
            | Stored::Tag(n, _)
            | Stored::TagList(n)
            | Stored::Referrers(n, _) => n,
        };
        // Docker Hub keeps official images under `library/`.
        let name = if !name.contains('/') && is_docker_hub(upstream_url) {
            format!("library/{name}")
        } else {
            name.to_string()
        };
        let v2 = if upstream_url.trim_end_matches('/').ends_with("/v2") {
            ""
        } else {
            "v2/"
        };
        let accept = || vec![("accept".to_string(), MANIFEST_TYPES.join(", "))];
        let (rest, headers) = match stored {
            Stored::Blob(_, h) => (format!("blobs/sha256:{h}"), Vec::new()),
            Stored::Manifest(_, h) => (format!("manifests/sha256:{h}"), accept()),
            Stored::Tag(_, t) => (format!("manifests/{t}"), accept()),
            Stored::TagList(_) => ("tags/list".to_string(), Vec::new()),
            Stored::Referrers(_, h) => (
                format!("referrers/sha256:{h}"),
                vec![("accept".to_string(), OCI_INDEX.to_string())],
            ),
        };
        UpstreamRequest {
            path: format!("{v2}{name}/{rest}"),
            headers,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt() -> Docker {
        let y = crate::BUILTIN_RULES
            .iter()
            .find(|y| y.contains("name: docker"))
            .unwrap();
        Docker::new(RuleSet::parse(y).unwrap())
    }

    const H: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn names_tags_digests() {
        for ok in ["a", "library/alpine", "a.b/c_d/e__f/g---h", "x9/0y"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "", "A", "a/", "/a", "a//b", "-a", "a-", "a..b", "a___b", "_a", "a/_blobs",
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(valid_tag("v1.2.3-rc_1") && valid_tag("_x") && !valid_tag(".x") && !valid_tag(""));
        assert!(!valid_tag(&"a".repeat(129)));
        assert_eq!(parse_digest(&format!("sha256:{H}")), Some(H));
        assert_eq!(parse_digest(&format!("sha256:{}", H.to_uppercase())), None);
        assert_eq!(parse_digest("sha512:abc"), None);
        assert_eq!(
            Reference::parse("latest"),
            Some(Reference::Tag("latest".into()))
        );
        assert_eq!(
            Reference::parse(&format!("sha256:{H}")),
            Some(Reference::Digest(H.into()))
        );
        assert_eq!(Reference::parse("sha256:zz"), None);
    }

    #[test]
    fn layout_and_rules() {
        let f = fmt();
        let rules = f.rules();
        assert_eq!(rules.matches(&blob_path("a/b", H)).unwrap().rule_id, "blob");
        assert_eq!(
            rules.matches(&manifest_path("a", H)).unwrap().rule_id,
            "manifest"
        );
        assert_eq!(
            rules.matches(&tag_path("a", "latest")).unwrap().rule_id,
            "tag"
        );
        assert_eq!(
            rules
                .matches(&taglist_path("a/b"))
                .unwrap()
                .merge
                .as_deref(),
            Some("oci-tags")
        );
        assert!(rules.matches("a/b/c.txt").is_none());
        assert_eq!(f.content_sha256(&blob_path("a/b", H)).as_deref(), Some(H));
        assert_eq!(f.content_sha256(&tag_path("a", "x")), None);
        let c = f.parse_coordinates(&tag_path("team/app", "1.0")).unwrap();
        assert_eq!(
            (c.namespace.as_str(), c.name.as_str(), c.version.as_str()),
            ("team", "app", "1.0")
        );
    }

    #[test]
    fn upstream_requests() {
        let f = fmt();
        let hub = "https://registry-1.docker.io";
        let r = f.upstream_request(hub, &tag_path("alpine", "3"));
        assert_eq!(r.path, "v2/library/alpine/manifests/3");
        assert!(r.headers[0].1.contains(OCI_INDEX));
        assert_eq!(
            f.upstream_request(hub, &blob_path("bitnami/redis", H)).path,
            format!("v2/bitnami/redis/blobs/sha256:{H}")
        );
        assert_eq!(
            f.upstream_request("https://ghcr.io/", &manifest_path("app", H))
                .path,
            format!("v2/app/manifests/sha256:{H}")
        );
        assert_eq!(
            f.upstream_request("http://h:5000/v2/", &taglist_path("a/b"))
                .path,
            "a/b/tags/list"
        );
        let r = f.upstream_request(hub, &referrers_path("alpine", H));
        assert_eq!(r.path, format!("v2/library/alpine/referrers/sha256:{H}"));
        assert_eq!(r.headers[0].1, OCI_INDEX);
        assert_eq!(
            f.rules()
                .matches(&referrers_path("a/b", H))
                .unwrap()
                .rule_id,
            "referrers"
        );
    }

    #[test]
    fn referrers() {
        let sbom = format!(
            r#"{{"schemaVersion":2,"mediaType":"{OCI_MANIFEST}","artifactType":"application/spdx+json",
               "config":{{"mediaType":"application/vnd.oci.empty.v1+json","digest":"sha256:{H}"}},
               "layers":[],"subject":{{"mediaType":"{OCI_MANIFEST}","digest":"sha256:{H}","size":1}},
               "annotations":{{"org.example":"x"}}}}"#
        );
        let m = parse_manifest(sbom.as_bytes(), None).unwrap();
        assert_eq!(m.subject.as_deref(), Some(H));
        assert_eq!(m.artifact_type.as_deref(), Some("application/spdx+json"));
        let d = referrer(&m, H, 7);
        assert_eq!(d["annotations"]["org.example"], "x");
        assert_eq!(d["size"], 7);
        // Without artifactType, the config's media type stands in.
        let sig = format!(
            r#"{{"schemaVersion":2,"config":{{"mediaType":"application/vnd.dev.cosign","digest":"sha256:{H}"}},"layers":[]}}"#
        );
        let m = parse_manifest(sig.as_bytes(), None).unwrap();
        assert_eq!(
            m.artifact_type.as_deref(),
            Some("application/vnd.dev.cosign")
        );
        assert!(m.subject.is_none() && m.annotations.is_none());
        let bad =
            r#"{"schemaVersion":2,"config":{"digest":"sha256:x"},"subject":{"digest":"md5:1"}}"#;
        assert!(parse_manifest(bad.as_bytes(), None).is_err());
        let idx = referrers_index(vec![d]);
        assert_eq!(referrers_of(&idx).unwrap().len(), 1);
        assert!(referrers_of(b"{}").unwrap().is_empty());
    }

    #[test]
    fn manifests() {
        let m = format!(
            r#"{{"schemaVersion":2,"mediaType":"{DOCKER_MANIFEST}","config":{{"digest":"sha256:{H}"}},
               "layers":[{{"digest":"sha256:{H}"}},{{"digest":"sha256:{}","urls":["http://x"]}}]}}"#,
            "f".repeat(64)
        );
        let p = parse_manifest(m.as_bytes(), None).unwrap();
        assert_eq!((p.media_type.as_str(), p.blobs.len()), (DOCKER_MANIFEST, 2));
        assert!(parse_manifest(m.as_bytes(), Some(OCI_MANIFEST)).is_err());
        let idx = format!(r#"{{"schemaVersion":2,"manifests":[{{"digest":"sha256:{H}"}}]}}"#);
        let p = parse_manifest(idx.as_bytes(), None).unwrap();
        assert!(p.is_index() && p.manifests == vec![H.to_string()]);
        assert_eq!(
            parse_manifest(idx.as_bytes(), Some(DOCKER_LIST))
                .unwrap()
                .media_type,
            DOCKER_LIST
        );
        assert_eq!(media_type(idx.as_bytes()), OCI_INDEX);
        assert!(parse_manifest(br#"{"schemaVersion":1}"#, None).is_err());
        assert!(
            parse_manifest(br#"{"schemaVersion":2,"config":{"digest":"md5:x"}}"#, None).is_err()
        );
    }

    #[test]
    fn merges_tags() {
        let f = fmt();
        let a = tag_list("x", vec!["b".into(), "a".into()]);
        let b = br#"{"name":"library/x","tags":["c","a"]}"#.to_vec();
        let n = br#"{"name":"x","tags":null}"#.to_vec();
        let out = f.merge("oci-tags", &[a, b, n]).unwrap().unwrap();
        assert_eq!(tags_of(&out).unwrap(), ["a", "b", "c"]);
    }
}
