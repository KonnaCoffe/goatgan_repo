//! Archives sent with `POST /api/admin/uploads`, held in temporary files
//! until an `import.archive` command takes them (or they expire).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use tokio::io::AsyncWriteExt;

use crate::importer::Kind;

/// An upload nobody imports is deleted after this long.
pub const KEEP: Duration = Duration::from_secs(3600);

pub struct Upload {
    pub path: tempfile::TempPath,
    pub kind: Kind,
    pub size: u64,
    /// The file name the client gave, for the job's description.
    pub name: String,
    at: Instant,
}

pub struct Uploads {
    dir: PathBuf,
    held: Mutex<HashMap<String, Upload>>,
}

#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("the body is neither a zip nor a tar.gz archive")]
    NotAnArchive,
    #[error(transparent)]
    Io(#[from] anyhow::Error),
}

impl Uploads {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            held: Mutex::default(),
        }
    }

    /// Writes a request body to a temporary file and keeps it under a new id.
    pub async fn receive<S, E>(
        &self,
        mut body: S,
        name: &str,
    ) -> Result<(String, Kind, u64), UploadError>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin,
        E: Into<anyhow::Error>,
    {
        self.prune();
        let tmp = tempfile::Builder::new()
            .prefix("archive-")
            .tempfile_in(&self.dir)
            .map_err(anyhow::Error::from)?;
        let path = tmp.into_temp_path();
        let mut file = tokio::fs::File::create(&path)
            .await
            .map_err(anyhow::Error::from)?;
        let mut head = Vec::with_capacity(8);
        let mut size = 0u64;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(Into::into)?;
            if head.len() < 8 {
                head.extend(chunk.iter().take(8 - head.len()));
            }
            size += chunk.len() as u64;
            file.write_all(&chunk).await.map_err(anyhow::Error::from)?;
        }
        file.flush().await.map_err(anyhow::Error::from)?;
        let kind = Kind::sniff(&head).ok_or(UploadError::NotAnArchive)?;
        let id = crate::auth::new_password();
        self.held.lock().unwrap().insert(
            id.clone(),
            Upload {
                path,
                kind,
                size,
                name: name.to_string(),
                at: Instant::now(),
            },
        );
        Ok((id, kind, size))
    }

    /// Hands an upload over (once).
    pub fn take(&self, id: &str) -> Option<Upload> {
        self.prune();
        self.held.lock().unwrap().remove(id)
    }

    fn prune(&self) {
        // Dropping an Upload deletes its file.
        self.held
            .lock()
            .unwrap()
            .retain(|_, u| u.at.elapsed() < KEEP);
    }
}
