//! Content-addressed blob storage. Blobs are keyed by their lowercase hex
//! sha256; metadata (which path points at which blob) lives elsewhere.

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt};

mod s3;
pub use s3::{S3Config, S3Store, DEFAULT_PART_SIZE};

pub type BlobReader = Pin<Box<dyn AsyncRead + Send>>;

/// One stored blob, as [`BlobStore::list`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobInfo {
    pub sha256: String,
    pub size: u64,
    /// When the blob was written (Unix seconds), if the store knows.
    pub modified: Option<i64>,
}

/// Leftover temporary files a store removed ([`BlobStore::clean_temp`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cleaned {
    pub files: u64,
    pub bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("blob not found")]
    NotFound,
    #[error("invalid blob id {0:?}")]
    InvalidId(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// A blob store: [`LocalStore`] or [`S3Store`]. Callers spool uploads to
/// their own temporary directory and hand the finished file to `put_file`.
#[async_trait]
pub trait BlobStore: Send + Sync + 'static {
    /// Moves (or uploads) a fully written local file into the store under `sha256`.
    /// The caller guarantees the hash matches the file content.
    async fn put_file(&self, file: &Path, sha256: &str) -> Result<()>;
    /// Stores bytes and returns their sha256.
    async fn put_bytes(&self, data: &[u8]) -> Result<String>;
    async fn open(&self, sha256: &str) -> Result<BlobReader>;
    /// `len` bytes from offset `start`. The caller keeps the range inside the
    /// blob. The default reads and drops the first `start` bytes.
    async fn open_range(&self, sha256: &str, start: u64, len: u64) -> Result<BlobReader> {
        let mut r = self.open(sha256).await?;
        tokio::io::copy(&mut (&mut r).take(start), &mut tokio::io::sink()).await?;
        Ok(Box::pin(r.take(len)))
    }
    async fn exists(&self, sha256: &str) -> Result<bool>;
    async fn delete(&self, sha256: &str) -> Result<()>;
    /// Up to `limit` blobs whose id sorts after `after` (all when `None`),
    /// in ascending id order. Files that are not blobs are skipped.
    async fn list(&self, after: Option<&str>, limit: usize) -> Result<Vec<BlobInfo>>;
    /// Removes the store's own temporary files older than `older_than`
    /// seconds (left behind by a crash). Stores without any do nothing.
    async fn clean_temp(&self, _older_than: u64) -> Result<Cleaned> {
        Ok(Cleaned::default())
    }
}

fn unix(t: std::time::SystemTime) -> Option<i64> {
    t.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

fn is_hex_name(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Sorted names of the entries of `dir` that pass `keep` (none if it is missing).
async fn sorted_names(dir: &Path, keep: impl Fn(&str) -> bool) -> io::Result<Vec<String>> {
    let mut rd = match tokio::fs::read_dir(dir).await {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    while let Some(e) = rd.next_entry().await? {
        if let Some(n) = e.file_name().to_str().filter(|n| keep(n)) {
            names.push(n.to_string());
        }
    }
    names.sort();
    Ok(names)
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn check_id(id: &str) -> Result<()> {
    if id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(Error::InvalidId(id.to_string()))
    }
}

/// Stores blobs as `<root>/<ab>/<cd>/<sha256>`. Files are written to a
/// temporary name in the same directory tree and renamed, so a reader never
/// sees a partial blob.
pub struct LocalStore {
    root: PathBuf,
    fsync: bool,
}

impl LocalStore {
    pub async fn open(root: impl Into<PathBuf>, fsync: bool) -> Result<Self> {
        let root = root.into();
        tokio::fs::create_dir_all(root.join("tmp")).await?;
        Ok(Self { root, fsync })
    }

    /// Staging for `put_bytes` and for files that arrive from another file system.
    fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        check_id(id)?;
        Ok(self.root.join(&id[..2]).join(&id[2..4]).join(id))
    }

    async fn place(&self, src: &Path, id: &str) -> Result<()> {
        let dst = self.path(id)?;
        if tokio::fs::try_exists(&dst).await? {
            // Same content already stored: deduplicate.
            let _ = tokio::fs::remove_file(src).await;
            return Ok(());
        }
        if self.fsync {
            tokio::fs::File::open(src).await?.sync_all().await?;
        }
        tokio::fs::create_dir_all(dst.parent().expect("blob path has parent")).await?;
        if tokio::fs::rename(src, &dst).await.is_ok() {
            return Ok(());
        }
        // The spool directory may be on another file system: copy next to
        // the store first so the final step is still an atomic rename.
        let tmp = tempfile::Builder::new()
            .prefix("move-")
            .tempfile_in(self.tmp_dir())?
            .into_temp_path();
        tokio::fs::copy(src, &tmp).await?;
        if self.fsync {
            tokio::fs::File::open(&tmp).await?.sync_all().await?;
        }
        tokio::fs::rename(&tmp, &dst).await?;
        let _ = tokio::fs::remove_file(src).await;
        Ok(())
    }
}

#[async_trait]
impl BlobStore for LocalStore {
    async fn put_file(&self, file: &Path, sha256: &str) -> Result<()> {
        self.place(file, sha256).await
    }

    async fn put_bytes(&self, data: &[u8]) -> Result<String> {
        let id = sha256_hex(data);
        if self.exists(&id).await? {
            return Ok(id);
        }
        let tmp = tempfile::Builder::new()
            .prefix("put-")
            .tempfile_in(self.tmp_dir())?;
        let (_, tmp_path) = tmp.keep().map_err(|e| e.error)?;
        tokio::fs::write(&tmp_path, data).await?;
        self.place(&tmp_path, &id).await?;
        Ok(id)
    }

    async fn open(&self, sha256: &str) -> Result<BlobReader> {
        match tokio::fs::File::open(self.path(sha256)?).await {
            Ok(f) => Ok(Box::pin(f)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(Error::NotFound),
            Err(e) => Err(e.into()),
        }
    }

    async fn open_range(&self, sha256: &str, start: u64, len: u64) -> Result<BlobReader> {
        let mut f = match tokio::fs::File::open(self.path(sha256)?).await {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Error::NotFound),
            Err(e) => return Err(e.into()),
        };
        f.seek(io::SeekFrom::Start(start)).await?;
        Ok(Box::pin(f.take(len)))
    }

    async fn exists(&self, sha256: &str) -> Result<bool> {
        Ok(tokio::fs::try_exists(self.path(sha256)?).await?)
    }

    async fn delete(&self, sha256: &str) -> Result<()> {
        match tokio::fs::remove_file(self.path(sha256)?).await {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Walks `<ab>/<cd>/` in name order, starting at `after`'s directories.
    async fn list(&self, after: Option<&str>, limit: usize) -> Result<Vec<BlobInfo>> {
        if let Some(a) = after {
            check_id(a)?;
        }
        let mut out = Vec::new();
        let dirs = |n: &str| is_hex_name(n, 2);
        for ab in sorted_names(&self.root, dirs).await? {
            if after.is_some_and(|a| ab.as_str() < &a[..2]) {
                continue;
            }
            let ab_dir = self.root.join(&ab);
            for cd in sorted_names(&ab_dir, dirs).await? {
                if after.is_some_and(|a| (ab.as_str(), cd.as_str()) < (&a[..2], &a[2..4])) {
                    continue;
                }
                let dir = ab_dir.join(&cd);
                let prefix = format!("{ab}{cd}");
                let files =
                    sorted_names(&dir, |n| is_hex_name(n, 64) && n.starts_with(&prefix)).await?;
                for f in files {
                    if after.is_some_and(|a| f.as_str() <= a) {
                        continue;
                    }
                    let meta = match tokio::fs::metadata(dir.join(&f)).await {
                        Ok(m) if m.is_file() => m,
                        Ok(_) => continue,
                        // Deleted while listing.
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e.into()),
                    };
                    out.push(BlobInfo {
                        sha256: f,
                        size: meta.len(),
                        modified: meta.modified().ok().and_then(unix),
                    });
                    if out.len() >= limit {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }

    /// `put-*` and `move-*` files in `<root>/tmp`.
    async fn clean_temp(&self, older_than: u64) -> Result<Cleaned> {
        let mut done = Cleaned::default();
        let now = std::time::SystemTime::now();
        let tmp = self.tmp_dir();
        for name in sorted_names(&tmp, |_| true).await? {
            let path = tmp.join(&name);
            let Ok(meta) = tokio::fs::metadata(&path).await else {
                continue;
            };
            let age = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .map_or(0, |d| d.as_secs());
            if !meta.is_file() || age < older_than {
                continue;
            }
            if tokio::fs::remove_file(&path).await.is_ok() {
                done.files += 1;
                done.bytes += meta.len();
            }
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn round_trip_and_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let s = LocalStore::open(dir.path(), false).await.unwrap();
        let id = s.put_bytes(b"hello").await.unwrap();
        assert_eq!(id, sha256_hex(b"hello"));
        assert_eq!(s.put_bytes(b"hello").await.unwrap(), id);
        let mut out = String::new();
        s.open(&id)
            .await
            .unwrap()
            .read_to_string(&mut out)
            .await
            .unwrap();
        assert_eq!(out, "hello");
        s.delete(&id).await.unwrap();
        assert!(matches!(s.open(&id).await, Err(Error::NotFound)));
        assert!(matches!(
            s.open("../etc/passwd").await,
            Err(Error::InvalidId(_))
        ));
    }

    #[tokio::test]
    async fn reads_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let s = LocalStore::open(dir.path(), false).await.unwrap();
        let id = s.put_bytes(b"0123456789").await.unwrap();
        let mut out = String::new();
        let mut r = s.open_range(&id, 3, 4).await.unwrap();
        r.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "3456");
        // The trait's default, as stores without their own use it.
        struct Plain(LocalStore);
        #[async_trait]
        impl BlobStore for Plain {
            async fn put_file(&self, f: &Path, id: &str) -> Result<()> {
                self.0.put_file(f, id).await
            }
            async fn put_bytes(&self, d: &[u8]) -> Result<String> {
                self.0.put_bytes(d).await
            }
            async fn open(&self, id: &str) -> Result<BlobReader> {
                self.0.open(id).await
            }
            async fn exists(&self, id: &str) -> Result<bool> {
                self.0.exists(id).await
            }
            async fn delete(&self, id: &str) -> Result<()> {
                self.0.delete(id).await
            }
            async fn list(&self, after: Option<&str>, limit: usize) -> Result<Vec<BlobInfo>> {
                self.0.list(after, limit).await
            }
        }
        let p = Plain(s);
        out.clear();
        let mut r = p.open_range(&id, 8, 2).await.unwrap();
        r.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "89");
        assert!(matches!(
            p.0.open_range(&sha256_hex(b"x"), 0, 1).await,
            Err(Error::NotFound)
        ));
    }

    #[tokio::test]
    async fn lists_in_id_order_by_pages_and_cleans_temp() {
        let dir = tempfile::tempdir().unwrap();
        let s = LocalStore::open(dir.path(), false).await.unwrap();
        let mut ids: Vec<String> = Vec::new();
        for i in 0..20u8 {
            ids.push(s.put_bytes(&[i]).await.unwrap());
        }
        ids.sort();
        // Not blobs: ignored.
        std::fs::write(dir.path().join("tmp/put-x"), b"junk").unwrap();
        std::fs::write(dir.path().join(&ids[0][..2]).join("stray.txt"), b"x").unwrap();

        let all = s.list(None, 100).await.unwrap();
        assert_eq!(
            all.iter().map(|b| &b.sha256).collect::<Vec<_>>(),
            ids.iter().collect::<Vec<_>>()
        );
        assert!(all.iter().all(|b| b.size == 1 && b.modified.is_some()));

        let mut paged = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = s.list(after.as_deref(), 7).await.unwrap();
            if page.is_empty() {
                break;
            }
            after = page.last().map(|b| b.sha256.clone());
            paged.extend(page.into_iter().map(|b| b.sha256));
        }
        assert_eq!(paged, ids);
        assert!(s.list(Some("zz"), 1).await.is_err());

        assert_eq!(s.clean_temp(3600).await.unwrap(), Cleaned::default());
        let c = s.clean_temp(0).await.unwrap();
        assert_eq!((c.files, c.bytes), (1, 4));
        assert!(!dir.path().join("tmp/put-x").exists());
    }
}
