//! Files sent with `POST /api/admin/uploads`, held in temporary files until
//! they are registered or imported (or they expire).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use tokio::io::AsyncWriteExt;

use crate::importer::Kind;

/// An upload nobody takes is deleted after this long.
pub const KEEP: Duration = Duration::from_secs(3600);

pub struct Upload {
    pub path: tempfile::TempPath,
    /// `None` when the file is neither zip nor tar.gz.
    pub kind: Option<Kind>,
    pub size: u64,
    /// The file name the client gave.
    pub name: String,
    at: Instant,
}

pub struct Uploads {
    dir: PathBuf,
    held: Arc<Mutex<HashMap<String, Upload>>>,
}

impl Uploads {
    pub fn new(dir: PathBuf) -> Self {
        remove_leftovers(&dir);
        Self {
            dir,
            held: Arc::default(),
        }
    }

    /// Writes a request body to a temporary file and keeps it under a new id.
    pub async fn receive<S, E>(
        &self,
        mut body: S,
        name: &str,
    ) -> anyhow::Result<(String, PathBuf, Option<Kind>, u64)>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin,
        E: Into<anyhow::Error>,
    {
        self.prune();
        let tmp = tempfile::Builder::new()
            .prefix("archive-")
            .tempfile_in(&self.dir)?;
        let path = tmp.into_temp_path();
        let mut file = tokio::fs::File::create(&path).await?;
        let mut head = Vec::with_capacity(8);
        let mut size = 0u64;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(Into::into)?;
            if head.len() < 8 {
                head.extend(chunk.iter().take(8 - head.len()));
            }
            size += chunk.len() as u64;
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        let kind = Kind::sniff(&head);
        let at = path.to_path_buf();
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
        // An upload nobody comes back for goes when it expires.
        let (held, gone) = (Arc::downgrade(&self.held), id.clone());
        tokio::spawn(async move {
            tokio::time::sleep(KEEP).await;
            if let Some(held) = held.upgrade() {
                let mut held = held.lock().unwrap();
                if held.get(&gone).is_some_and(|u| u.at.elapsed() >= KEEP) {
                    held.remove(&gone);
                }
            }
        });
        Ok((id, at, kind, size))
    }

    /// Hands an upload over (once).
    pub fn take(&self, id: &str) -> Option<Upload> {
        self.prune();
        self.held.lock().unwrap().remove(id)
    }

    /// Returns an upload that could not be used, so it can be tried again.
    pub fn restore(&self, id: &str, upload: Upload) {
        self.held.lock().unwrap().insert(id.to_string(), upload);
    }

    fn prune(&self) {
        // Dropping an Upload deletes its file.
        self.held
            .lock()
            .unwrap()
            .retain(|_, u| u.at.elapsed() < KEEP);
    }
}

/// Deletes upload files an earlier run of the server left behind. Only old
/// ones, in case another process is using the folder.
fn remove_leftovers(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|d| d >= KEEP));
        if old && e.file_name().to_string_lossy().starts_with("archive-") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}
