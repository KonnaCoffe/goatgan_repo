// Handlers return a ready `Response` as their error; boxing it everywhere
// would only add noise on a path that ends the request anyway.
#![allow(clippy::result_large_err)]

pub mod access;
pub mod account;
pub mod admin_api;
pub mod api_docs;
pub mod auth;
pub(crate) mod authz;
pub mod browse;
pub mod bundle;
pub mod cleanup_api;
pub mod client_addr;
pub(crate) mod compression;
pub mod config;
pub mod console;
pub mod db;
pub mod endpoint;
pub mod events;
pub mod host;
pub mod http;
pub mod i18n;
pub mod importer;
pub mod inspect;
pub mod jobs;
pub mod maintenance;
pub mod mcp;
pub mod metrics;
pub mod network;
pub mod npm_api;
pub mod oci;
pub mod openapi;
pub mod ops;
pub mod permissions;
pub mod repo_active_api;
pub mod search;
pub mod server_api;
pub mod service;
pub mod skill_mcp;
pub mod telemetry;
pub mod throttle;
pub mod tls;
pub mod token_vault;
pub mod update;
pub mod update_api;
pub mod uploads;
pub mod visibility;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use goatgan_formats::Format;
use goatgan_rules::RuleSet;

use crate::config::{Config, Fsync, RepoKind, RepoSettings, StorageType};
use crate::db::Db;
use crate::network::Network;
use crate::service::{Repo, Service, Site};

/// Loads the built-in rule sets, then `formats.extraDir/*.yaml` (which override
/// built-ins of the same name).
pub fn load_formats(cfg: &Config) -> anyhow::Result<HashMap<String, Arc<dyn Format>>> {
    load_formats_from(cfg.formats.extra_dir.as_deref())
}

/// [`load_formats`] for a given extra directory (`None`: built-ins only).
pub fn load_formats_from(
    extra_dir: Option<&Path>,
) -> anyhow::Result<HashMap<String, Arc<dyn Format>>> {
    let mut sets: Vec<RuleSet> = goatgan_formats::BUILTIN_RULES
        .iter()
        .map(|y| RuleSet::parse(y))
        .collect::<Result<_, _>>()?;
    if let Some(dir) = extra_dir {
        sets.extend(read_extra_rules(dir)?);
    }
    Ok(sets
        .into_iter()
        .map(|rs| (rs.name.clone(), goatgan_formats::build(rs)))
        .collect())
}

/// Parses `dir/*.yaml` in file name order. A missing directory has no rule sets.
pub fn read_extra_rules(dir: &Path) -> anyhow::Result<Vec<RuleSet>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| dir.display().to_string())? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "yaml") {
            paths.push(path);
        }
    }
    paths.sort();
    paths
        .iter()
        .map(|path| {
            let text = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
            RuleSet::parse(&text).with_context(|| path.display().to_string())
        })
        .collect()
}

pub async fn load_repos(
    db: &Db,
    formats: &HashMap<String, Arc<dyn Format>>,
) -> anyhow::Result<Vec<Repo>> {
    let mut out = Vec::new();
    for row in db.list_repos().await? {
        let Some(format) = formats.get(&row.format) else {
            tracing::warn!(repo = %row.name, format = %row.format, "unknown format, repository disabled");
            continue;
        };
        out.push(repo_from_row(row, format.clone())?);
    }
    Ok(out)
}

/// Builds a repository from its stored row with `format`'s rules.
pub(crate) fn repo_from_row(row: db::RepoRow, format: Arc<dyn Format>) -> anyhow::Result<Repo> {
    let settings: RepoSettings = serde_json::from_str(&row.config_json)
        .with_context(|| format!("repository {}", row.name))?;
    let kind = match row.kind.as_str() {
        "hosted" => RepoKind::Hosted,
        "proxy" => RepoKind::Proxy,
        _ => RepoKind::Group,
    };
    let name = row.name.clone();
    Repo::new(
        row.id,
        row.name,
        kind,
        row.storage,
        format,
        settings,
        row.created_at,
        row.active,
    )
    .with_context(|| format!("repository {name}"))
}

/// Opens every storage in `storages`. Two storages may not share a folder
/// or a bucket prefix: GC of one would take the other's content for strays.
async fn open_stores(cfg: &Config) -> anyhow::Result<service::Stores> {
    let mut by_name = std::collections::BTreeMap::new();
    // Paths compare by component, so `/` and `\` spell the same folder.
    #[derive(PartialEq)]
    enum Place {
        Local(std::path::PathBuf),
        S3(String),
    }
    let mut places: Vec<(Place, &str)> = Vec::new();
    for (name, s) in &cfg.storages {
        anyhow::ensure!(
            ops::repos::valid_name(name),
            "storages: invalid name {name:?} (use letters, digits, '.', '_', '-')"
        );
        let (place, store): (Place, Arc<dyn goatgan_storage::BlobStore>) = match s.kind {
            StorageType::Local => {
                let dir = cfg.storage_dir(name, s);
                let place = Place::Local(dir.clone());
                let store = goatgan_storage::LocalStore::open(dir, s.fsync == Fsync::Always)
                    .await
                    .with_context(|| format!("storage {name}"))?;
                (place, Arc::new(store))
            }
            StorageType::S3 => {
                let s3 = &s.s3;
                tracing::info!(storage = %name, endpoint = %s3.endpoint, bucket = %s3.bucket, prefix = %s3.prefix, "blob storage: s3");
                let place = Place::S3(format!("{} {} {}", s3.endpoint, s3.bucket, s3.prefix));
                let store =
                    goatgan_storage::S3Store::new(s3).with_context(|| format!("storage {name}"))?;
                (place, Arc::new(store))
            }
        };
        if let Some((_, other)) = places.iter().find(|(p, _)| *p == place) {
            anyhow::bail!("storages {other} and {name} point at the same place");
        }
        places.push((place, name));
        by_name.insert(name.clone(), store);
    }
    service::Stores::new(by_name)
}

/// Opens storage, applies the config's repositories and returns the service.
pub async fn build(cfg: &Config) -> anyhow::Result<Arc<Service>> {
    std::fs::create_dir_all(&cfg.data.dir)?;
    let mut db = cfg.open_database().await?;
    // One server per database server; a SQLite file is guarded by goatgan.lock.
    if !db.is_file() {
        db.take_lease().await?;
    }
    let stores = open_stores(cfg).await?;
    // A repository keeps the storage it was made with.
    for (repo, storage) in db.repo_storages().await? {
        anyhow::ensure!(
            stores.contains(&storage),
            "repository {repo} uses storage {storage:?}, which is not under storages in the configuration"
        );
    }
    let spool_dir = cfg.data.dir.join("tmp");
    std::fs::create_dir_all(&spool_dir)?;
    // A bad `email` or password rule stops the start before anything is made.
    let accounts = account::Settings::from_config(cfg)?
        .with_setup_code(account::setup::bootstrap(&db, cfg).await?);

    // A bad language pack stops the start, like a bad rule set.
    i18n::Packs::load(cfg)?;
    let formats = load_formats(cfg)?;
    let http = service::upstream::client()?;
    let events = Arc::new(events::Events::new());
    let net = Arc::new(Network::new(&cfg.network, http.clone(), events.clone()));
    let svc = Arc::new(Service::new(
        db.clone(),
        stores,
        spool_dir,
        net,
        events,
        http,
    ));
    svc.maintenance.configure(cfg.maintenance.clone());
    svc.accounts.configure(accounts);
    svc.events.metrics.set_anonymous(cfg.metrics.anonymous);
    svc.set_repos(load_repos(&db, &formats).await?);
    svc.set_formats(formats);
    svc.endpoint.configure(&cfg.server, &db).await?;
    svc.set_site(Site {
        data_dir: cfg.data.dir.clone(),
        formats_dir: cfg.formats.extra_dir.clone(),
        update: cfg.update.clone(),
        config_path: cfg.path.clone(),
        config_repos: cfg.repositories.iter().map(|r| r.name.clone()).collect(),
    });
    // The configuration file's repositories, made once: the seed code
    // skips the names that exist.
    if !cfg.repositories.is_empty() {
        let seed = ops::seed::Seed {
            repositories: cfg.repositories.clone(),
            ..Default::default()
        };
        let by = ops::seed::system_principal("config");
        let report = ops::seed::run(&svc, seed, ops::seed::Source::Config, &by, false)
            .await
            .map_err(|e| anyhow::anyhow!("repositories in the configuration: {}", e.message))?;
        if let Some(i) = report.items.iter().find(|i| i.outcome == "failed") {
            anyhow::bail!("repository {}: {}", i.name, i.reason);
        }
    }
    Ok(svc)
}
