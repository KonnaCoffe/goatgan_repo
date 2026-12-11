//! Repository semantics: hosted storage, proxy caching, group resolution.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, Weak};

use async_trait::async_trait;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{Stream, StreamExt};
use goatgan_formats::{Format, Opener, Reader, RepoAccess};
use goatgan_rules::{Override, Policy, RuleSet, Ttl};
use goatgan_storage::BlobStore;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::{RepoKind, RepoSettings};
use crate::db::{now_unix, Asset, Db, NewAsset};
use crate::events::{Events, Outcome, Topic};
use crate::network::Network;

mod bundle;
mod cargo;
mod cleanup;
mod docs;
mod gc;
mod intercept;
mod members;
mod npm_search;
mod projects;
mod stores;
pub(crate) mod upstream;
mod verify;
pub use bundle::Site;
pub use cleanup::{check_policy as cleanup_check, CleanupPlan, CleanupReport};
pub use docs::DocCache;
pub use gc::{GcOptions, GcReport};
pub use intercept::{Incoming, MAX_BODY};
pub use stores::Stores;
pub use verify::{BadBlob, VerifyReport};
mod oci;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not found")]
    NotFound,
    /// The upstream failed. What went wrong is logged, not told to the client:
    /// it names the upstream address.
    #[error("upstream unavailable")]
    Upstream,
    #[error("repository does not allow updating this asset")]
    RedeployDenied,
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("repository is read-only")]
    ReadOnly,
    /// A rule's `requireToken` refused a password login.
    #[error("{0}")]
    TokenRequired(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<goatgan_storage::Error> for Error {
    fn from(e: goatgan_storage::Error) -> Self {
        match e {
            goatgan_storage::Error::NotFound => Error::NotFound,
            e => Error::Internal(e.into()),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub struct Repo {
    pub id: i64,
    pub name: String,
    pub kind: RepoKind,
    /// The named storage that holds its files (`storages` in the config).
    pub storage: String,
    pub format: Arc<dyn Format>,
    /// The format's rules with this repository's overrides applied.
    pub rules: RuleSet,
    pub settings: RepoSettings,
    pub created_at: i64,
    /// A disabled repository refuses every request.
    pub active: bool,
}

impl Repo {
    /// Builds a repository from its stored definition, applying rule overrides.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: i64,
        name: String,
        kind: RepoKind,
        storage: String,
        format: Arc<dyn Format>,
        settings: RepoSettings,
        created_at: i64,
        active: bool,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            kind != RepoKind::Proxy || format.proxyable(),
            "{} repositories are hosted or group, not proxy",
            format.name()
        );
        let rules = format
            .rules()
            .with_overrides(&parse_overrides(&settings)?)?;
        Ok(Self {
            id,
            name,
            kind,
            storage,
            format,
            rules,
            settings,
            created_at,
            active,
        })
    }
}

/// `ruleOverrides` as stored (JSON values) → typed overrides.
pub fn parse_overrides(s: &RepoSettings) -> anyhow::Result<HashMap<String, Override>> {
    s.rule_overrides
        .iter()
        .map(|(k, v)| {
            let o = serde_json::from_value(v.clone())
                .map_err(|e| anyhow::anyhow!("ruleOverrides.{k}: {e}"))?;
            Ok((k.clone(), o))
        })
        .collect()
}

pub enum Body {
    Blob(goatgan_storage::BlobReader),
    Bytes(Bytes),
}

/// A resolved asset ready to be served.
pub struct Served {
    pub content_type: String,
    pub size: u64,
    pub sha256: Option<String>,
    /// The storage a `Body::Blob` comes from, for ranged reads by `sha256`.
    pub store: Option<Arc<dyn BlobStore>>,
    pub body: Body,
    /// Where the bytes came from, for the console.
    pub outcome: Outcome,
    /// The group member that answered, when served through a group.
    pub via: Option<String>,
}

impl Served {
    fn bytes(data: Vec<u8>, content_type: &str) -> Self {
        Served {
            content_type: content_type.into(),
            size: data.len() as u64,
            sha256: Some(hex::encode(Sha256::digest(&data))),
            store: None,
            body: Body::Bytes(data.into()),
            outcome: Outcome::Hit,
            via: None,
        }
    }

    fn with(mut self, outcome: Outcome) -> Self {
        self.outcome = outcome;
        self
    }

    pub async fn into_bytes(self) -> Result<Vec<u8>> {
        match self.body {
            Body::Bytes(b) => Ok(b.into()),
            Body::Blob(mut r) => {
                let mut out = Vec::with_capacity(self.size as usize);
                r.read_to_end(&mut out).await.map_err(anyhow::Error::from)?;
                Ok(out)
            }
        }
    }
}

/// Where a response built from several reads came from, for the console: the
/// most telling outcome (stale over fetch over hit) and the member behind it.
#[derive(Debug, Default, Clone)]
pub struct Origin {
    pub outcome: Option<Outcome>,
    pub via: Option<String>,
}

impl Origin {
    pub fn absorb(&mut self, outcome: Outcome, via: Option<&str>) {
        let rank = |o: Outcome| match o {
            Outcome::Stale => 3,
            Outcome::Fetch => 2,
            Outcome::Hit => 1,
            _ => 0,
        };
        if self.outcome.is_none_or(|o| rank(outcome) > rank(o)) {
            self.outcome = Some(outcome);
            self.via = via.map(str::to_string);
        }
    }
}

/// Async mutexes keyed by string, dropped when unused.
#[derive(Default)]
struct KeyedLocks(Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>);

impl KeyedLocks {
    fn get(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut m = self.0.lock().unwrap();
        if let Some(l) = m.get(key).and_then(Weak::upgrade) {
            return l;
        }
        if m.len() > 1024 {
            m.retain(|_, w| w.strong_count() > 0);
        }
        let l = Arc::new(tokio::sync::Mutex::new(()));
        m.insert(key.to_string(), Arc::downgrade(&l));
        l
    }
}

pub struct Service {
    pub db: Db,
    /// Blob storages by name; a repository uses the one it names.
    pub stores: Stores,
    /// Spool files for uploads and imports, handed to `put_file` when complete.
    spool_dir: PathBuf,
    pub net: Arc<Network>,
    pub events: Arc<Events>,
    pub jobs: Arc<crate::jobs::Jobs>,
    pub uploads: crate::uploads::Uploads,
    http: reqwest::Client,
    repos: RwLock<HashMap<String, Arc<Repo>>>,
    formats: RwLock<HashMap<String, Arc<dyn Format>>>,
    /// Serializes repository create/update/delete (name and membership checks).
    pub admin_lock: tokio::sync::Mutex<()>,
    /// Serializes changes per hosted repository: metadata is regenerated from
    /// the stored files, so concurrent writers could otherwise lose a version.
    repo_locks: KeyedLocks,
    /// One upstream fetch per (repository, path) at a time.
    fetch_locks: KeyedLocks,
    /// Orders "store blob + add reference" against "drop reference + delete
    /// blob", so a deduplicated blob is never deleted under a new reference.
    blob_lock: tokio::sync::Mutex<()>,
    /// Where this server keeps its data and how it calls itself (bundles).
    site: std::sync::OnceLock<Site>,
    /// Download times not yet written, last cleanup and GC runs.
    pub maintenance: crate::maintenance::Maintenance,
    /// Pruned, rewritten and merged documents by the content they came from.
    docs: DocCache,
    /// Failed password logins, console and Basic alike.
    pub logins: crate::throttle::Limiter,
    /// Password rules, reset mail and the setup page.
    pub accounts: crate::account::Accounts,
    /// The key for kept token values.
    pub vault: crate::token_vault::Vault,
    /// `server.listen` and `server.baseUrl` in effect.
    pub endpoint: crate::endpoint::Endpoint,
}

/// The largest file a format checks on upload: it is read into memory.
const MAX_VALIDATED: u64 = 16 << 20;
/// Largest upstream document a format adjusts before caching ([`goatgan_formats::Format::adopt`]).
const MAX_ADOPTED: u64 = 64 << 20;

/// The longest stored path, in characters. Every database keeps it in its
/// unique keys (MySQL 3072 bytes, SQL Server 1700), so it holds on SQLite
/// too and moving to another database never meets a longer one.
pub const MAX_PATH_CHARS: usize = 760;

/// Rejects empty, absolute, traversal, overlong and odd paths.
pub fn valid_path(p: &str) -> bool {
    !p.is_empty()
        && p.chars().count() <= MAX_PATH_CHARS
        && !p.contains(['\\', '\0'])
        // MySQL, MariaDB and SQL Server compare `a ` and `a` as equal.
        && !p.ends_with(' ')
        && p.split('/').all(|s| !s.is_empty() && s != "." && s != "..")
}

/// The stored type of a file, by extension: a table of artifact types first,
/// then a copy of the built-in table of Go's `mime` package.
pub fn content_type(p: &str) -> &'static str {
    let ext = p
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pom" | "xml" => "application/xml",
        "jar" | "war" | "ear" => "application/java-archive",
        "module" | "json" => "application/json",
        "sha1" | "md5" | "sha256" | "sha512" | "asc" | "txt" => "text/plain",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "htm" | "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// `a/b/c` → `a/b`, `a` → ``.
fn parent(p: &str) -> &str {
    p.rsplit_once('/').map_or("", |(d, _)| d)
}

fn strip_ext(p: &str) -> &str {
    match p.rfind('.') {
        Some(i) if !p[i..].contains('/') => &p[..i],
        _ => p,
    }
}

impl Service {
    /// Where to put temporary files that may later go to [`BlobStore::put_file`].
    pub fn spool_dir(&self) -> &Path {
        &self.spool_dir
    }

    pub fn new(
        db: Db,
        stores: Stores,
        spool_dir: PathBuf,
        net: Arc<Network>,
        events: Arc<Events>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            uploads: crate::uploads::Uploads::new(spool_dir.clone()),
            db,
            stores,
            spool_dir,
            net,
            jobs: Arc::new(crate::jobs::Jobs::new(events.clone())),
            events,
            http,
            repos: RwLock::default(),
            formats: RwLock::default(),
            admin_lock: tokio::sync::Mutex::new(()),
            repo_locks: KeyedLocks::default(),
            fetch_locks: KeyedLocks::default(),
            blob_lock: tokio::sync::Mutex::new(()),
            site: std::sync::OnceLock::new(),
            maintenance: Default::default(),
            docs: DocCache::default(),
            logins: crate::throttle::Limiter::default(),
            accounts: Default::default(),
            vault: Default::default(),
            endpoint: Default::default(),
        }
    }

    /// The storage of `r`'s files.
    pub fn blobs_of(&self, r: &Repo) -> Arc<dyn BlobStore> {
        self.stores.get(&r.storage)
    }

    /// The storage of the repository with id `repo_id` (an asset's).
    pub fn blobs_of_id(&self, repo_id: i64) -> Arc<dyn BlobStore> {
        let storage = self
            .repos
            .read()
            .unwrap()
            .values()
            .find(|r| r.id == repo_id)
            .map(|r| r.storage.clone());
        self.stores
            .get(storage.as_deref().unwrap_or(crate::config::DEFAULT_STORAGE))
    }

    pub fn set_repos(&self, repos: Vec<Repo>) {
        *self.repos.write().unwrap() = repos
            .into_iter()
            .map(|r| (r.name.clone(), Arc::new(r)))
            .collect();
    }

    /// Adds or replaces one repository. Requests already holding the old
    /// definition finish with it.
    pub fn put_repo(&self, r: Repo) -> Arc<Repo> {
        let r = Arc::new(r);
        self.repos
            .write()
            .unwrap()
            .insert(r.name.clone(), r.clone());
        r
    }

    pub fn remove_repo(&self, name: &str) -> Option<Arc<Repo>> {
        self.repos.write().unwrap().remove(name)
    }

    pub fn set_formats(&self, formats: HashMap<String, Arc<dyn Format>>) {
        *self.formats.write().unwrap() = formats;
    }

    pub fn format(&self, name: &str) -> Option<Arc<dyn Format>> {
        self.formats.read().unwrap().get(name).cloned()
    }

    /// Names of the loaded formats, sorted (the console's "new repository" choices).
    pub fn format_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.formats.read().unwrap().keys().cloned().collect();
        v.sort();
        v
    }

    pub fn repo(&self, name: &str) -> Option<Arc<Repo>> {
        self.repos.read().unwrap().get(name).cloned()
    }

    pub fn repos(&self) -> Vec<Arc<Repo>> {
        let mut v: Vec<_> = self.repos.read().unwrap().values().cloned().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// Writes an audit record and tells the console about it. Failures are
    /// logged, not returned: the action itself already happened.
    pub async fn audit(&self, username: &str, action: &str, target: &str) {
        match self.db.audit(username, action, target).await {
            Ok(entry) => self.events.publish(Topic::Audit, entry),
            Err(e) => tracing::error!(err = %e, action, target, "audit log write failed"),
        }
    }

    // ---- reads ----

    pub async fn get(&self, r: &Arc<Repo>, p: &str) -> Result<Served> {
        if !valid_path(p) {
            return Err(Error::NotFound);
        }
        self.get_in(r.clone(), p.to_string(), Vec::new(), false)
            .await
    }

    fn get_in(
        &self,
        r: Arc<Repo>,
        p: String,
        visited: Vec<String>,
        private: bool,
    ) -> BoxFuture<'_, Result<Served>> {
        Box::pin(async move {
            let Some(pol) = r.rules.matches(&p) else {
                return Err(Error::NotFound);
            };
            match r.kind {
                RepoKind::Hosted => {
                    let s = self.hosted_get(&r, &p).await?;
                    self.pruned(&r, &p, s).await
                }
                // An earlier hosted member of the group holds this package.
                RepoKind::Proxy if private => Err(Error::NotFound),
                RepoKind::Proxy => {
                    let s = self.proxy_get(&r, &p, &pol).await?;
                    self.pruned(&r, &p, s).await
                }
                RepoKind::Group => self.group_get(r, p, visited, private).await,
            }
        })
    }

    async fn open_asset(&self, a: &Asset) -> Result<Served> {
        let store = self.blobs_of_id(a.repo_id);
        let reader = store.open(&a.blob_sha256).await.inspect_err(|_| {
            tracing::error!(path = %a.path, sha256 = %a.blob_sha256, "blob missing for asset");
        })?;
        self.maintenance.access.touch(a.id);
        Ok(Served {
            content_type: a.content_type.clone(),
            size: a.size as u64,
            sha256: Some(a.blob_sha256.clone()),
            store: Some(store),
            body: Body::Blob(reader),
            outcome: Outcome::Hit,
            via: None,
        })
    }

    async fn hosted_get(&self, r: &Arc<Repo>, p: &str) -> Result<Served> {
        if let Some(a) = self.db.get_asset(r.id, p).await? {
            return self.open_asset(&a).await;
        }
        let opener = StoredOpener {
            svc: self,
            repo_id: r.id,
        };
        match r.format.synthesize(p, &opener).await {
            Some((data, ct)) => Ok(Served::bytes(data, ct)),
            None => Err(Error::NotFound),
        }
    }

    /// When a freshly fetched asset must be revalidated (None = never).
    fn expiry(&self, r: &Repo, p: &str, pol: &Policy) -> Option<i64> {
        let mut ttl = pol.ttl;
        let mut path = p;
        for _ in 0..3 {
            if ttl != Ttl::Inherit {
                break;
            }
            path = strip_ext(path);
            match r.rules.matches(path) {
                Some(base) => ttl = base.ttl,
                None => break,
            }
        }
        match ttl {
            Ttl::For(d) => Some(now_unix() + d.as_secs() as i64),
            _ => None,
        }
    }

    async fn proxy_get(&self, r: &Arc<Repo>, p: &str, pol: &Policy) -> Result<Served> {
        let now = now_unix();
        let cached = self.db.get_asset(r.id, p).await?;
        if let Some(a) = cached.as_ref().filter(|a| !a.expired(now)) {
            return self.open_asset(a).await;
        }
        if self.db.is_negative(r.id, p, now).await? {
            return Err(Error::NotFound);
        }
        if self.net.offline() {
            // Offline: any cached copy beats nothing.
            return match cached {
                Some(a) => Ok(self.open_asset(&a).await?.with(Outcome::Stale)),
                None => Err(Error::NotFound),
            };
        }

        let lock = self.fetch_locks.get(&format!("{}\0{p}", r.id));
        let _guard = lock.lock().await;
        // Another request may have fetched it while we waited.
        let cached = self.db.get_asset(r.id, p).await?;
        if let Some(a) = cached.as_ref().filter(|a| !a.expired(now_unix())) {
            return self.open_asset(a).await;
        }

        match self.fetch(r, p, pol, cached.as_ref()).await {
            Ok(Some(a)) => Ok(self.open_asset(&a).await?.with(Outcome::Fetch)),
            Ok(None) => Err(Error::NotFound),
            Err(e) => match cached {
                Some(a) if pol.serve_stale_on_error => {
                    tracing::warn!(repo = %r.name, path = p, err = %e, "serving stale cache after upstream error");
                    Ok(self.open_asset(&a).await?.with(Outcome::Stale))
                }
                _ => {
                    tracing::warn!(repo = %r.name, path = p, err = %format_args!("{e:#}"), "upstream fetch failed");
                    Err(Error::Upstream)
                }
            },
        }
    }

    /// Fetches from upstream and caches. Ok(None) = upstream says not found.
    /// The request carries no trace context: upstreams are often public.
    #[tracing::instrument(
        name = "upstream.fetch",
        skip_all,
        fields(otel.kind = "client", goatgan.repo = %r.name, path = p)
    )]
    async fn fetch(
        &self,
        r: &Repo,
        p: &str,
        pol: &Policy,
        cached: Option<&Asset>,
    ) -> anyhow::Result<Option<Asset>> {
        let up = r
            .settings
            .proxy
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("repository {} has no proxy settings", r.name))?;
        let ureq = r.format.upstream_request(&up.url, p);
        let base = r.format.upstream_base(&up.url, p);
        let url = upstream_url(&base, &ureq.path)?;
        let mut req = self
            .http
            .get(url)
            .header("User-Agent", concat!("goatgan/", env!("CARGO_PKG_VERSION")));
        if !up.token.is_empty() {
            req = req.bearer_auth(&up.token);
        } else if !up.username.is_empty() {
            req = req.basic_auth(&up.username, Some(&up.password));
        }
        if let Some(a) = cached {
            if !a.upstream_etag.is_empty() {
                req = req.header("If-None-Match", &a.upstream_etag);
            }
            if !a.upstream_last_modified.is_empty() {
                req = req.header("If-Modified-Since", &a.upstream_last_modified);
            }
        }
        for (k, v) in &ureq.headers {
            req = req.header(k, v);
        }
        let resp = self.send_upstream(req.build()?, up).await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            if let Some(a) = cached {
                let exp = self.expiry(r, p, pol);
                self.db.touch_asset(a.id, exp).await?;
                return self.db.get_asset(r.id, p).await;
            }
        }
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
            let until = now_unix() + pol.negative_ttl.as_secs() as i64;
            self.db.put_negative(r.id, p, until).await?;
            return Ok(None);
        }
        anyhow::ensure!(
            status == reqwest::StatusCode::OK,
            "upstream returned {status}"
        );

        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        };
        let (etag, last_modified) = (header("etag"), header("last-modified"));
        let stream = resp
            .bytes_stream()
            .map(|c| c.map_err(std::io::Error::other));
        let mut spooled = self.spool(stream).await?;
        if r.format.adopts(p) {
            anyhow::ensure!(
                spooled.size <= MAX_ADOPTED,
                "upstream document {p} is larger than {MAX_ADOPTED} bytes"
            );
            let data = tokio::fs::read(&spooled.path).await?;
            let (fmt, path, upstream) = (r.format.clone(), p.to_string(), up.url.clone());
            let data =
                tokio::task::spawn_blocking(move || fmt.adopt(&path, &upstream, &data)).await??;
            spooled = self
                .spool(futures::stream::iter([Ok::<_, std::io::Error>(
                    Bytes::from(data),
                )]))
                .await?;
        }
        if let Some(want) = r.format.content_sha256(p) {
            anyhow::ensure!(
                spooled.sha256 == want,
                "upstream content does not match {p}"
            );
        }
        let exp = self.expiry(r, p, pol);
        self.record(
            r,
            p,
            &spooled,
            &pol.kind,
            "proxy",
            exp,
            &etag,
            &last_modified,
        )
        .await?;
        self.db.get_asset(r.id, p).await
    }

    async fn group_get(
        &self,
        r: Arc<Repo>,
        p: String,
        mut visited: Vec<String>,
        private: bool,
    ) -> Result<Served> {
        if r.settings.group.is_none() {
            return Err(Error::Internal(anyhow::anyhow!(
                "repository {} has no group settings",
                r.name
            )));
        }
        if visited.contains(&r.name) {
            return Err(Error::NotFound); // cycle
        }
        visited.push(r.name.clone());
        // Checksums of merged documents must describe the merged bytes.
        let opener = GroupOpener {
            svc: self,
            repo: r.clone(),
            visited: visited.clone(),
            private,
        };
        if let Some((data, ct)) = r.format.synthesize(&p, &opener).await {
            return Ok(Served::bytes(data, ct));
        }
        self.resolve_group(&r, &p, &visited, private).await
    }

    /// Asks the members in order: the first hit wins, unless the rule names a
    /// merger, in which case every member's document is combined. Once a hosted
    /// member holds the package, later proxy members are not asked, so a public
    /// package of the same name cannot stand in for it.
    async fn resolve_group(
        &self,
        r: &Arc<Repo>,
        p: &str,
        visited: &[String],
        mut private: bool,
    ) -> Result<Served> {
        let package = r.format.package_of(p);
        let merger = r.rules.matches(p).and_then(|pol| pol.merge);
        let mut first_err = None;
        let mut hits: Vec<(String, Served)> = Vec::new();
        for member in self.members(r) {
            let name = member.name.clone();
            let holds = match &package {
                Some(k) if !private => self.holds(member.clone(), k, visited.to_vec()).await?,
                _ => false,
            };
            if !member.active {
                private |= holds;
                continue;
            }
            let found = self
                .get_in(member, p.to_string(), visited.to_vec(), private)
                .await;
            private |= holds;
            match found {
                Ok(mut s) if merger.is_none() => {
                    s.via.get_or_insert(name);
                    return Ok(s);
                }
                Ok(s) => hits.push((name, s)),
                Err(Error::NotFound) => {}
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if hits.len() <= 1 {
            let (name, mut s) = hits.pop().ok_or(first_err.unwrap_or(Error::NotFound))?;
            s.via.get_or_insert(name);
            return Ok(s);
        }
        let ct = hits[0].1.content_type.clone();
        let key = Self::merged_key(r, p, &hits);
        let mut origin = Origin::default();
        for (name, h) in &hits {
            origin.absorb(h.outcome, Some(h.via.as_deref().unwrap_or(name)));
        }
        let cached = key.as_deref().and_then(|k| self.cached_doc(k));
        let mut served = match cached {
            Some(doc) => Self::served_doc(doc, &ct),
            None => self.merge_parts(r, p, hits, &ct, key).await?,
        };
        served.outcome = origin.outcome.unwrap_or(Outcome::Hit);
        served.via = origin.via;
        Ok(served)
    }

    /// Whether `r`, or a member of the group `r`, hosts the package `key`,
    /// enabled or not.
    pub(crate) fn holds<'a>(
        &'a self,
        r: Arc<Repo>,
        key: &'a str,
        mut visited: Vec<String>,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            match r.kind {
                RepoKind::Hosted => Ok(self.db.project_by_key(r.id, key).await?.is_some()),
                RepoKind::Proxy => Ok(false),
                RepoKind::Group => {
                    if visited.contains(&r.name) {
                        return Ok(false);
                    }
                    visited.push(r.name.clone());
                    for m in self.members(&r) {
                        if self.holds(m, key, visited.clone()).await? {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
            }
        })
    }

    async fn merge_parts(
        &self,
        r: &Repo,
        p: &str,
        hits: Vec<(String, Served)>,
        ct: &str,
        key: Option<String>,
    ) -> Result<Served> {
        let mut parts = Vec::with_capacity(hits.len());
        for (_, h) in hits {
            parts.push(h.into_bytes().await?);
        }
        let merger = r
            .rules
            .matches(p)
            .and_then(|pol| pol.merge)
            .expect("checked by the caller");
        let fmt = r.format.clone();
        let (mut parts, merged) = tokio::task::spawn_blocking(move || {
            let merged = fmt.merge(&merger, &parts);
            (parts, merged)
        })
        .await
        .map_err(anyhow::Error::from)?;
        Ok(match merged {
            Some(Ok(merged)) => {
                let s = Served::bytes(merged, ct);
                if let (Some(key), Body::Bytes(b), Some(sha)) = (key, &s.body, &s.sha256) {
                    self.cache_doc(key, b, sha);
                }
                s
            }
            Some(Err(e)) => {
                tracing::warn!(repo = %r.name, path = p, err = %e, "group merge failed, using first member");
                Served::bytes(parts.swap_remove(0), ct)
            }
            None => Served::bytes(parts.swap_remove(0), ct),
        })
    }

    // ---- writes (hosted only) ----

    /// Writes the body to a temporary file in the spool directory while hashing it.
    async fn spool<S, E>(&self, mut body: S) -> anyhow::Result<Spooled>
    where
        S: Stream<Item = std::result::Result<Bytes, E>> + Unpin,
        E: Into<anyhow::Error>,
    {
        let tmp = tempfile::Builder::new()
            .prefix("upload-")
            .tempfile_in(&self.spool_dir)?;
        let path = tmp.into_temp_path();
        let mut file = tokio::fs::File::create(&path).await?;
        let mut h = Sha256::new();
        let mut size = 0u64;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(Into::into)?;
            h.update(&chunk);
            size += chunk.len() as u64;
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok(Spooled {
            path,
            sha256: hex::encode(h.finalize()),
            size,
        })
    }

    /// Stores a spooled file and links it to (repo, path).
    #[allow(clippy::too_many_arguments)]
    async fn record(
        &self,
        r: &Repo,
        p: &str,
        s: &Spooled,
        kind: &str,
        origin: &str,
        expires_at: Option<i64>,
        etag: &str,
        last_modified: &str,
    ) -> anyhow::Result<()> {
        {
            let _g = self.blob_lock.lock().await;
            self.blobs_of(r).put_file(&s.path, &s.sha256).await?;
            let orphan = self
                .db
                .upsert_asset(&NewAsset {
                    repo_id: r.id,
                    path: p,
                    blob_sha256: &s.sha256,
                    kind,
                    content_type: content_type(p),
                    size: s.size as i64,
                    origin,
                    expires_at,
                    etag,
                    last_modified,
                })
                .await?;
            self.drop_blob(r, orphan).await;
        }
        self.index_path(r, p).await;
        Ok(())
    }

    /// Deletes content no row of `r`'s storage refers to any more.
    async fn drop_blob(&self, r: &Repo, orphan: Option<String>) {
        if let Some(sha) = orphan {
            if let Err(e) = self.blobs_of(r).delete(&sha).await {
                tracing::warn!(sha256 = %sha, err = %e, "delete orphan blob");
            }
        }
    }

    /// Stores a Python distribution in a hosted pypi repository, as an upload
    /// through `twine` does. `Ok(Err((status, message)))` = refused.
    pub async fn pypi_publish(
        &self,
        r: &Arc<Repo>,
        file: &Path,
        filename: &str,
    ) -> Result<std::result::Result<goatgan_formats::pypi::Published, (u16, String)>> {
        let lock = self.repo_locks.get(&r.id.to_string());
        let _guard = lock.lock().await;
        let access = HostedAccess::hook(self, r);
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let claimed = goatgan_formats::pypi::Claimed::default();
        Ok(goatgan_formats::pypi::publish(&access, file, filename, claimed, &now).await?)
    }

    /// Stores a Go module zip in a hosted go repository, as `PUT
    /// <module>/@v/<version>.zip` does. `Ok(Err((status, message)))` = refused.
    pub async fn go_publish(
        &self,
        r: &Arc<Repo>,
        file: &Path,
    ) -> Result<std::result::Result<goatgan_formats::go::Published, (u16, String)>> {
        let lock = self.repo_locks.get(&r.id.to_string());
        let _guard = lock.lock().await;
        let access = HostedAccess::hook(self, r);
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        Ok(goatgan_formats::go::publish(&access, file, None, &now).await?)
    }

    /// Stores a Helm chart archive in a hosted helm repository, as `POST
    /// api/charts` does. `Ok(Err((status, message)))` = refused.
    pub async fn helm_publish(
        &self,
        r: &Arc<Repo>,
        file: &Path,
    ) -> Result<std::result::Result<goatgan_formats::helm::Published, (u16, String)>> {
        let lock = self.repo_locks.get(&r.id.to_string());
        let _guard = lock.lock().await;
        let access = HostedAccess::hook(self, r);
        Ok(goatgan_formats::helm::publish(&access, file).await?)
    }

    /// Stores a `server.json` in a hosted MCP server catalog.
    /// `Ok(Err((status, message)))` = refused.
    pub async fn mcp_publish(
        &self,
        r: &Arc<Repo>,
        file: &Path,
    ) -> Result<std::result::Result<goatgan_formats::mcp_registry::Published, (u16, String)>> {
        let data = tokio::fs::read(file).await.map_err(anyhow::Error::from)?;
        let lock = self.repo_locks.get(&r.id.to_string());
        let _guard = lock.lock().await;
        let access = HostedAccess::hook(self, r);
        Ok(goatgan_formats::mcp_registry::publish(&access, &data).await?)
    }

    pub async fn put<S, E>(&self, r: &Arc<Repo>, p: &str, body: S, origin: &str) -> Result<()>
    where
        S: Stream<Item = std::result::Result<Bytes, E>> + Unpin,
        E: Into<anyhow::Error>,
    {
        self.check_put(r, p)?;
        let spooled = self
            .spool(body)
            .await
            .map_err(|e| Error::BadRequest(format!("reading body: {e}")))?;
        self.store(r, p, spooled, origin, true).await
    }

    /// Whether `p` may be written to `r` at all (before reading any body).
    fn check_put(&self, r: &Repo, p: &str) -> Result<Policy> {
        if r.kind != RepoKind::Hosted {
            return Err(Error::ReadOnly);
        }
        if !valid_path(p) {
            return Err(Error::BadRequest("invalid path".into()));
        }
        let pol = r.rules.matches(p).ok_or_else(|| {
            Error::BadRequest(format!("path not allowed by {} rules", r.format.name()))
        })?;
        // A sidecar (`ttl: inherit`) may only go where its file may.
        let mut check = Some((p, pol.clone()));
        for _ in 0..3 {
            let Some((path, at)) = check.take() else {
                break;
            };
            if !at.allow_write {
                return Err(Error::BadRequest(format!(
                    "{} rule {:?} of repository {:?} does not accept uploads to {path}",
                    r.format.name(),
                    at.rule_id,
                    r.name
                )));
            }
            if at.ttl == Ttl::Inherit {
                let base = strip_ext(path);
                check = r.rules.matches(base).map(|b| (base, b));
            }
        }
        Ok(pol)
    }

    async fn store(
        &self,
        r: &Arc<Repo>,
        p: &str,
        spooled: Spooled,
        origin: &str,
        hook: bool,
    ) -> Result<()> {
        let pol = self.check_put(r, p)?;
        if r.format
            .content_sha256(p)
            .is_some_and(|want| want != spooled.sha256)
        {
            return Err(Error::BadRequest(format!(
                "content does not match digest of {p}"
            )));
        }
        if r.format.validates(p) {
            if spooled.size > MAX_VALIDATED {
                return Err(Error::BadRequest(format!(
                    "{p} is larger than {MAX_VALIDATED} bytes"
                )));
            }
            let data = tokio::fs::read(&spooled.path)
                .await
                .map_err(anyhow::Error::from)?;
            r.format
                .validate_upload(p, &data)
                .map_err(Error::BadRequest)?;
        }
        if self.checksum_verified(r, p, &spooled).await? {
            // The server answers with its own checksum; a stored one would only go stale.
            let lock = self.repo_locks.get(&r.id.to_string());
            let _guard = lock.lock().await;
            self.remove(r, p).await?;
            return Ok(());
        }

        // The body is in hand; only the state-dependent part runs under the lock.
        let lock = self.repo_locks.get(&r.id.to_string());
        let _guard = lock.lock().await;
        if let Some(existing) = self.db.get_asset(r.id, p).await? {
            if !pol.allow_redeploy && existing.blob_sha256 != spooled.sha256 {
                return Err(Error::RedeployDenied);
            }
        }
        for other in r.format.exclusive_with(p) {
            if self.db.get_asset(r.id, &other).await?.is_some() {
                return Err(Error::RedeployDenied);
            }
        }
        self.record(r, p, &spooled, &pol.kind, origin, None, "", "")
            .await?;
        if hook {
            r.format.on_changed(&HostedAccess::hook(self, r), p).await?;
        }
        Ok(())
    }

    /// Whether an upload is a checksum file the format checked against the
    /// stored file it describes (a mismatch is a bad request).
    async fn checksum_verified(&self, r: &Repo, p: &str, s: &Spooled) -> Result<bool> {
        use tokio::io::AsyncReadExt;
        // Checksum files are a line; a longer upload cannot match anyway.
        let mut head = Vec::new();
        tokio::fs::File::open(&s.path)
            .await
            .map_err(anyhow::Error::from)?
            .take(4096)
            .read_to_end(&mut head)
            .await
            .map_err(anyhow::Error::from)?;
        let opener = StoredOpener {
            svc: self,
            repo_id: r.id,
        };
        match r.format.verify_checksum(p, &head, &opener).await {
            None => Ok(false),
            Some(Ok(())) => Ok(true),
            Some(Err(m)) => Err(Error::BadRequest(m)),
        }
    }

    /// Copies a blocking reader to a temporary file while hashing it. For
    /// importers running on a blocking thread.
    pub fn spool_sync(&self, body: &mut dyn std::io::Read) -> anyhow::Result<Spooled> {
        use std::io::Write;
        let tmp = tempfile::Builder::new()
            .prefix("import-")
            .tempfile_in(&self.spool_dir)?;
        let (file, path) = tmp.into_parts();
        let mut w = std::io::BufWriter::new(file);
        let mut h = Sha256::new();
        let mut size = 0u64;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = body.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            w.write_all(&buf[..n])?;
            size += n as u64;
        }
        w.flush()?;
        Ok(Spooled {
            path,
            sha256: hex::encode(h.finalize()),
            size,
        })
    }

    /// Stores one imported file without running the format hook; call
    /// [`Service::after_bulk`] once the batch is in.
    pub async fn put_spooled(
        &self,
        r: &Arc<Repo>,
        p: &str,
        s: Spooled,
        origin: &str,
    ) -> Result<()> {
        self.store(r, p, s, origin, false).await
    }

    /// Runs the format hooks for a batch of stored paths.
    pub async fn after_bulk(&self, r: &Arc<Repo>, paths: &[String]) -> anyhow::Result<()> {
        if r.kind != RepoKind::Hosted || paths.is_empty() {
            return Ok(());
        }
        let lock = self.repo_locks.get(&r.id.to_string());
        let _guard = lock.lock().await;
        self.run_hooks(r, paths).await
    }

    /// Sets the expiry of up to `limit` cached files under `prefix` with id
    /// above `after` to now. Returns how many changed and the last id seen.
    pub async fn expire_batch(
        &self,
        r: &Repo,
        prefix: &str,
        after: i64,
        limit: i64,
    ) -> anyhow::Result<(u64, Option<i64>)> {
        self.db
            .expire_assets(r.id, prefix, after, limit, now_unix())
            .await
    }

    pub async fn delete(&self, r: &Arc<Repo>, p: &str) -> Result<()> {
        if r.kind != RepoKind::Hosted {
            return Err(Error::ReadOnly);
        }
        let lock = self.repo_locks.get(&r.id.to_string());
        let _guard = lock.lock().await;
        if !self.remove(r, p).await? {
            return Err(Error::NotFound);
        }
        r.format.on_changed(&HostedAccess::hook(self, r), p).await?;
        Ok(())
    }

    /// Removes every asset under `prefix` (a folder ending in `/`). Hosted
    /// repositories run the format hook once per affected artifact folder;
    /// proxies just forget the cached copies. Returns how many were removed.
    pub async fn delete_prefix(&self, r: &Arc<Repo>, prefix: &str) -> Result<u64> {
        if r.kind == RepoKind::Group {
            return Err(Error::ReadOnly);
        }
        let lock = self.repo_locks.get(&r.id.to_string());
        let _guard = lock.lock().await;
        let mut removed = Vec::new();
        for a in self.db.list_assets(r.id, prefix).await? {
            if self.remove(r, &a.path).await? {
                removed.push(a.path);
            }
        }
        if r.kind == RepoKind::Hosted {
            self.run_hooks(r, &removed).await?;
        }
        Ok(removed.len() as u64)
    }

    /// Drops one cached file of a proxy; the next request fetches it again.
    pub async fn evict(&self, r: &Repo, p: &str) -> Result<()> {
        if r.kind != RepoKind::Proxy {
            return Err(Error::ReadOnly);
        }
        if !self.remove(r, p).await? {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    /// Runs the format's change hook for changed paths, once per artifact
    /// folder (the grandparent directory).
    async fn run_hooks(&self, r: &Arc<Repo>, paths: &[String]) -> anyhow::Result<()> {
        let mut seen = std::collections::HashSet::new();
        for p in paths {
            let key = parent(parent(p));
            if seen.insert(key.to_string()) {
                r.format.on_changed(&HostedAccess::hook(self, r), p).await?;
            }
        }
        Ok(())
    }

    /// Deletes a repository's rows and the blobs only it referenced. The
    /// caller has already taken it out of the routing table.
    pub async fn purge_repo(&self, r: &Repo) -> anyhow::Result<()> {
        let lock = self.repo_locks.get(&r.id.to_string());
        let _guard = lock.lock().await;
        // Content goes under the same lock as the rows: an upload of the same
        // bytes in between would otherwise reference a blob about to be deleted.
        let _g = self.blob_lock.lock().await;
        for sha in self.db.delete_repo(r.id).await? {
            self.drop_blob(r, Some(sha)).await;
        }
        Ok(())
    }

    async fn remove(&self, r: &Repo, p: &str) -> anyhow::Result<bool> {
        let _g = self.blob_lock.lock().await;
        match self.db.delete_asset(r.id, p).await? {
            None => Ok(false),
            Some(orphan) => {
                self.drop_blob(r, orphan).await;
                Ok(true)
            }
        }
    }
}

/// A body written to a temporary file, with its hash.
pub struct Spooled {
    path: tempfile::TempPath,
    sha256: String,
    size: u64,
}

/// Joins an upstream base URL and an artifact path, escaping each segment.
pub fn upstream_url(base: &str, p: &str) -> anyhow::Result<reqwest::Url> {
    let mut u = reqwest::Url::parse(base)?;
    anyhow::ensure!(
        matches!(u.scheme(), "http" | "https"),
        "upstream url must be http(s): {base:?}"
    );
    {
        let mut segs = u
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("bad upstream url {base:?}"))?;
        segs.pop_if_empty();
        segs.extend(p.split('/'));
    }
    Ok(u)
}

struct StoredOpener<'a> {
    svc: &'a Service,
    repo_id: i64,
}

#[async_trait]
impl Opener for StoredOpener<'_> {
    async fn open(&self, path: &str) -> Option<Reader> {
        let a = self.svc.db.get_asset(self.repo_id, path).await.ok()??;
        self.svc
            .blobs_of_id(self.repo_id)
            .open(&a.blob_sha256)
            .await
            .ok()
    }
}

/// Opens merged documents of a group (only paths whose rule names a merger).
struct GroupOpener<'a> {
    svc: &'a Service,
    repo: Arc<Repo>,
    visited: Vec<String>,
    private: bool,
}

#[async_trait]
impl Opener for GroupOpener<'_> {
    async fn open(&self, path: &str) -> Option<Reader> {
        self.repo.rules.matches(path)?.merge?;
        let served = self
            .svc
            .resolve_group(&self.repo, path, &self.visited, self.private)
            .await
            .ok()?;
        match served.body {
            Body::Blob(r) => Some(r),
            Body::Bytes(b) => Some(Box::pin(std::io::Cursor::new(b))),
        }
    }
}

/// Who causes the writes made through a [`HostedAccess`].
#[derive(Clone, Copy)]
enum Writer {
    /// A format hook keeping derived files in step with a stored change.
    Hook,
    /// A client request the format answers itself (publish, push, yank). Each
    /// path it stores follows its rule's `write` policy; `token` says whether
    /// the client signed in with an API token.
    Client { token: bool },
}

/// Hosted repository access for format code (no hook re-entry).
struct HostedAccess<'a> {
    svc: &'a Service,
    repo: &'a Arc<Repo>,
    writer: Writer,
}

impl<'a> HostedAccess<'a> {
    fn hook(svc: &'a Service, repo: &'a Arc<Repo>) -> Self {
        HostedAccess {
            svc,
            repo,
            writer: Writer::Hook,
        }
    }

    /// Refuses a client write the rule of `path` does not accept
    /// (`write.allow`, `write.requireToken`).
    fn check_write(&self, path: &str) -> Result<()> {
        let Writer::Client { token } = self.writer else {
            return Ok(());
        };
        let pol = self.svc.check_put(self.repo, path)?;
        if pol.require_token && !token {
            return Err(Error::TokenRequired(format!(
                "repository {:?} accepts uploads to {path} with an API token only",
                self.repo.name
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl RepoAccess for HostedAccess<'_> {
    async fn list(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        Ok(self
            .svc
            .db
            .list_assets(self.repo.id, prefix)
            .await?
            .into_iter()
            .map(|a| a.path)
            .collect())
    }

    async fn read(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.read_at_most(path, u64::MAX).await
    }

    async fn read_at_most(&self, path: &str, max: u64) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(a) = self
            .svc
            .db
            .get_asset(self.repo.id, path)
            .await?
            .filter(|a| a.size as u64 <= max)
        else {
            return Ok(None);
        };
        let mut out = Vec::new();
        self.svc
            .blobs_of(self.repo)
            .open(&a.blob_sha256)
            .await?
            .read_to_end(&mut out)
            .await?;
        Ok(Some(out))
    }

    async fn write(&self, path: &str, data: Vec<u8>) -> anyhow::Result<()> {
        self.check_write(path)?;
        let kind = self
            .repo
            .rules
            .matches(path)
            .map(|p| p.kind)
            .unwrap_or_default();
        let stream = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from(data))]);
        let spooled = self.svc.spool(stream).await?;
        self.svc
            .record(self.repo, path, &spooled, &kind, "upload", None, "", "")
            .await
    }

    async fn delete(&self, path: &str) -> anyhow::Result<()> {
        self.svc.remove(self.repo, path).await.map(|_| ())
    }

    async fn exists(&self, path: &str) -> anyhow::Result<bool> {
        self.exists_impl(path).await
    }

    async fn write_file(&self, path: &str, file: &std::path::Path) -> anyhow::Result<()> {
        self.write_file_impl(path, file).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert!(valid_path("a/b/c.jar"));
        for bad in ["", "/a", "a/", "a//b", "a/../b", "./a", "a\\b", "a/b.jar "] {
            assert!(!valid_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn upstream_urls() {
        assert_eq!(
            upstream_url("https://repo1.maven.org/maven2/", "a/b c/x.jar")
                .unwrap()
                .as_str(),
            "https://repo1.maven.org/maven2/a/b%20c/x.jar"
        );
        assert_eq!(
            upstream_url("http://h/r", "x").unwrap().as_str(),
            "http://h/r/x"
        );
        assert!(upstream_url("file:///etc", "passwd").is_err());
    }
}
