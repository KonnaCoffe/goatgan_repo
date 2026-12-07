//! Kept token values: a token created with `keep` stores its value sealed with
//! AES-256-GCM under a key in `<data>/token.key`, so an administrator can read
//! it again after confirming their password (`tokens.reveal`). Other tokens
//! keep only their hash, as before.
//!
//! The key file is made on first use. A copy of the database alone does not
//! give the values away; the database and the key file together do.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{anyhow, bail, Context};
use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use base64::Engine;

const KEY_FILE: &str = "token.key";
const VERSION: &str = "v1:";

#[derive(Default)]
pub struct Vault {
    key: OnceLock<LessSafeKey>,
}

impl Vault {
    /// `token` sealed for the row whose hash is `token_hash`.
    pub fn seal(&self, data_dir: &Path, token: &str, token_hash: &str) -> anyhow::Result<String> {
        let key = self.key(data_dir)?;
        let nonce: [u8; NONCE_LEN] = crate::auth::random_bytes();
        let mut buf = token.as_bytes().to_vec();
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(token_hash.as_bytes()),
            &mut buf,
        )
        .map_err(|_| anyhow!("sealing a token"))?;
        let mut out = nonce.to_vec();
        out.extend_from_slice(&buf);
        Ok(format!(
            "{VERSION}{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(out)
        ))
    }

    /// The value sealed by [`Vault::seal`] for the same `token_hash`.
    pub fn open(&self, data_dir: &Path, sealed: &str, token_hash: &str) -> anyhow::Result<String> {
        let key = self.key(data_dir)?;
        let raw = sealed
            .strip_prefix(VERSION)
            .and_then(|s| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(s)
                    .ok()
            })
            .filter(|r| r.len() > NONCE_LEN)
            .ok_or_else(|| anyhow!("a kept token value is malformed"))?;
        let (nonce, sealed) = raw.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| anyhow!("nonce"))?;
        let mut buf = sealed.to_vec();
        let plain = key
            .open_in_place(nonce, Aad::from(token_hash.as_bytes()), &mut buf)
            .map_err(|_| anyhow!("a kept token value does not open with {KEY_FILE}"))?;
        let token = String::from_utf8(plain.to_vec())?;
        if crate::auth::hash_token(&token) != token_hash {
            bail!("a kept token value does not match its token");
        }
        Ok(token)
    }

    fn key(&self, data_dir: &Path) -> anyhow::Result<&LessSafeKey> {
        if let Some(k) = self.key.get() {
            return Ok(k);
        }
        let bytes = load_or_create(&data_dir.join(KEY_FILE))?;
        let key = LessSafeKey::new(
            UnboundKey::new(&AES_256_GCM, &bytes).map_err(|_| anyhow!("token key"))?,
        );
        Ok(self.key.get_or_init(|| key))
    }
}

/// The 32-byte key in `file` (hex), made if it is not there yet.
fn load_or_create(file: &PathBuf) -> anyhow::Result<Vec<u8>> {
    let fresh: [u8; 32] = crate::auth::random_bytes();
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    // Private from the moment it exists: a handle opened before a later
    // chmod would keep reading.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(file) {
        Ok(mut f) => {
            writeln!(f, "{}", hex::encode(fresh))?;
            f.sync_all()?;
            tracing::info!(file = %file.display(), "created the key for kept token values");
            Ok(fresh.to_vec())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let text = std::fs::read_to_string(file)
                .with_context(|| format!("reading {}", file.display()))?;
            let bytes = hex::decode(text.trim())
                .ok()
                .filter(|b| b.len() == 32)
                .ok_or_else(|| anyhow!("{} is not a 32-byte hex key", file.display()))?;
            Ok(bytes)
        }
        Err(e) => Err(e).with_context(|| format!("creating {}", file.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seals_and_opens_for_its_own_token_only() {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::default();
        let token = crate::auth::new_token();
        let hash = crate::auth::hash_token(&token);
        let sealed = v.seal(dir.path(), &token, &hash).unwrap();
        assert!(!sealed.contains(&token));
        assert_eq!(v.open(dir.path(), &sealed, &hash).unwrap(), token);

        // Moved to another row, it does not open.
        let other = crate::auth::hash_token("goatgan_other");
        assert!(v.open(dir.path(), &sealed, &other).is_err());

        // A fresh process reads the same key file.
        assert_eq!(
            Vault::default().open(dir.path(), &sealed, &hash).unwrap(),
            token
        );

        // Another key does not open it.
        let elsewhere = tempfile::tempdir().unwrap();
        assert!(Vault::default()
            .open(elsewhere.path(), &sealed, &hash)
            .is_err());
    }
}
