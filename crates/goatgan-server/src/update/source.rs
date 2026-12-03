//! Where releases come from: GitHub releases, or anything laid out the same
//! way (`update.source`, e.g. a raw repository caching them):
//! `<source>/latest/download/<file>` and `<source>/download/v<version>/<file>`.

use std::path::Path;

use anyhow::{bail, Context};
use ed25519_dalek::VerifyingKey;
use futures::StreamExt;
use tokio::io::AsyncWriteExt;

use super::{package_name, sha256_file, verify_sums, version_of_package, Sums, SUMS, SUMS_SIG};

pub const DEFAULT_SOURCE: &str = "https://github.com/KonnaCoffe/goatgan_repo/releases";

/// A release's signed file list.
pub struct Release {
    pub version: semver::Version,
    pub sums: Sums,
    base: String,
}

fn client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("goatgan/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(600))
        .build()?)
}

async fn get_bytes(c: &reqwest::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    let resp = c
        .get(url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    if !resp.status().is_success() {
        bail!("GET {url}: {}", resp.status());
    }
    Ok(resp.bytes().await?.to_vec())
}

/// The latest release (`version: None`) or a given one, with its signature checked.
pub async fn release(
    source: &str,
    version: Option<&semver::Version>,
    keys: &[VerifyingKey],
) -> anyhow::Result<Release> {
    let source = source.trim_end_matches('/');
    let base = match version {
        Some(v) => format!("{source}/download/v{v}"),
        None => format!("{source}/latest/download"),
    };
    let c = client()?;
    let sums_bytes = get_bytes(&c, &format!("{base}/{SUMS}")).await?;
    let sig = get_bytes(&c, &format!("{base}/{SUMS_SIG}")).await?;
    verify_sums(&sums_bytes, &sig, keys)?;
    let sums = Sums::parse(&String::from_utf8_lossy(&sums_bytes))?;
    let found = sums
        .0
        .keys()
        .find_map(|n| version_of_package(n))
        .context("the release has no update package for this platform")?;
    if version.is_some_and(|v| *v != found) {
        bail!("the release lists {found}, not {}", version.unwrap());
    }
    // `latest` moves; pin the download to the version its list named.
    Ok(Release {
        base: format!("{source}/download/v{found}"),
        version: found,
        sums,
    })
}

impl Release {
    /// Downloads this platform's update package to `dest` and checks it
    /// against the signed list.
    pub async fn download(&self, dest: &Path) -> anyhow::Result<()> {
        let name = package_name(&self.version.to_string());
        let want = self
            .sums
            .get(&name)
            .with_context(|| format!("{name} is not in the release"))?
            .to_string();
        let url = format!("{}/{name}", self.base);
        let resp = client()?
            .get(&url)
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        if !resp.status().is_success() {
            bail!("GET {url}: {}", resp.status());
        }
        let mut out = tokio::fs::File::create(dest).await?;
        let mut body = resp.bytes_stream();
        let mut size = 0u64;
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            size += chunk.len() as u64;
            if size > super::package::MAX_BYTES {
                bail!("{name} is larger than expected");
            }
            out.write_all(&chunk).await?;
        }
        out.flush().await?;
        drop(out);
        if sha256_file(dest)? != want {
            bail!("{name} does not match the release's SHA256SUMS");
        }
        Ok(())
    }
}
