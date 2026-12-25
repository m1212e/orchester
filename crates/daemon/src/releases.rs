//! Where releases of orchester-os are fetched from (D19.5).

use anyhow::Context;
use helper::release::{MANIFEST_NAME, OsFile, OsManifest, SignedManifest, release_key};
use std::io::Write;
use std::time::Duration;

/// This repository's latest release.
pub const DEFAULT_SOURCE: &str = "https://github.com/m1212e/orchester/releases/latest/download";

const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a server may send nothing.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// A web address below which the files of a release are.
pub struct Source {
    client: reqwest::Client,
    base: String,
}

impl Source {
    pub fn new(base: &str) -> anyhow::Result<Self> {
        // Fails only if a provider is installed already, which is as good.
        let _ = (*iroh_relay::tls::default_provider())
            .clone()
            .install_default();
        Ok(Self {
            client: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT)
                .build()?,
            base: base.trim_end_matches('/').to_owned(),
        })
    }

    /// The manifest of the release, if the release key signed it.
    pub async fn manifest(&self) -> anyhow::Result<(SignedManifest, OsManifest)> {
        let mut bytes = Vec::new();
        self.fetch(MANIFEST_NAME, MAX_MANIFEST_BYTES as u64, &mut bytes)
            .await?;
        let signed = SignedManifest::from_bytes(&bytes)?;
        let manifest = signed.verify(&release_key())?;
        Ok((signed, manifest))
    }

    /// Writes a file of the release to `target`. The caller checks it.
    pub async fn file(&self, file: &OsFile, target: &mut impl Write) -> anyhow::Result<()> {
        self.fetch(&file.name, file.size, target).await
    }

    /// Writes the file `name`, of at most `limit` bytes, to `target`.
    pub async fn fetch(
        &self,
        name: &str,
        limit: u64,
        target: &mut impl Write,
    ) -> anyhow::Result<()> {
        let url = format!("{}/{name}", self.base);
        let failed = || format!("Failed to fetch {url}");
        let mut response = self
            .client
            .get(&url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .with_context(failed)?;
        let mut size = 0u64;
        while let Some(chunk) = response.chunk().await.with_context(failed)? {
            size += chunk.len() as u64;
            anyhow::ensure!(size <= limit, "{url} is larger than it should be");
            target.write_all(&chunk)?;
        }
        Ok(())
    }
}
