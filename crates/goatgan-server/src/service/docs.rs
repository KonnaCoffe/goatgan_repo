//! Documents derived from stored ones: pruned to the files this repository
//! holds, rewritten for the request address, merged across group members.
//! Building them parses the whole document (an npm packument can be over
//! 10 MB), so results are kept in a byte-bounded LRU keyed by the content
//! hashes they came from. A key can never go stale: new content makes a new
//! key, and the old entry ages out.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use bytes::Bytes;
use sha2::{Digest, Sha256};

use super::{Body, Repo, Result, Served, Service};
use crate::config::RepoKind;

/// Memory for derived documents.
pub const DOC_CACHE_BYTES: usize = 64 << 20;

/// A derived document and the sha256 (hex) of its bytes.
#[derive(Clone)]
pub struct Doc {
    pub data: Bytes,
    pub sha256: String,
}

impl Doc {
    fn new(data: Vec<u8>) -> Self {
        let sha256 = hex::encode(Sha256::digest(&data));
        Doc {
            data: data.into(),
            sha256,
        }
    }
}

/// Least recently used entries go first once the total size passes the
/// limit. One document larger than a quarter of the limit is not kept, so it
/// cannot flush everything else.
pub struct DocCache {
    max: usize,
    inner: Mutex<Lru>,
}

#[derive(Default)]
struct Lru {
    size: usize,
    tick: u64,
    entries: HashMap<String, (Doc, u64)>,
    /// Last use → key, oldest first.
    order: BTreeMap<u64, String>,
    hits: u64,
    misses: u64,
}

impl DocCache {
    pub fn new(max: usize) -> Self {
        DocCache {
            max,
            inner: Mutex::default(),
        }
    }

    pub fn get(&self, key: &str) -> Option<Doc> {
        let mut l = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        l.tick += 1;
        let tick = l.tick;
        let Some((doc, used)) = l.entries.get_mut(key) else {
            l.misses += 1;
            return None;
        };
        let (doc, old) = (doc.clone(), std::mem::replace(used, tick));
        l.order.remove(&old);
        l.order.insert(tick, key.to_string());
        l.hits += 1;
        Some(doc)
    }

    pub fn put(&self, key: String, doc: Doc) {
        let n = doc.data.len();
        if n > self.max / 4 {
            return;
        }
        let mut l = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        l.tick += 1;
        let tick = l.tick;
        if let Some((old, used)) = l.entries.remove(&key) {
            l.size -= old.data.len();
            l.order.remove(&used);
        }
        l.order.insert(tick, key.clone());
        l.entries.insert(key, (doc, tick));
        l.size += n;
        while l.size > self.max {
            let Some((_, oldest)) = l.order.pop_first() else {
                break;
            };
            if let Some((d, _)) = l.entries.remove(&oldest) {
                l.size -= d.data.len();
            }
        }
    }

    /// (entries, bytes, hits, misses)
    pub fn stats(&self) -> (usize, usize, u64, u64) {
        let l = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (l.entries.len(), l.size, l.hits, l.misses)
    }
}

impl Default for DocCache {
    fn default() -> Self {
        DocCache::new(DOC_CACHE_BYTES)
    }
}

impl Served {
    fn doc(doc: Doc, content_type: String) -> Self {
        Served {
            content_type,
            size: doc.data.len() as u64,
            sha256: Some(doc.sha256),
            store: None,
            body: Body::Bytes(doc.data),
            outcome: crate::events::Outcome::Hit,
            via: None,
        }
    }

    /// Splits off everything but the body, to put a derived body back in.
    async fn take(self) -> Result<(Shell, Vec<u8>)> {
        let shell = Shell {
            content_type: self.content_type.clone(),
            outcome: self.outcome,
            via: self.via.clone(),
        };
        Ok((shell, self.into_bytes().await?))
    }

    fn replaced(self, doc: Doc) -> Self {
        Shell {
            content_type: self.content_type,
            outcome: self.outcome,
            via: self.via,
        }
        .with(doc)
    }
}

/// A served document without its body.
struct Shell {
    content_type: String,
    outcome: crate::events::Outcome,
    via: Option<String>,
}

impl Shell {
    fn with(self, doc: Doc) -> Served {
        let mut s = Served::doc(doc, self.content_type);
        s.outcome = self.outcome;
        s.via = self.via;
        s
    }
}

impl Service {
    pub fn doc_cache(&self) -> &DocCache {
        &self.docs
    }

    /// Drops what a stored document lists but this repository cannot serve
    /// (npm versions whose tarball is not here, e.g. after a bundle import).
    /// Hosted repositories have no other source, so they always prune;
    /// proxies only while offline, since online they fetch what is missing.
    pub(super) async fn pruned(&self, r: &Repo, p: &str, served: Served) -> Result<Served> {
        let Some(dir) = r.format.listed_files(p) else {
            return Ok(served);
        };
        let prunes = match r.kind {
            RepoKind::Hosted => true,
            RepoKind::Proxy => self.net.offline(),
            RepoKind::Group => false,
        };
        let Some(sha) = served.sha256.clone().filter(|_| prunes) else {
            return Ok(served);
        };
        let present: HashSet<String> = self
            .db
            .list_assets(r.id, &dir)
            .await?
            .into_iter()
            .filter_map(|a| a.path.rsplit('/').next().map(str::to_string))
            .collect();
        let mut names: Vec<&String> = present.iter().collect();
        names.sort();
        let mut h = Sha256::new();
        for n in names {
            h.update(n.as_bytes());
            h.update(b"\n");
        }
        let key = format!(
            "prune|{}|{sha}|{}",
            r.format.name(),
            hex::encode(h.finalize())
        );
        if let Some(doc) = self.docs.get(&key) {
            return Ok(served.replaced(doc));
        }
        let (shell, data) = served.take().await?;
        let fmt = r.format.clone();
        let (data, out) = tokio::task::spawn_blocking(move || {
            let out = fmt.prune(&data, &present);
            (data, out)
        })
        .await
        .map_err(anyhow::Error::from)?;
        let doc = match out {
            Ok(Some(out)) => Doc::new(out),
            Ok(None) => Doc {
                data: data.into(),
                sha256: sha,
            },
            Err(e) => {
                tracing::warn!(repo = %r.name, path = p, err = %e, "pruning failed, serving stored document");
                return Ok(shell.with(Doc {
                    data: data.into(),
                    sha256: sha,
                }));
            }
        };
        self.docs.put(key, doc.clone());
        Ok(shell.with(doc))
    }

    /// Serves a stored document the way the format adjusts it for this server
    /// (npm tarball URLs). The sha256 (the ETag) describes the bytes sent.
    pub async fn rewritten(&self, r: &Repo, served: Served, base: &str) -> Result<Served> {
        let key = served
            .sha256
            .as_ref()
            .map(|sha| format!("rewrite|{}|{base}|{sha}", r.name));
        if let Some(doc) = key.as_deref().and_then(|k| self.docs.get(k)) {
            return Ok(served.replaced(doc));
        }
        let (shell, data) = served.take().await?;
        let (fmt, name, base_owned) = (r.format.clone(), r.name.clone(), base.to_string());
        let (data, out) = tokio::task::spawn_blocking(move || {
            let out = fmt.rewrite(&data, &name, &base_owned);
            (data, out)
        })
        .await
        .map_err(anyhow::Error::from)?;
        let doc = match out {
            Ok(out) => {
                let doc = Doc::new(out);
                if let Some(key) = key {
                    self.docs.put(key, doc.clone());
                }
                doc
            }
            Err(e) => {
                tracing::warn!(repo = %r.name, err = %e, "rewrite failed, serving stored document");
                Doc::new(data)
            }
        };
        Ok(shell.with(doc))
    }

    /// A group's merged document from the members' content hashes, if built before.
    pub(super) fn merged_key(r: &Repo, p: &str, hits: &[(String, Served)]) -> Option<String> {
        let sums: Option<Vec<&str>> = hits.iter().map(|(_, s)| s.sha256.as_deref()).collect();
        Some(format!("merge|{}|{p}|{}", r.name, sums?.join(",")))
    }

    pub(super) fn cached_doc(&self, key: &str) -> Option<Doc> {
        self.docs.get(key)
    }

    pub(super) fn cache_doc(&self, key: String, data: &Bytes, sha256: &str) {
        self.docs.put(
            key,
            Doc {
                data: data.clone(),
                sha256: sha256.to_string(),
            },
        );
    }

    pub(super) fn served_doc(doc: Doc, content_type: &str) -> Served {
        Served::doc(doc, content_type.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(n: usize) -> Doc {
        Doc::new(vec![b'x'; n])
    }

    #[test]
    fn evicts_least_recently_used() {
        let c = DocCache::new(400);
        c.put("a".into(), doc(100));
        c.put("b".into(), doc(100));
        c.put("c".into(), doc(100));
        assert!(c.get("a").is_some()); // a is now the most recent
        c.put("d".into(), doc(100));
        c.put("e".into(), doc(100)); // 500 > 400: b goes
        assert!(c.get("b").is_none());
        for k in ["a", "c", "d", "e"] {
            assert!(c.get(k).is_some(), "{k}");
        }
        assert_eq!(c.stats().1, 400);
    }

    #[test]
    fn skips_documents_over_a_quarter_and_replaces_keys() {
        let c = DocCache::new(400);
        c.put("big".into(), doc(101));
        assert!(c.get("big").is_none());
        c.put("k".into(), doc(50));
        c.put("k".into(), doc(80));
        assert_eq!(c.get("k").unwrap().data.len(), 80);
        let (entries, bytes, hits, misses) = c.stats();
        assert_eq!((entries, bytes, hits, misses), (1, 80, 1, 1));
    }
}
