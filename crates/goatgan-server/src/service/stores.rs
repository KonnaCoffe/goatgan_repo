//! Named blob storages (`storages` in the config, docs/architecture.md 2.1).

use std::collections::BTreeMap;
use std::sync::Arc;

use goatgan_storage::BlobStore;

use crate::config::DEFAULT_STORAGE;

/// Every configured storage by name; `default` is always there. A repository
/// names one when it is made; the name is checked against these then and
/// at start, so a lookup by a repository's storage finds it.
#[derive(Clone)]
pub struct Stores {
    by_name: BTreeMap<String, Arc<dyn BlobStore>>,
}

impl Stores {
    pub fn new(by_name: BTreeMap<String, Arc<dyn BlobStore>>) -> anyhow::Result<Self> {
        anyhow::ensure!(
            by_name.contains_key(DEFAULT_STORAGE),
            "storages: a storage named {DEFAULT_STORAGE:?} is required"
        );
        Ok(Self { by_name })
    }

    /// `store` as the only storage, `default`.
    pub fn single(store: Arc<dyn BlobStore>) -> Self {
        Self {
            by_name: BTreeMap::from([(DEFAULT_STORAGE.to_string(), store)]),
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// The storage `name`, or `default` for a name that is not configured
    /// (never the case for a repository: see [`Stores`]).
    pub fn get(&self, name: &str) -> Arc<dyn BlobStore> {
        self.by_name
            .get(name)
            .unwrap_or_else(|| &self.by_name[DEFAULT_STORAGE])
            .clone()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Arc<dyn BlobStore>)> {
        self.by_name.iter().map(|(k, v)| (k.as_str(), v))
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.by_name.keys().map(String::as_str)
    }
}
