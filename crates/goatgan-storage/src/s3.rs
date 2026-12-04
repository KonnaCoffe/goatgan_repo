//! Blobs in an S3-compatible bucket (AWS S3, MinIO, Ceph RGW, ...) through
//! `object_store`. Keys mirror the local layout: `<prefix>/<ab>/<cd>/<sha256>`.

use std::fmt;
use std::io;
use std::path::Path as FsPath;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::TryStreamExt;
use object_store::aws::AmazonS3Builder;
use object_store::buffered::BufWriter;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::io::StreamReader;

use crate::{check_id, is_hex_name, sha256_hex, BlobInfo, BlobReader, BlobStore, Error, Result};

/// Files up to this size go up in one PUT; larger ones as multipart uploads
/// with parts of this size (S3 needs at least 5 MiB per part).
pub const DEFAULT_PART_SIZE: usize = 16 * 1024 * 1024;

/// `storages.<name>.s3` in goatgan.yaml. Empty strings mean "not set": credentials and
/// region then come from the standard `AWS_*` environment variables.
#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct S3Config {
    /// `http(s)://host:port` of an S3-compatible server. Empty: AWS S3.
    pub endpoint: String,
    pub bucket: String,
    /// Empty: `AWS_REGION` / `AWS_DEFAULT_REGION`, else `us-east-1`.
    pub region: String,
    /// Key prefix inside the bucket, e.g. `goatgan/blobs`.
    pub prefix: String,
    /// `https://host/bucket/key` instead of `https://bucket.host/key`.
    /// Unset: path style with `endpoint`, virtual-hosted style on AWS.
    pub path_style: Option<bool>,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: String,
}

impl fmt::Debug for S3Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let set = |s: &str| if s.is_empty() { "" } else { "***" };
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("prefix", &self.prefix)
            .field("path_style", &self.path_style)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &set(&self.secret_access_key))
            .field("session_token", &set(&self.session_token))
            .finish()
    }
}

pub struct S3Store {
    store: Arc<dyn ObjectStore>,
    prefix: String,
    part_size: usize,
}

fn backend(e: object_store::Error) -> Error {
    match e {
        object_store::Error::NotFound { .. } => Error::NotFound,
        e => Error::Io(e.into()),
    }
}

/// `https://host:9000` + `bucket` → `https://bucket.host:9000`.
fn virtual_host(endpoint: &str, bucket: &str) -> String {
    match endpoint.split_once("://") {
        Some((scheme, host)) => format!("{scheme}://{bucket}.{host}"),
        None => format!("{bucket}.{endpoint}"),
    }
}

impl S3Store {
    /// Builds the client. Nothing is contacted until the first request.
    pub fn new(cfg: &S3Config) -> Result<Self> {
        let invalid = |m: String| Error::Io(io::Error::new(io::ErrorKind::InvalidInput, m));
        if cfg.bucket.is_empty() {
            return Err(invalid("s3.bucket is required".into()));
        }
        let mut b = AmazonS3Builder::from_env().with_bucket_name(&cfg.bucket);
        if !cfg.region.is_empty() {
            b = b.with_region(&cfg.region);
        }
        let endpoint = cfg.endpoint.trim_end_matches('/');
        let path_style = cfg.path_style.unwrap_or(!endpoint.is_empty());
        if !endpoint.is_empty() {
            b = b.with_allow_http(endpoint.starts_with("http://"));
            b = if path_style {
                b.with_endpoint(endpoint)
            } else {
                // object_store takes a virtual-hosted endpoint as the bucket's own URL.
                b.with_endpoint(virtual_host(endpoint, &cfg.bucket))
            };
        }
        b = b.with_virtual_hosted_style_request(!path_style);
        if !cfg.access_key_id.is_empty() {
            b = b.with_access_key_id(&cfg.access_key_id);
        }
        if !cfg.secret_access_key.is_empty() {
            b = b.with_secret_access_key(&cfg.secret_access_key);
        }
        if !cfg.session_token.is_empty() {
            b = b.with_token(&cfg.session_token);
        }
        let store = b.build().map_err(|e| invalid(format!("s3: {e}")))?;
        Ok(Self::with_store(Arc::new(store), &cfg.prefix))
    }

    /// Wraps any `object_store` backend (tests use the in-memory one).
    pub fn with_store(store: Arc<dyn ObjectStore>, prefix: &str) -> Self {
        Self {
            store,
            prefix: prefix.trim_matches('/').to_string(),
            part_size: DEFAULT_PART_SIZE,
        }
    }

    pub fn with_part_size(mut self, part_size: usize) -> Self {
        self.part_size = part_size;
        self
    }

    fn key(&self, id: &str) -> Result<Path> {
        check_id(id)?;
        let rel = format!("{}/{}/{id}", &id[..2], &id[2..4]);
        Ok(Path::from(if self.prefix.is_empty() {
            rel
        } else {
            format!("{}/{rel}", self.prefix)
        }))
    }

    async fn has(&self, key: &Path) -> Result<bool> {
        match self.store.head(key).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(backend(e)),
        }
    }

    /// Streams the file up: one PUT if it fits in a part, multipart otherwise.
    /// S3 publishes the object only when the upload completes.
    async fn upload(&self, file: &FsPath, key: Path) -> Result<()> {
        let mut src = tokio::fs::File::open(file).await?;
        let mut w = BufWriter::with_capacity(self.store.clone(), key, self.part_size);
        let chunk = self.part_size.min(1024 * 1024);
        let sent: Result<()> = async {
            loop {
                let mut buf = BytesMut::with_capacity(chunk);
                while buf.len() < chunk {
                    if src.read_buf(&mut buf).await? == 0 {
                        break;
                    }
                }
                if buf.is_empty() {
                    return Ok(());
                }
                w.put(buf.freeze()).await.map_err(backend)?;
            }
        }
        .await;
        if let Err(e) = sent {
            let _ = w.abort().await;
            return Err(e);
        }
        w.shutdown().await?;
        Ok(())
    }
}

#[async_trait]
impl BlobStore for S3Store {
    async fn put_file(&self, file: &FsPath, sha256: &str) -> Result<()> {
        let key = self.key(sha256)?;
        if !self.has(&key).await? {
            self.upload(file, key).await?;
        }
        let _ = tokio::fs::remove_file(file).await;
        Ok(())
    }

    async fn put_bytes(&self, data: &[u8]) -> Result<String> {
        let id = sha256_hex(data);
        let key = self.key(&id)?;
        if !self.has(&key).await? {
            self.store
                .put(&key, Bytes::copy_from_slice(data).into())
                .await
                .map_err(backend)?;
        }
        Ok(id)
    }

    async fn open(&self, sha256: &str) -> Result<BlobReader> {
        let got = self.store.get(&self.key(sha256)?).await.map_err(backend)?;
        Ok(Box::pin(StreamReader::new(
            got.into_stream().map_err(io::Error::from),
        )))
    }

    async fn open_range(&self, sha256: &str, start: u64, len: u64) -> Result<BlobReader> {
        let opts = object_store::GetOptions {
            range: Some(object_store::GetRange::Bounded(start..start + len)),
            ..Default::default()
        };
        let got = self
            .store
            .get_opts(&self.key(sha256)?, opts)
            .await
            .map_err(backend)?;
        Ok(Box::pin(StreamReader::new(
            got.into_stream().map_err(io::Error::from),
        )))
    }

    async fn exists(&self, sha256: &str) -> Result<bool> {
        self.has(&self.key(sha256)?).await
    }

    async fn delete(&self, sha256: &str) -> Result<()> {
        match self.store.delete(&self.key(sha256)?).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(backend(e)),
        }
    }

    /// S3 lists keys in byte order, which is id order under the fixed layout.
    /// Incomplete multipart uploads are not listed; a bucket lifecycle rule
    /// (`AbortIncompleteMultipartUpload`) removes them.
    async fn list(&self, after: Option<&str>, limit: usize) -> Result<Vec<BlobInfo>> {
        let prefix = (!self.prefix.is_empty()).then(|| Path::from(self.prefix.as_str()));
        let mut objects = match after {
            Some(a) => self.store.list_with_offset(prefix.as_ref(), &self.key(a)?),
            None => self.store.list(prefix.as_ref()),
        };
        let mut out = Vec::new();
        while let Some(meta) = objects.try_next().await.map_err(backend)? {
            let Some(id) = meta.location.filename().filter(|f| is_hex_name(f, 64)) else {
                continue;
            };
            // Only `<prefix>/<ab>/<cd>/<id>`: anything else in the prefix is not ours.
            if self.key(id).ok().as_ref() != Some(&meta.location) {
                continue;
            }
            out.push(BlobInfo {
                sha256: id.to_string(),
                size: meta.size,
                modified: Some(meta.last_modified.timestamp()),
            });
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use object_store::memory::InMemory;

    async fn read_all(s: &S3Store, id: &str) -> Vec<u8> {
        let mut out = Vec::new();
        s.open(id)
            .await
            .unwrap()
            .read_to_end(&mut out)
            .await
            .unwrap();
        out
    }

    #[tokio::test]
    async fn layout_dedup_and_delete() {
        let mem = Arc::new(InMemory::new());
        let s = S3Store::with_store(mem.clone(), "/goatgan/blobs/");
        let id = s.put_bytes(b"hello").await.unwrap();
        assert_eq!(id, sha256_hex(b"hello"));
        let key = Path::from(format!("goatgan/blobs/{}/{}/{id}", &id[..2], &id[2..4]));
        assert!(mem.head(&key).await.is_ok());
        assert_eq!(s.put_bytes(b"hello").await.unwrap(), id);
        assert!(s.exists(&id).await.unwrap());
        assert_eq!(read_all(&s, &id).await, b"hello");

        let mut part = Vec::new();
        s.open_range(&id, 1, 3)
            .await
            .unwrap()
            .read_to_end(&mut part)
            .await
            .unwrap();
        assert_eq!(part, b"ell");

        s.delete(&id).await.unwrap();
        s.delete(&id).await.unwrap();
        assert!(!s.exists(&id).await.unwrap());
        assert!(matches!(s.open(&id).await, Err(Error::NotFound)));
        assert!(matches!(
            s.open("../etc/passwd").await,
            Err(Error::InvalidId(_))
        ));
    }

    #[tokio::test]
    async fn put_file_uploads_in_parts_and_removes_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let s = S3Store::with_store(Arc::new(InMemory::new()), "").with_part_size(64 * 1024);
        // Not a multiple of the part size, so the last part is short.
        let data: Vec<u8> = (0..300_001u32).map(|i| (i % 251) as u8).collect();
        let id = sha256_hex(&data);
        let f = dir.path().join("spool");
        std::fs::write(&f, &data).unwrap();
        s.put_file(&f, &id).await.unwrap();
        assert!(!f.exists());
        assert_eq!(read_all(&s, &id).await, data);

        // Already stored: the spool file is dropped without uploading.
        std::fs::write(&f, b"ignored").unwrap();
        s.put_file(&f, &id).await.unwrap();
        assert!(!f.exists());
        assert_eq!(read_all(&s, &id).await, data);

        let empty = sha256_hex(b"");
        std::fs::write(&f, b"").unwrap();
        s.put_file(&f, &empty).await.unwrap();
        assert!(read_all(&s, &empty).await.is_empty());
    }

    #[tokio::test]
    async fn lists_only_blobs_in_id_order() {
        let mem = Arc::new(InMemory::new());
        let s = S3Store::with_store(mem.clone(), "goatgan");
        let mut ids = Vec::new();
        for i in 0..9u8 {
            ids.push(s.put_bytes(&[i, i]).await.unwrap());
        }
        ids.sort();
        mem.put(
            &Path::from("goatgan/notes.txt"),
            Bytes::from_static(b"x").into(),
        )
        .await
        .unwrap();
        mem.put(
            &Path::from("other/aa/bb/x"),
            Bytes::from_static(b"x").into(),
        )
        .await
        .unwrap();
        let all = s.list(None, 100).await.unwrap();
        assert_eq!(
            all.iter().map(|b| b.sha256.clone()).collect::<Vec<_>>(),
            ids
        );
        assert!(all.iter().all(|b| b.size == 2 && b.modified.is_some()));
        let page = s.list(Some(&ids[3]), 2).await.unwrap();
        assert_eq!(
            page.iter().map(|b| b.sha256.clone()).collect::<Vec<_>>(),
            ids[4..6]
        );
    }

    #[test]
    fn config_parses_and_hides_secrets() {
        let c: S3Config = serde_yaml::from_str(
            "{ endpoint: 'http://minio:9000', bucket: b, accessKeyId: k, secretAccessKey: s3cr3t, pathStyle: false }",
        )
        .unwrap();
        assert_eq!(c.path_style, Some(false));
        assert!(!format!("{c:?}").contains("s3cr3t"));
        assert!(S3Store::new(&c).is_ok());
        assert!(S3Store::new(&S3Config::default()).is_err());
        assert_eq!(
            virtual_host("https://s3.local:9000", "b"),
            "https://b.s3.local:9000"
        );
    }
}
