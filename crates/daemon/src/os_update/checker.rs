//! Looks for new releases and keeps their files in the blob store (D19.8).

use anyhow::Context;
use helper::release::{OsFile, OsManifest, SignedManifest};
use iroh::PublicKey;
use iroh_blobs::{Hash, HashAndFormat};
use semver::Version;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use types::Liveness;

use super::Release;
use crate::node::Node;
use crate::releases::Source;
use crate::scheduler::owner;

const FETCH_EVERY: Duration = Duration::from_secs(60 * 60);
/// How soon it tries again after an error.
const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);
/// How often a node looks at whether it is the one that fetches.
const LOOK_EVERY: Duration = Duration::from_secs(20);

/// The tags that keep the files of releases in the blob store.
const TAG_PREFIX: &str = "os-release/";

/// The files an update needs; new nodes start from the image instead.
pub(super) fn files(manifest: &OsManifest) -> [&OsFile; 3] {
    [&manifest.store, &manifest.verity, &manifest.uki]
}

/// Keeps `file` in the blob store, also before it is there, until
/// [`forget_old`].
pub(super) async fn keep(node: &Node, version: &Version, file: &OsFile) -> anyhow::Result<()> {
    let tag = format!("{TAG_PREFIX}{version}/{}", file.name);
    let hash = HashAndFormat::raw(Hash::from_bytes(file.hash));
    node.blobs.tags().set(tag, hash).await?;
    Ok(())
}

/// Fetches the newest release every hour while this node is the one that
/// does it for the cluster. `dir` is for the files on their way.
pub(crate) async fn run(node: Node, dir: PathBuf) {
    let mut next = Instant::now();
    let mut source = None;
    loop {
        tokio::time::sleep(LOOK_EVERY).await;
        let snapshot = node.state.snapshot();
        let policy = super::policy(&snapshot);
        if let Err(e) = forget_old(&node, policy).await {
            tracing::debug!(error = %e, "could not remove old releases");
        }
        let Some(policy) = policy else {
            continue;
        };
        if source.as_ref() != Some(&policy.source) {
            source = Some(policy.source.clone());
            next = Instant::now();
        }
        if Instant::now() < next || !is_checker(&node).await.unwrap_or(false) {
            continue;
        }
        let wait = match fetch(&node, &policy.source, &dir.join("fetched")).await {
            Ok(()) => FETCH_EVERY,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "could not fetch the newest release");
                RETRY_AFTER
            }
        };
        next = Instant::now() + wait;
    }
}

/// Whether this node fetches the releases: the first one alive does.
async fn is_checker(node: &Node) -> anyhow::Result<bool> {
    let own = node.registry.own_id()?;
    let os_nodes = node.registry.os_reports().await?;
    let health = node.health.lock().expect("tracker lock is not poisoned");
    let alive: Vec<PublicKey> = os_nodes
        .into_keys()
        .filter(|node| *node == own || health.liveness(*node) == Liveness::Alive)
        .filter(|node| !health.is_asleep(*node))
        .collect();
    Ok(owner::rendezvous_order(b"os-releases", &alive).first() == Some(&own))
}

async fn fetch(node: &Node, source: &str, dir: &Path) -> anyhow::Result<()> {
    let source = Source::new(source)?;
    let (signed, manifest) = source.manifest().await?;
    let version = Version::parse(&manifest.version).context("The release has no valid version")?;
    // The files first: the other nodes ask for them once they see it.
    for file in files(&manifest) {
        keep(node, &version, file).await?;
        if node.blobs.has(Hash::from_bytes(file.hash)).await? {
            continue;
        }
        tracing::info!(%version, file = file.name, "fetching a file of a release");
        fetch_file(node, &source, file, dir).await?;
    }
    record(node, &version, &signed).await
}

async fn fetch_file(node: &Node, source: &Source, file: &OsFile, dir: &Path) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    let path = dir.join("file");
    let fetched = async {
        source
            .file(file, &mut std::fs::File::create(&path)?)
            .await?;
        let added = node.blobs.add_path(&path).temp_tag().await?;
        anyhow::ensure!(
            added.hash() == Hash::from_bytes(file.hash),
            "{} is not the file the release manifest names",
            file.name
        );
        Ok(())
    };
    let fetched = fetched.await;
    let _ = std::fs::remove_file(&path);
    fetched
}

/// Tells the other nodes about the release, if they do not know it.
async fn record(node: &Node, version: &Version, signed: &SignedManifest) -> anyhow::Result<()> {
    let known = node.registry.os_releases().await?;
    if known.iter().any(|release| release.version == *version) {
        return Ok(());
    }
    tracing::info!(%version, "found a new release");
    node.registry
        .add_os_release(version, signed.to_bytes()?)
        .await
}

/// Lets go of the files of every release but the newest and the one the
/// nodes update to, and of the entries of releases every node has passed.
async fn forget_old(node: &Node, policy: Option<&types::OsUpdatePolicy>) -> anyhow::Result<()> {
    use n0_future::StreamExt;
    let releases = node.registry.os_releases().await?;
    let now = crate::upgrade::now_secs();
    let target = policy.and_then(|policy| super::target(&releases, policy, now));
    let Some(newest) = releases.last() else {
        return Ok(());
    };
    // A release this node fetches now is newer than all it knows.
    let is_needed = |version: &Version| {
        *version >= newest.version || target.is_some_and(|target| target.version == *version)
    };
    let mut tags = std::pin::pin!(node.blobs.tags().list_prefix(TAG_PREFIX).await?);
    let mut old = Vec::new();
    while let Some(tag) = tags.next().await.transpose()? {
        let name = String::from_utf8_lossy(&tag.name.0).into_owned();
        let version = name
            .strip_prefix(TAG_PREFIX)
            .and_then(|rest| rest.split_once('/'))
            .and_then(|(version, _)| Version::parse(version).ok());
        if !version.is_some_and(|version| is_needed(&version)) {
            old.push(tag.name);
        }
    }
    for tag in old {
        node.blobs.tags().delete(tag).await?;
    }

    let reports = node.registry.os_reports().await?;
    let oldest_running = reports
        .values()
        .filter_map(|report| Version::parse(&report.version).ok())
        .min();
    let passed = |release: &&Release| {
        oldest_running
            .as_ref()
            .is_some_and(|oldest| release.version < *oldest)
    };
    for release in releases.iter().filter(passed) {
        node.registry.delete_os_release(&release.version).await?;
    }
    Ok(())
}
