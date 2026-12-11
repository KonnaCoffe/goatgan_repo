//! Repository formats: a YAML rule set plus Rust hooks for what rules cannot
//! express (metadata merging and regeneration, upload validation, synthesized
//! checksums). Formats never touch HTTP or the database directly.

use std::collections::HashSet;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use goatgan_rules::RuleSet;
use tokio::io::AsyncRead;

pub mod cargo;
pub mod docker;
pub mod go;
pub mod helm;
pub mod maven;
pub mod mcp_registry;
pub mod npm;
pub mod nuget;
pub mod project;
pub mod pypi;
pub mod skill;

pub type Reader = Pin<Box<dyn AsyncRead + Send>>;

/// Identifies a component for browsing and search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coordinates {
    pub namespace: String,
    pub name: String,
    pub version: String,
}

/// One timestamped build of a snapshot version, for cleanup policies that
/// keep only the newest builds ([`Format::snapshot_build`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotBuild {
    /// The snapshot version the build belongs to (its folder), e.g. `com/acme/lib/1.0-SNAPSHOT`.
    pub series: String,
    /// Sorts newer builds after older ones within a series.
    pub build: String,
}

/// Lets hooks read and write a hosted repository without re-triggering hooks.
#[async_trait]
pub trait RepoAccess: Send + Sync {
    async fn list(&self, prefix: &str) -> anyhow::Result<Vec<String>>;
    async fn read(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>>;
    async fn write(&self, path: &str, data: Vec<u8>) -> anyhow::Result<()>;
    async fn delete(&self, path: &str) -> anyhow::Result<()>;

    /// [`RepoAccess::read`] for files of at most `max` bytes: a larger file
    /// is `None`, like a missing one.
    async fn read_at_most(&self, path: &str, max: u64) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.read(path).await?.filter(|b| b.len() as u64 <= max))
    }

    /// Whether a path is stored, without reading it.
    async fn exists(&self, path: &str) -> anyhow::Result<bool> {
        Ok(self.read(path).await?.is_some())
    }

    /// Stores the contents of a local file (for packages too large to hold in memory).
    async fn write_file(&self, path: &str, file: &Path) -> anyhow::Result<()> {
        self.write(path, tokio::fs::read(file).await?).await
    }
}

/// Reads a path through the full repository pipeline (cache, upstream fetch,
/// group merge), the way a client GET would. `Ok(None)` = not found.
#[async_trait]
pub trait Resolver: Send + Sync {
    async fn get(&self, asset_path: &str) -> anyhow::Result<Option<Vec<u8>>>;
}

/// A client request a format may answer itself (NuGet push, service index, ...).
pub struct Request<'a> {
    pub method: &'a str,
    /// Request path below `/repository/{repo}/`, before [`Format::asset_path`].
    pub path: &'a str,
    pub query: &'a str,
    /// Header names are lowercase.
    pub headers: &'a [(String, String)],
    /// The request body, spooled to a file (hosted write requests only).
    pub body: Option<&'a Path>,
    /// Externally visible origin, e.g. `https://pkg.example.com`.
    pub base_url: &'a str,
    pub repo_name: &'a str,
    /// Repository kind: `hosted`, `proxy` or `group`.
    pub kind: &'a str,
    /// `""` for anonymous callers.
    pub username: &'a str,
    /// Scratch directory on the data volume.
    pub tmp_dir: &'a Path,
    /// Direct access to a hosted repository (write requests run under its lock).
    pub repo: Option<&'a dyn RepoAccess>,
    pub get: &'a dyn Resolver,
}

impl Request<'_> {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A fully formed answer to an intercepted request.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json(status: u16, v: &serde_json::Value) -> Self {
        Response {
            status,
            content_type: "application/json".into(),
            body: serde_json::to_vec(v).unwrap_or_default(),
        }
    }

    pub fn text(status: u16, msg: impl Into<String>) -> Self {
        Response {
            status,
            content_type: "text/plain; charset=utf-8".into(),
            body: msg.into().into_bytes(),
        }
    }
}

/// What to ask an upstream for a stored asset (see [`Format::upstream_request`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamRequest {
    /// Path below the upstream URL.
    pub path: String,
    /// Extra request headers.
    pub headers: Vec<(String, String)>,
}

/// Opens another path of the same repository (used to synthesize checksums).
#[async_trait]
pub trait Opener: Send + Sync {
    async fn open(&self, path: &str) -> Option<Reader>;
}

#[async_trait]
pub trait Format: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn rules(&self) -> &RuleSet;

    /// Whether a repository of this format may be a proxy.
    fn proxyable(&self) -> bool {
        true
    }

    /// Stored paths that may not sit next to this one: an upload is refused
    /// (409) while one of them is stored (a skill version's zip and tar.gz).
    fn exclusive_with(&self, _path: &str) -> Vec<String> {
        Vec::new()
    }

    fn parse_coordinates(&self, _path: &str) -> Option<Coordinates> {
        None
    }

    /// A project's key from its coordinates (see [`project::Indexed::key`]).
    fn project_key(&self, namespace: &str, name: &str) -> String {
        if namespace.is_empty() {
            name.to_string()
        } else {
            format!("{namespace}/{name}")
        }
    }

    /// The project ([`project::Indexed::key`]) a stored path belongs to, its
    /// documents and checksums included. `None` = the format cannot tell.
    fn package_of(&self, path: &str) -> Option<String> {
        self.index_file(path, None).map(|i| i.key)
    }

    /// Orders two versions of one project; `None` = the format has no order
    /// (Docker tags), so the newest stored one counts as the latest.
    fn version_order(&self) -> Option<fn(&str, &str) -> std::cmp::Ordering> {
        None
    }

    /// Whether [`Format::index_file`] reads this file's contents (descriptors
    /// such as a POM or a packument). The server reads at most
    /// [`project::MAX_DESCRIPTOR`] bytes; larger files are indexed without them.
    fn describes(&self, _path: &str) -> bool {
        false
    }

    /// Which project (and version) a stored file belongs to. `data` is the
    /// file when [`Format::describes`] it. Default: versioned files from
    /// [`Format::parse_coordinates`].
    fn index_file(&self, path: &str, _data: Option<&[u8]>) -> Option<project::Indexed> {
        let c = self.parse_coordinates(path)?;
        Some(project::Indexed {
            key: self.project_key(&c.namespace, &c.name),
            scope: c.namespace,
            name: c.name,
            version: Some(c.version),
            info: None,
        })
    }

    /// Whether `validate_upload` wants to see this upload (it is then read into memory).
    fn validates(&self, _path: &str) -> bool {
        false
    }

    fn validate_upload(&self, _path: &str, _data: &[u8]) -> Result<(), String> {
        Ok(())
    }

    /// Checks an uploaded checksum file (`data`, at most its first few KiB)
    /// against the stored file it describes. `None` = not a checksum this
    /// format checks, or that file is not stored, so the upload is kept as
    /// is. `Some(Ok)` = it matches: the server drops the upload and answers
    /// with its own ([`Format::synthesize`]). `Some(Err)` = it does not (400).
    async fn verify_checksum(
        &self,
        _path: &str,
        _data: &[u8],
        _open: &dyn Opener,
    ) -> Option<Result<(), String>> {
        None
    }

    /// Merges group members' documents with the merger named by a rule.
    /// `None` = the format has no merger of that name (first hit wins).
    fn merge(&self, _merger: &str, _parts: &[Vec<u8>]) -> Option<anyhow::Result<Vec<u8>>> {
        None
    }

    /// Produces a response for a path that has no stored asset.
    async fn synthesize(&self, _path: &str, _open: &dyn Opener) -> Option<(Vec<u8>, &'static str)> {
        None
    }

    /// Whether a hosted repository builds this file itself in [`Format::on_changed`]
    /// (maven-metadata.xml, NuGet's index.json). Bundle imports into hosted
    /// repositories skip such files and let the hook rebuild them.
    fn regenerated(&self, _path: &str) -> bool {
        false
    }

    /// The snapshot build a stored file (or its checksum) belongs to. Formats
    /// without timestamped snapshot builds return `None`.
    fn snapshot_build(&self, _path: &str) -> Option<SnapshotBuild> {
        None
    }

    /// Runs after a hosted asset was written or deleted.
    async fn on_changed(&self, _repo: &dyn RepoAccess, _path: &str) -> anyhow::Result<()> {
        Ok(())
    }

    /// Maps a request path to the stored asset path (NuGet serves the flat
    /// container under `v3/flatcontainer/` and stores it lowercase at the root).
    fn asset_path(&self, req_path: &str) -> String {
        req_path.to_string()
    }

    /// Maps a stored asset path to the path the upstream registry serves it at
    /// (npm stores `name/packument.json` for upstream `/name`).
    fn upstream_path(&self, asset_path: &str) -> String {
        asset_path.to_string()
    }

    /// The base URL an asset is fetched from, given the repository's upstream
    /// URL (Cargo downloads live on another host than the index).
    fn upstream_base(&self, upstream: &str, _asset_path: &str) -> String {
        upstream.to_string()
    }

    /// The full upstream request for a stored asset, for formats whose upstream
    /// path depends on the registry or needs headers (Docker Hub's `library/`
    /// prefix, manifest `Accept`). Default: [`Format::upstream_path`], no headers.
    fn upstream_request(&self, _upstream_url: &str, asset_path: &str) -> UpstreamRequest {
        UpstreamRequest {
            path: self.upstream_path(asset_path),
            headers: Vec::new(),
        }
    }

    /// The sha256 (hex) a content-addressed path must hold (OCI blobs and
    /// manifests). Uploads and upstream responses that hash differently are rejected.
    fn content_sha256(&self, _asset_path: &str) -> Option<String> {
        None
    }

    /// Whether an upstream document is adjusted before it is cached (see [`Format::adopt`]).
    fn adopts(&self, _asset_path: &str) -> bool {
        false
    }

    /// Adjusts an upstream document before it is cached, given the
    /// repository's upstream URL (PyPI turns file URLs into repository
    /// paths, so group members' documents merge and the files come through here).
    fn adopt(&self, _asset_path: &str, _upstream: &str, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        Ok(data.to_vec())
    }

    /// Whether a stored document is adjusted when served (see [`Format::rewrite`]).
    fn rewrites(&self, _asset_path: &str) -> bool {
        false
    }

    /// Adjusts a stored document for this server (npm points tarball URLs here).
    fn rewrite(&self, data: &[u8], _repo_name: &str, _base_url: &str) -> anyhow::Result<Vec<u8>> {
        Ok(data.to_vec())
    }

    /// The folder holding the files a stored document lists (npm: a
    /// packument's tarballs under `<package>/-/`), for documents that can
    /// name files this repository does not hold. See [`Format::prune`].
    fn listed_files(&self, _asset_path: &str) -> Option<String> {
        None
    }

    /// Drops the entries of a document whose files are not stored. `present`
    /// holds the file names (last path segment) found in the folder from
    /// [`Format::listed_files`]. `Ok(None)` = nothing to drop.
    fn prune(&self, _data: &[u8], _present: &HashSet<String>) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }

    /// Read-only discovery documents that clients fetch before they
    /// authenticate. Must never cover package content or secrets.
    fn public_path(&self, _req_path: &str) -> bool {
        false
    }

    /// Whether the format answers some requests itself. The server then trims
    /// one trailing `/` (protocol clients append it) and calls [`Format::intercept`] first.
    fn intercepts(&self) -> bool {
        false
    }

    /// Answers a request outside the generic "file at a path" model.
    /// `Ok(None)` falls through to the generic pipeline.
    async fn intercept(&self, _req: &Request<'_>) -> anyhow::Result<Option<Response>> {
        Ok(None)
    }
}

/// A format driven purely by its rule set (raw files).
pub struct Generic {
    rules: RuleSet,
}

impl Generic {
    pub fn new(rules: RuleSet) -> Self {
        Self { rules }
    }
}

impl Format for Generic {
    fn name(&self) -> &str {
        &self.rules.name
    }
    fn rules(&self) -> &RuleSet {
        &self.rules
    }
}

pub const BUILTIN_RULES: &[&str] = &[
    include_str!("../../../formats/cargo.yaml"),
    include_str!("../../../formats/maven2.yaml"),
    include_str!("../../../formats/npm.yaml"),
    include_str!("../../../formats/nuget.yaml"),
    include_str!("../../../formats/raw.yaml"),
    include_str!("../../../formats/docker.yaml"),
    include_str!("../../../formats/skill.yaml"),
    include_str!("../../../formats/pypi.yaml"),
    include_str!("../../../formats/go.yaml"),
    include_str!("../../../formats/helm.yaml"),
    include_str!("../../../formats/mcp-registry.yaml"),
];

/// Builds a format from its (possibly user-supplied) rule set.
pub fn build(rules: RuleSet) -> Arc<dyn Format> {
    match rules.name.as_str() {
        "cargo" => Arc::new(cargo::Cargo::new(rules)),
        "docker" => Arc::new(docker::Docker::new(rules)),
        "go" => Arc::new(go::GoModules::new(rules)),
        "helm" => Arc::new(helm::Helm::new(rules)),
        "mcp-registry" => Arc::new(mcp_registry::McpRegistry::new(rules)),
        "maven2" => Arc::new(maven::Maven::new(rules)),
        "npm" => Arc::new(npm::Npm::new(rules)),
        "nuget" => Arc::new(nuget::NuGet::new(rules)),
        "pypi" => Arc::new(pypi::Pypi::new(rules)),
        "skill" => Arc::new(skill::Skill::new(rules)),
        _ => Arc::new(Generic::new(rules)),
    }
}
