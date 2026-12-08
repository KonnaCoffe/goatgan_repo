//! `goatgan.yaml`. Every key is optional.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::account::settings::{EmailConfig, SecurityConfig};
use crate::visibility::Visibility;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub data: DataConfig,
    /// The metadata database; SQLite in `data.dir` when not set.
    pub database: DatabaseConfig,
    /// Named blob storages; `default` always exists (docs/architecture.md 2.1).
    pub storages: BTreeMap<String, StorageConfig>,
    pub network: NetworkConfig,
    pub formats: FormatsConfig,
    pub i18n: I18nConfig,
    pub repositories: Vec<RepoConfig>,
    pub maintenance: MaintenanceConfig,
    pub metrics: MetricsConfig,
    /// Traces and metrics sent to an OpenTelemetry collector.
    pub telemetry: TelemetryConfig,
    /// The `/mcp` endpoint for agents.
    pub mcp: McpConfig,
    /// The management API's reference page.
    pub api: ApiConfig,
    /// Password rules and the first-administrator page.
    pub security: SecurityConfig,
    /// SMTP for password reset mail; without it only admins reset passwords.
    pub email: Option<EmailConfig>,
    /// Self-update (docs/architecture.md, 14).
    pub update: UpdateConfig,
    /// The file this was read from, if any.
    #[serde(skip)]
    pub path: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            data: DataConfig {
                dir: PathBuf::from("./data"),
            },
            database: DatabaseConfig::default(),
            storages: BTreeMap::from([(DEFAULT_STORAGE.to_string(), StorageConfig::default())]),
            network: NetworkConfig::default(),
            formats: FormatsConfig::default(),
            i18n: I18nConfig::default(),
            repositories: Vec::new(),
            maintenance: MaintenanceConfig::default(),
            metrics: MetricsConfig::default(),
            telemetry: TelemetryConfig::default(),
            mcp: McpConfig::default(),
            api: ApiConfig::default(),
            security: SecurityConfig::default(),
            email: None,
            update: UpdateConfig::default(),
            path: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ServerConfig {
    pub listen: String,
    pub base_url: String,
    /// `base_url` was not configured and is the `http://localhost:<port>` guess.
    #[serde(skip)]
    pub base_url_guessed: bool,
    /// How long in-flight requests may run after a stop request.
    #[serde(deserialize_with = "duration")]
    pub shutdown_timeout: Duration,
    /// Reverse proxies (addresses or CIDR blocks) whose `X-Forwarded-For` is
    /// believed; see [`crate::client_addr`]. Empty: nobody's.
    pub trusted_proxies: Vec<crate::client_addr::IpNet>,
    /// HTTPS on `listen` instead of plain HTTP (docs/architecture.md 8.2).
    pub tls: Option<TlsConfig>,
}

/// `server.tls`: the certificate chain and key in PEM files, read again when
/// they change.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TlsConfig {
    pub cert: PathBuf,
    pub key: PathBuf,
    /// How often the files are checked for changes.
    #[serde(default = "default_reload_check", deserialize_with = "duration")]
    pub reload_check: Duration,
}

fn default_reload_check() -> Duration {
    Duration::from_secs(30)
}

impl ServerConfig {
    /// `https` with `tls`, else `http`.
    pub fn scheme(&self) -> &'static str {
        if self.tls.is_some() {
            "https"
        } else {
            "http"
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: ":8081".into(),
            base_url: String::new(),
            base_url_guessed: false,
            shutdown_timeout: Duration::from_secs(30),
            trusted_proxies: Vec::new(),
            tls: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DataConfig {
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Fsync {
    /// The skeleton treats batch like never; batched background flushing comes later.
    #[default]
    Batch,
    Always,
    Never,
}

/// The storage a repository uses when it names none, and the one that must exist.
pub const DEFAULT_STORAGE: &str = "default";

/// Where blobs live. The database and spool files stay under `data.dir` either way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StorageType {
    /// A local folder: `path`, else `data.dir/blobs` for `default` and
    /// `data.dir/storages/<name>` for the others.
    #[default]
    Local,
    /// An S3-compatible bucket (`s3`).
    S3,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    #[serde(rename = "type")]
    pub kind: StorageType,
    /// Local storage only.
    pub path: Option<PathBuf>,
    /// Local storage only.
    pub fsync: Fsync,
    pub s3: goatgan_storage::S3Config,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    Online,
    Offline,
    #[default]
    Auto,
}

impl NetworkMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Auto => "auto",
        }
    }
}

impl std::str::FromStr for NetworkMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "online" => Ok(Self::Online),
            "offline" => Ok(Self::Offline),
            "auto" => Ok(Self::Auto),
            _ => Err(format!(
                "network mode must be online, offline or auto, not {s:?}"
            )),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkConfig {
    pub mode: NetworkMode,
    pub probe_url: String,
    #[serde(deserialize_with = "duration")]
    pub probe_interval: Duration,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            mode: NetworkMode::Auto,
            probe_url: "https://repo1.maven.org/maven2/".into(),
            probe_interval: Duration::from_secs(60),
        }
    }
}

fn duration<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    let s = String::deserialize(d)?;
    goatgan_rules::parse_duration(&s).map_err(serde::de::Error::custom)
}

/// Like `duration`, with `""` (or `0s`) meaning "off".
fn opt_duration<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    let s = String::deserialize(d)?;
    if s.trim().is_empty() {
        return Ok(None);
    }
    let v = goatgan_rules::parse_duration(s.trim()).map_err(serde::de::Error::custom)?;
    Ok((!v.is_zero()).then_some(v))
}

/// Background upkeep (docs/architecture.md chapter 10).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct MaintenanceConfig {
    /// How often download times collected in memory are written to the database.
    #[serde(deserialize_with = "duration")]
    pub access_flush: Duration,
    pub gc: GcConfig,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            access_flush: Duration::from_secs(30),
            gc: GcConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct GcConfig {
    /// Run blob GC this often; empty = only when started by hand.
    #[serde(deserialize_with = "opt_duration")]
    pub every: Option<Duration>,
    /// Stored blobs the database does not know are left alone until this old.
    #[serde(deserialize_with = "duration")]
    pub min_age: Duration,
    /// Spool (`data.dir/tmp`) and store temporary files older than this are removed.
    #[serde(deserialize_with = "duration")]
    pub spool_max_age: Duration,
}

impl Default for GcConfig {
    fn default() -> Self {
        Self {
            every: None,
            min_age: Duration::from_secs(3600),
            spool_max_age: Duration::from_secs(24 * 3600),
        }
    }
}

/// `GET /metrics`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct MetricsConfig {
    /// Serve metrics without credentials (for a scraper on a trusted network).
    /// Otherwise an admin's password or token is needed.
    pub anonymous: bool,
}

/// `telemetry` (docs/architecture.md 10.5).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct TelemetryConfig {
    /// Off when absent.
    pub otlp: Option<OtlpConfig>,
}

/// OTLP over HTTP with protobuf bodies.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct OtlpConfig {
    /// The collector's base URL; `/v1/traces` and `/v1/metrics` are added.
    pub endpoint: String,
    /// Sent with every export, e.g. `authorization`.
    pub headers: std::collections::BTreeMap<String, HeaderValue>,
    pub traces: bool,
    pub metrics: bool,
    /// Share of new traces kept (0 to 1). A request that arrives with a
    /// `traceparent` follows the caller's decision.
    pub sample_ratio: f64,
    /// How often metrics are exported.
    #[serde(deserialize_with = "duration")]
    pub interval: Duration,
    pub service_name: String,
}

impl Default for OtlpConfig {
    fn default() -> Self {
        Self {
            endpoint: "http://localhost:4318".into(),
            headers: Default::default(),
            traces: true,
            metrics: true,
            sample_ratio: 1.0,
            interval: Duration::from_secs(60),
            service_name: "goatgan".into(),
        }
    }
}

/// `database` (docs/architecture.md 7.3).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct DatabaseConfig {
    /// `sqlite:<file>`, `postgres://`, `mysql://`, `mariadb://` or
    /// `sqlserver://`. Empty: `sqlite:<data.dir>/goatgan.db`.
    pub url: String,
    /// The password, kept out of the URL.
    pub password: Option<Secret>,
    pub max_connections: u32,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            password: None,
            max_connections: 16,
        }
    }
}

/// A secret read from an environment variable or a file.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Secret {
    Env { env: String },
    File { file: PathBuf },
}

impl Secret {
    pub fn resolve(&self) -> anyhow::Result<String> {
        match self {
            Secret::Env { env } => {
                std::env::var(env).with_context(|| format!("environment variable {env} is not set"))
            }
            Secret::File { file } => Ok(std::fs::read_to_string(file)
                .with_context(|| format!("reading {}", file.display()))?
                .trim_end()
                .to_string()),
        }
    }
}

/// A header value written out, or read from an environment variable.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum HeaderValue {
    Value(String),
    Env { env: String },
}

impl HeaderValue {
    pub fn resolve(&self) -> anyhow::Result<String> {
        match self {
            HeaderValue::Value(v) => Ok(v.clone()),
            HeaderValue::Env { env } => {
                std::env::var(env).with_context(|| format!("environment variable {env} is not set"))
            }
        }
    }
}

/// `update` (docs/architecture.md, 14).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateConfig {
    /// Where `goatgan update` and the daily check find releases.
    pub source: String,
    /// Look for a new release once a day while online, and show it in the console.
    pub check: bool,
    /// Take update packages in the console (needs the update helper too).
    pub remote: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            source: crate::update::source::DEFAULT_SOURCE.into(),
            check: false,
            remote: false,
        }
    }
}

/// `/mcp` (docs/architecture.md, 13).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct McpConfig {
    /// Offer the tools that delete files (`libraries.delete`, `libraries.cleanup`).
    pub destructive: bool,
}

/// `/api/docs` (docs/control-ui.md 5.5).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiConfig {
    /// Serve the OpenAPI reference page at `/api/docs`.
    pub docs: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct FormatsConfig {
    pub extra_dir: Option<PathBuf>,
}

/// Language packs for the web pages (`crate::i18n`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct I18nConfig {
    /// `*.json` packs read at startup: new languages, or overrides of
    /// built-in messages. A missing folder adds nothing.
    pub extra_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum RepoKind {
    Hosted,
    Proxy,
    Group,
}

impl RepoKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hosted => "hosted",
            Self::Proxy => "proxy",
            Self::Group => "group",
        }
    }
}

/// Settings stored per repository (the `config_json` column).
#[derive(Debug, Clone, Default, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(default, rename_all = "camelCase")]
pub struct RepoSettings {
    /// Written as `anonymousRead` and, for hidden, `visibility`.
    #[serde(flatten, with = "crate::visibility::keys")]
    #[schema(value_type = crate::visibility::VisibilityKeys)]
    pub visibility: Visibility,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxySettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<GroupSettings>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub rule_overrides: HashMap<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup: Option<CleanupPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docker: Option<DockerSettings>,
    /// The repository's introduction in Markdown, shown on its browse page
    /// (`/browse/`). Raw HTML in it is shown as text.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub page: String,
}

/// Longest `settings.page`, in bytes.
pub const MAX_PAGE: usize = 64 << 10;

/// Settings of a Docker repository (`settings.docker`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct DockerSettings {
    /// A host name (`docker.example.com`, optionally `:port`) that serves this
    /// repository at the registry root: `docker pull docker.example.com/app:1`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub domain: String,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A repository's cleanup policy (`settings.cleanup`). Rules left at zero or
/// empty are off; a file goes when any rule picks it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct CleanupPolicy {
    /// Remove files nobody downloaded (or stored) for this many days.
    #[serde(skip_serializing_if = "is_zero")]
    pub unused_days: u32,
    /// Keep this many newest builds of each snapshot version (maven2).
    #[serde(skip_serializing_if = "is_zero")]
    pub keep_snapshots: u32,
    /// Remove the least recently downloaded files until the repository is at
    /// most this big (`10G`, `500M`, bytes).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub max_size: String,
    /// Run on its own this often (`24h`); empty = only when started by hand.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub every: String,
}

impl CleanupPolicy {
    /// `max_size` in bytes (`None` = off).
    pub fn max_bytes(&self) -> Result<Option<u64>, String> {
        let t = self.max_size.trim();
        if t.is_empty() {
            return Ok(None);
        }
        crate::bundle::parse_size(t).map(Some)
    }

    /// `every` (`None` = manual only).
    pub fn interval(&self) -> Result<Option<Duration>, String> {
        let t = self.every.trim();
        if t.is_empty() {
            return Ok(None);
        }
        let d = goatgan_rules::parse_duration(t)?;
        if d < Duration::from_secs(1) {
            return Err(format!("cleanup.every {t:?} is too short"));
        }
        Ok(Some(d))
    }

    /// Whether any rule is on.
    pub fn any(&self) -> bool {
        self.unused_days > 0 || self.keep_snapshots > 0 || !self.max_size.trim().is_empty()
    }

    pub fn check(&self) -> Result<(), String> {
        self.max_bytes()?;
        self.interval()?;
        if !self.any() {
            return Err("cleanup needs unusedDays, keepSnapshots or maxSize".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(default)]
pub struct ProxySettings {
    pub url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub password: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub token: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(default)]
pub struct GroupSettings {
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoConfig {
    pub name: String,
    pub format: String,
    pub kind: RepoKind,
    /// A name under `storages`; `default` when absent. Fixed once the repository exists.
    #[serde(default)]
    pub storage: Option<String>,
    #[serde(flatten)]
    pub settings: RepoSettings,
}

impl Config {
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let mut cfg = match path {
            Some(p) => {
                let text =
                    std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?;
                let mut cfg: Config = serde_yaml::from_str(&text)
                    .with_context(|| format!("parse {}", p.display()))?;
                // Services start in / or System32, so relative paths in the file
                // are relative to the file, not to the working directory.
                let base = std::path::absolute(p)?
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                cfg.resolve_relative(&base);
                cfg.path = Some(std::path::absolute(p)?);
                cfg
            }
            None => Config::default(),
        };
        cfg.apply_env()?;
        if cfg.server.base_url.is_empty() {
            let port = cfg.server.listen.rsplit(':').next().unwrap_or("8081");
            cfg.server.base_url = format!("{}://localhost:{port}", cfg.server.scheme());
            cfg.server.base_url_guessed = true;
        }
        cfg.server.base_url = cfg.server.base_url.trim_end_matches('/').to_string();
        Ok(cfg)
    }

    fn resolve_relative(&mut self, base: &Path) {
        if self.data.dir.is_relative() {
            self.data.dir = clean_join(base, &self.data.dir);
        }
        if let Some(t) = self.server.tls.as_mut() {
            for p in [&mut t.cert, &mut t.key] {
                if p.is_relative() {
                    *p = clean_join(base, p);
                }
            }
        }
        for s in self.storages.values_mut() {
            if let Some(p) = s.path.as_mut().filter(|p| p.is_relative()) {
                *p = clean_join(base, p);
            }
        }
        if let Some(d) = self.formats.extra_dir.as_mut().filter(|d| d.is_relative()) {
            *d = clean_join(base, d);
        }
        if let Some(d) = self.i18n.extra_dir.as_mut().filter(|d| d.is_relative()) {
            *d = clean_join(base, d);
        }
    }

    fn default_storage(&mut self) -> &mut StorageConfig {
        self.storages
            .entry(DEFAULT_STORAGE.to_string())
            .or_default()
    }

    /// The local folder of a `local` storage.
    pub fn storage_dir(&self, name: &str, s: &StorageConfig) -> PathBuf {
        match &s.path {
            Some(p) => p.clone(),
            None if name == DEFAULT_STORAGE => self.data.dir.join("blobs"),
            None => self.data.dir.join("storages").join(name),
        }
    }

    /// The database URL, with the SQLite default filled in.
    pub fn database_url(&self) -> String {
        if self.database.url.is_empty() {
            format!("sqlite:{}", self.data.dir.join("goatgan.db").display())
        } else {
            self.database.url.clone()
        }
    }

    /// The SQLite file, when the database is one.
    pub fn sqlite_file(&self) -> Option<PathBuf> {
        let url = self.database_url();
        let path = url.strip_prefix("sqlite:")?.trim_start_matches("//");
        Some(PathBuf::from(path))
    }

    /// Opens the database and applies its migrations.
    pub async fn open_database(&self) -> anyhow::Result<crate::db::Db> {
        let password = match &self.database.password {
            Some(s) => Some(s.resolve().context("database.password")?),
            None => None,
        };
        crate::db::Db::connect(
            &self.database_url(),
            password.as_deref(),
            self.database.max_connections,
        )
        .await
    }

    fn apply_env(&mut self) -> anyhow::Result<()> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let Some(v) = env("GOATGAN_LISTEN") {
            self.server.listen = v;
        }
        if let Some(v) = env("GOATGAN_DATA_DIR") {
            self.data.dir = v.into();
        }
        if let Some(v) = env("GOATGAN_DATABASE_URL") {
            self.database.url = v;
        }
        if let Some(v) = env("GOATGAN_NETWORK_MODE") {
            self.network.mode = v.parse().map_err(anyhow::Error::msg)?;
        }
        // Both change the `default` storage.
        if let Some(v) = env("GOATGAN_STORAGE_TYPE") {
            self.default_storage().kind =
                serde_yaml::from_str(&v).context("GOATGAN_STORAGE_TYPE must be local or s3")?;
        }
        if let Some(v) = env("GOATGAN_FSYNC") {
            self.default_storage().fsync =
                serde_yaml::from_str(&v).context("GOATGAN_FSYNC must be batch, always or never")?;
        }
        Ok(())
    }
}

/// Joins without leaving `./` segments behind (`/etc/goatgan` + `./data` → `/etc/goatgan/data`).
fn clean_join(base: &Path, rel: &Path) -> PathBuf {
    let mut out = base.to_path_buf();
    for c in rel.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// `yaml` without the keys the server does not know, and their names. `None`
/// when there is none, or when something else is wrong with the file.
pub fn without_unknown_keys(yaml: &str) -> Option<(String, Vec<String>)> {
    let mut doc: serde_yaml::Value = serde_yaml::from_str(yaml).ok()?;
    let mut text = yaml.to_string();
    let mut dropped = Vec::new();
    while let Err(e) = serde_yaml::from_str::<Config>(&text) {
        let message = e.to_string();
        let (at, rest) = message.split_once("unknown field `")?;
        let (key, _) = rest.split_once('`')?;
        let at = at.trim_end_matches([':', ' ']);
        let mut node = &mut doc;
        for part in at.split(['.', '[', ']']).filter(|p| !p.is_empty()) {
            node = match part.parse::<usize>() {
                Ok(i) => node.get_mut(i)?,
                Err(_) => node.get_mut(part)?,
            };
        }
        node.as_mapping_mut()?.remove(key)?;
        dropped.push(if at.is_empty() {
            key.to_string()
        } else {
            format!("{at}.{key}")
        });
        text = serde_yaml::to_string(&doc).ok()?;
    }
    (!dropped.is_empty()).then_some((text, dropped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_keys_are_dropped_and_the_rest_stays() {
        let old = "server:\n  listen: ':9000'\n  odd: 1\nstorage:\n  type: local\n\
                   repositories:\n  - { name: a, format: raw, kind: hosted }\n";
        let (new, dropped) = without_unknown_keys(old).unwrap();
        assert_eq!(dropped.len(), 2, "{dropped:?}");
        let cfg: Config = serde_yaml::from_str(&new).unwrap();
        assert_eq!(cfg.server.listen, ":9000");
        assert_eq!(cfg.repositories[0].name, "a");
        assert!(without_unknown_keys("server:\n  listen: ':1'\n").is_none());
        assert!(without_unknown_keys("network:\n  mode: nope\n").is_none());
    }

    #[test]
    fn parses_the_example_config() {
        let cfg: Config =
            serde_yaml::from_str(include_str!("../../../configs/goatgan.example.yaml")).unwrap();
        assert_eq!(cfg.network.probe_interval, Duration::from_secs(60));
        let group = cfg
            .repositories
            .iter()
            .find(|r| r.name == "maven-public")
            .unwrap();
        assert_eq!(group.kind, RepoKind::Group);
        assert_eq!(cfg.storages[DEFAULT_STORAGE].kind, StorageType::Local);
        assert_eq!(cfg.storages[DEFAULT_STORAGE].fsync, Fsync::Batch);
        assert_eq!(
            group.settings.group.as_ref().unwrap().members[0],
            "maven-releases"
        );
    }

    #[test]
    fn unknown_keys_are_refused() {
        // A misspelled or retired key would otherwise fall back to the
        // default silently (an S3 storage becoming an empty local one).
        for yaml in [
            "storage:\n  type: s3\n",
            "server:\n  listn: \":8081\"\n",
            "storages:\n  default:\n    s3:\n      bukket: x\n",
        ] {
            let err = serde_yaml::from_str::<Config>(yaml)
                .unwrap_err()
                .to_string();
            assert!(err.contains("unknown field"), "{yaml}: {err}");
        }
    }

    #[test]
    fn trusted_proxies() {
        let cfg: Config = serde_yaml::from_str(
            "server:\n  trustedProxies: [\"10.0.0.0/8\", \"192.0.2.7\", \"fd00::/8\"]\n",
        )
        .unwrap();
        let p = &cfg.server.trusted_proxies;
        assert_eq!(p.len(), 3);
        assert!(p[0].contains("10.9.8.7".parse().unwrap()));
        let err = serde_yaml::from_str::<Config>("server:\n  trustedProxies: [\"proxy.lan\"]\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("proxy.lan"), "{err}");
    }

    #[test]
    fn storage_type_and_s3() {
        let cfg: Config = serde_yaml::from_str(
            r#"
storages:
  default:
    type: s3
    s3:
      endpoint: "http://minio:9000"
      bucket: goatgan
      region: us-east-1
      prefix: blobs
      pathStyle: true
      accessKeyId: goatgan
      secretAccessKey: secret
  archive: { path: /srv/archive }
"#,
        )
        .unwrap();
        let s = &cfg.storages[DEFAULT_STORAGE];
        assert_eq!(s.kind, StorageType::S3);
        assert_eq!(s.s3.bucket, "goatgan");
        assert_eq!(s.s3.path_style, Some(true));
        assert_eq!(cfg.storages["archive"].kind, StorageType::Local);
        assert!(serde_yaml::from_str::<Config>("storages: { default: { type: nfs } }").is_err());
    }

    #[test]
    fn maintenance_and_cleanup_settings() {
        let cfg: Config = serde_yaml::from_str(
            r#"
maintenance: { accessFlush: 5s, gc: { every: 24h, minAge: 30m } }
metrics: { anonymous: true }
repositories:
  - name: central
    format: maven2
    kind: proxy
    proxy: { url: "https://repo1.maven.org/maven2/" }
    cleanup: { unusedDays: 90, maxSize: 50G, every: 24h }
"#,
        )
        .unwrap();
        assert_eq!(cfg.maintenance.access_flush, Duration::from_secs(5));
        assert_eq!(cfg.maintenance.gc.every, Some(Duration::from_secs(86400)));
        assert_eq!(cfg.maintenance.gc.min_age, Duration::from_secs(1800));
        assert_eq!(cfg.maintenance.gc.spool_max_age, Duration::from_secs(86400));
        assert!(cfg.metrics.anonymous);
        let c = cfg.repositories[0].settings.cleanup.clone().unwrap();
        assert_eq!(c.unused_days, 90);
        assert_eq!(c.max_bytes(), Ok(Some(50 << 30)));
        assert_eq!(c.interval(), Ok(Some(Duration::from_secs(86400))));
        assert!(c.check().is_ok());
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            serde_json::json!({ "unusedDays": 90, "maxSize": "50G", "every": "24h" })
        );
        assert!(CleanupPolicy::default().check().is_err());
        let bad = CleanupPolicy {
            keep_snapshots: 2,
            max_size: "lots".into(),
            ..Default::default()
        };
        assert!(bad.check().is_err());
        assert!(serde_json::from_str::<CleanupPolicy>(r#"{"unusedDayz": 1}"#).is_err());
        assert_eq!(Config::default().maintenance.gc.every, None);
    }

    #[test]
    fn relative_paths_follow_the_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("goatgan.yaml");
        std::fs::write(&file, "data: { dir: ./data }\nformats: { extraDir: ../formats.d }\nserver: { shutdownTimeout: 5s }\n").unwrap();
        let cfg = Config::load(Some(&file)).unwrap();
        assert_eq!(
            cfg.data.dir,
            std::path::absolute(dir.path()).unwrap().join("data")
        );
        assert_eq!(
            cfg.formats.extra_dir.unwrap(),
            std::path::absolute(dir.path())
                .unwrap()
                .parent()
                .unwrap()
                .join("formats.d")
        );
        assert_eq!(cfg.server.shutdown_timeout, Duration::from_secs(5));

        // `/srv/goatgan` is drive-relative on Windows, not absolute.
        let abs = if cfg!(windows) {
            r"C:\srv\goatgan"
        } else {
            "/srv/goatgan"
        };
        std::fs::write(&file, format!("data: {{ dir: '{abs}' }}\n")).unwrap();
        assert_eq!(
            Config::load(Some(&file)).unwrap().data.dir,
            PathBuf::from(abs)
        );
    }
}
