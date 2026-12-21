//! Rolling upgrades (D12): binaries in the blob store and the published
//! upgrade.

use anyhow::Context;
use std::path::Path;

/// The prefix of the tags that keep upgrade binaries in the blob store.
const TAG_PREFIX: &str = "upgrade/";

/// Imports `file`, which must be a regular file directly in `incoming`, into
/// `blobs` under a named tag, then removes it. Returns its blake3 hash and
/// size.
pub(crate) async fn add_blob(
    blobs: &iroh_blobs::api::Store,
    incoming: &Path,
    file: &Path,
) -> anyhow::Result<([u8; 32], u64)> {
    let metadata = std::fs::symlink_metadata(file)
        .with_context(|| format!("Cannot read {}", file.display()))?;
    let incoming = incoming
        .canonicalize()
        .with_context(|| format!("Cannot read {}", incoming.display()))?;
    let inside = file
        .canonicalize()
        .ok()
        .and_then(|file| Some(file.parent()? == incoming))
        .unwrap_or(false);
    if !metadata.is_file() || !inside {
        anyhow::bail!("{} is not a file in {}", file.display(), incoming.display());
    }
    let size = metadata.len();
    let imported = blobs.add_path(file).temp_tag().await;
    let removed = std::fs::remove_file(file);
    let tag = imported.context("Could not import the file into the blob store")?;
    let hash = tag.hash();
    blobs
        .tags()
        .set(format!("{TAG_PREFIX}{hash}"), tag.hash_and_format())
        .await
        .context("Could not tag the blob")?;
    removed.with_context(|| format!("Could not remove {}", file.display()))?;
    tracing::info!(%hash, size, "added a blob");
    Ok((*hash.as_bytes(), size))
}

/// The upgrade `snapshot` publishes, as `cluster upgrade --status` shows it.
pub(crate) fn entry(snapshot: &state::Snapshot) -> Option<types::UpgradeEntry> {
    let upgrade = snapshot.upgrade.as_ref()?;
    let earlier = upgrade.published[..upgrade.published.len().saturating_sub(1)].to_vec();
    Some(types::UpgradeEntry {
        version: upgrade.version.clone(),
        targets: upgrade.binaries.iter().map(|b| b.target.clone()).collect(),
        rollback: upgrade.rollback,
        earlier,
    })
}
