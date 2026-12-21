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

/// Where a node stands in an upgrade (D12.3). Grows at the end.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum UpgradeState {
    Running,
    Downloading,
    Restarting,
    Failed { reason: String },
}

/// A node's report under `version/<id>` (D12.3, Q10): the version and
/// target it runs, and where it stands in an upgrade.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct VersionReport {
    pub(crate) node_id: [u8; 32],
    pub(crate) version: String,
    pub(crate) target: String,
    pub(crate) state: UpgradeState,
}

/// Whether `own` may start upgrading to `target`: every node before it in
/// `order` reports `target` or is `Dead`. Pure.
pub(crate) fn may_start(
    order: &[iroh::PublicKey],
    reports: &std::collections::BTreeMap<iroh::PublicKey, VersionReport>,
    liveness: impl Fn(iroh::PublicKey) -> types::Liveness,
    own: iroh::PublicKey,
    target: &str,
) -> bool {
    if !order.contains(&own) {
        return false;
    }
    order.iter().take_while(|node| **node != own).all(|node| {
        reports
            .get(node)
            .is_some_and(|report| report.version == target)
            || liveness(*node) == types::Liveness::Dead
    })
}

/// What this node does about the published upgrade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    /// It runs the target version already.
    Nothing,
    /// It cannot take part; the reason goes into its report.
    Fail(String),
    /// Download, check and install this binary.
    Install(types::UpgradeBinary),
    /// Go back to `orchester.prev`.
    RestorePrevious,
}

/// What a node running `own_version` on `own_target`, whose
/// `orchester.prev` (if any) is `previous`, does about `upgrade`. Pure.
pub(crate) fn decide(
    upgrade: &state::UpgradeInfo,
    own_version: &str,
    own_target: &str,
    previous: Option<&str>,
) -> Decision {
    let target = &upgrade.version;
    if target == own_version {
        return Decision::Nothing;
    }
    let older = match (
        semver::Version::parse(target),
        semver::Version::parse(own_version),
    ) {
        (Ok(target), Ok(own)) => target < own,
        _ => false,
    };
    if older && !upgrade.rollback {
        return Decision::Fail(format!(
            "Refusing to downgrade from {own_version} to {target}"
        ));
    }
    if upgrade.rollback && upgrade.binaries.is_empty() {
        return if previous == Some(target.as_str()) {
            Decision::RestorePrevious
        } else {
            Decision::Fail(format!("no previous binary for {target}"))
        };
    }
    match upgrade.binaries.iter().find(|b| b.target == own_target) {
        Some(binary) => Decision::Install(binary.clone()),
        None => Decision::Fail(format!("no binary for {own_target}")),
    }
}

/// The binary files of an upgrade: the running one, `orchester.prev` and
/// `orchester.new` next to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BinaryPaths {
    pub(crate) current: std::path::PathBuf,
    pub(crate) previous: std::path::PathBuf,
    pub(crate) new: std::path::PathBuf,
    /// The version of `previous`, written when it is made.
    pub(crate) previous_version: std::path::PathBuf,
}

impl BinaryPaths {
    pub(crate) fn of(current: std::path::PathBuf) -> Self {
        let dir = current.parent().map(Path::to_path_buf).unwrap_or_default();
        Self {
            previous: dir.join("orchester.prev"),
            new: dir.join("orchester.new"),
            previous_version: dir.join("orchester.prev.version"),
            current,
        }
    }
}

/// Puts `source`, the downloaded binary, in place of the running one if it
/// is `expected` and passes its self-check: `orchester.new` first, then the
/// running binary becomes `orchester.prev` (its version, `own_version`,
/// next to it) and `orchester.new` takes its place. On any failure nothing
/// is swapped and `orchester.new` is gone.
pub(crate) async fn install(
    paths: &BinaryPaths,
    source: &Path,
    expected: &types::UpgradeBinary,
    own_version: &str,
) -> Result<(), String> {
    let checked = match stage(paths, source, expected) {
        Ok(()) => self_check(&paths.new).await,
        Err(e) => Err(e),
    };
    if let Err(reason) = checked {
        let _ = std::fs::remove_file(&paths.new);
        return Err(reason);
    }
    swap(paths, own_version).map_err(|e| {
        let _ = std::fs::remove_file(&paths.new);
        format!("could not put the new binary in place: {e}")
    })
}

/// Copies `source` to `orchester.new` (0755) if it has `expected`'s size
/// and hash.
fn stage(
    paths: &BinaryPaths,
    source: &Path,
    expected: &types::UpgradeBinary,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let bytes =
        std::fs::read(source).map_err(|e| format!("cannot read the downloaded binary: {e}"))?;
    if bytes.len() as u64 != expected.size {
        return Err(format!(
            "the binary for {} has {} bytes, not {}",
            expected.target,
            bytes.len(),
            expected.size
        ));
    }
    if *blake3::hash(&bytes).as_bytes() != expected.hash {
        return Err(format!(
            "the binary for {} does not match its hash",
            expected.target
        ));
    }
    let _ = std::fs::remove_file(&paths.new);
    std::fs::write(&paths.new, &bytes)
        .and_then(|()| std::fs::set_permissions(&paths.new, std::fs::Permissions::from_mode(0o755)))
        .map_err(|e| format!("cannot write {}: {e}", paths.new.display()))
}

/// How long `orchester.new self-check` may take.
const SELF_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Runs `binary self-check` (D12.4); it must exit 0 within 30 s.
async fn self_check(binary: &Path) -> Result<(), String> {
    let run = tokio::process::Command::new(binary)
        .arg("self-check")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(SELF_CHECK_TIMEOUT, run).await {
        Err(_) => Err("the new binary's self-check took longer than 30 s".to_owned()),
        Ok(Err(e)) => Err(format!("the new binary does not run: {e}")),
        Ok(Ok(output)) if output.status.success() => Ok(()),
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let last = stderr.lines().last().unwrap_or("").trim();
            Err(format!(
                "the new binary failed its self-check ({}){}",
                output.status,
                if last.is_empty() {
                    String::new()
                } else {
                    format!(": {last}")
                }
            ))
        }
    }
}

/// The running binary becomes `orchester.prev` (with its version next to
/// it), `orchester.new` takes its place.
fn swap(paths: &BinaryPaths, own_version: &str) -> std::io::Result<()> {
    std::fs::write(&paths.previous_version, own_version)?;
    std::fs::rename(&paths.current, &paths.previous)?;
    if let Err(e) = std::fs::rename(&paths.new, &paths.current) {
        // Put the running one back, so the node still starts.
        let _ = std::fs::rename(&paths.previous, &paths.current);
        let _ = std::fs::remove_file(&paths.previous_version);
        return Err(e);
    }
    Ok(())
}

/// Puts `orchester.prev` back in place of the running binary (a rollback
/// with empty binaries).
fn restore_previous(paths: &BinaryPaths) -> std::io::Result<()> {
    std::fs::rename(&paths.previous, &paths.current)?;
    std::fs::remove_file(&paths.previous_version)
}

/// The version of `orchester.prev`, if there is one.
fn previous_version(paths: &BinaryPaths) -> Option<String> {
    if !paths.previous.exists() {
        return None;
    }
    let text = std::fs::read_to_string(&paths.previous_version).ok()?;
    Some(text.trim().to_owned())
}

/// How often the node looks at the upgrade without a change.
const LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(5);
/// How long a node may take to download a binary.
const DOWNLOAD_WITHIN: std::time::Duration = std::time::Duration::from_secs(300);
/// The exit status that has systemd (`Restart=on-failure`) start the new
/// binary.
pub(crate) const RESTART_STATUS: i32 = 75;

/// What the upgrading task keeps between rounds.
struct Upgrader {
    node: crate::node::Node,
    own: iroh::PublicKey,
    paths: BinaryPaths,
    /// What this node last reported.
    state: UpgradeState,
    /// The upgrade this node tried, or refused, last: it does not try again
    /// until another one is published.
    tried: Option<state::OpHash>,
}

/// Reports this node's version, then follows the published upgrade: waits
/// for its turn, installs the binary and exits with status 75 so the new
/// one starts (D12.3).
pub(crate) async fn run(node: crate::node::Node) {
    use n0_future::StreamExt;
    let own = match node.registry.own_id() {
        Ok(own) => own,
        Err(e) => {
            tracing::warn!(error = %e, "cannot follow upgrades without a node id");
            return;
        }
    };
    let paths = match std::env::current_exe() {
        Ok(current) => BinaryPaths::of(current),
        Err(e) => {
            tracing::warn!(error = %e, "cannot follow upgrades without the binary's path");
            return;
        }
    };
    let mut upgrader = Upgrader {
        node,
        own,
        paths,
        state: UpgradeState::Running,
        tried: None,
    };
    upgrader.report(UpgradeState::Running).await;
    let mut snapshots = upgrader.node.state.subscribe();
    let mut events = match upgrader.node.registry.version_events().await {
        Ok(events) => events.boxed(),
        Err(e) => {
            tracing::warn!(error = %e, "cannot watch the version reports");
            n0_future::stream::pending().boxed()
        }
    };
    let mut tick = tokio::time::interval(LOOK_EVERY);
    loop {
        tokio::select! {
            changed = snapshots.changed() => if changed.is_err() { return },
            _ = events.next() => {}
            _ = tick.tick() => {}
        }
        if let Err(e) = upgrader.round().await {
            tracing::debug!(error = %e, "could not follow the upgrade");
        }
    }
}

impl Upgrader {
    async fn report(&mut self, state: UpgradeState) {
        let report = VersionReport {
            node_id: *self.own.as_bytes(),
            version: crate::VERSION.to_owned(),
            target: crate::TARGET.to_owned(),
            state: state.clone(),
        };
        match self.node.registry.report_version(&report).await {
            Ok(()) => self.state = state,
            Err(e) => tracing::warn!(error = %e, "could not report this node's version"),
        }
    }

    async fn round(&mut self) -> anyhow::Result<()> {
        let snapshot = self.node.state.snapshot();
        let Some(upgrade) = snapshot.upgrade.as_ref() else {
            return Ok(());
        };
        let previous = previous_version(&self.paths);
        match decide(upgrade, crate::VERSION, crate::TARGET, previous.as_deref()) {
            Decision::Nothing => self.when_done(upgrade).await,
            Decision::Fail(reason) => {
                if self.tried != Some(upgrade.op) {
                    self.tried = Some(upgrade.op);
                    tracing::warn!(version = %upgrade.version, %reason, "not upgrading");
                    self.report(UpgradeState::Failed { reason }).await;
                }
                Ok(())
            }
            decision => {
                if self.tried == Some(upgrade.op) || !self.my_turn(upgrade).await? {
                    return Ok(());
                }
                self.tried = Some(upgrade.op);
                let done = match decision {
                    Decision::Install(binary) => self.install(&binary).await,
                    _ => restore_previous(&self.paths)
                        .map_err(|e| format!("could not restore orchester.prev: {e}")),
                };
                match done {
                    Ok(()) => self.restart(&upgrade.version).await,
                    Err(reason) => {
                        tracing::warn!(version = %upgrade.version, %reason, "the upgrade failed");
                        self.report(UpgradeState::Failed { reason }).await;
                    }
                }
                Ok(())
            }
        }
    }

    /// Whether every node before this one in the upgrade's order runs the
    /// target, and this node sees a majority.
    async fn my_turn(&self, upgrade: &state::UpgradeInfo) -> anyhow::Result<bool> {
        let members = crate::health::member_ids(&self.node.registry).await?;
        let order = crate::scheduler::owner::rendezvous_order(&upgrade.op.0, &members);
        let reports = self.node.registry.version_reports().await?;
        let turn = {
            let health = self
                .node
                .health
                .lock()
                .expect("tracker lock is not poisoned");
            may_start(
                &order,
                &reports,
                |id| health.liveness(id),
                self.own,
                &upgrade.version,
            )
        };
        Ok(turn && self.node.sees_majority().await?)
    }

    /// Downloads the binary from the members and installs it.
    async fn install(&mut self, binary: &types::UpgradeBinary) -> Result<(), String> {
        self.report(UpgradeState::Downloading).await;
        tracing::info!(target = %binary.target, "downloading the new binary");
        let hash = iroh_blobs::Hash::from_bytes(binary.hash);
        let providers: Vec<iroh::PublicKey> = crate::health::member_ids(&self.node.registry)
            .await
            .map_err(|e| format!("cannot list the members: {e:#}"))?
            .into_iter()
            .filter(|id| *id != self.own)
            .collect();
        let downloader = self.node.blobs.downloader(&self.node.endpoint);
        match tokio::time::timeout(DOWNLOAD_WITHIN, downloader.download(hash, providers)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(format!("could not download the binary: {e:#}")),
            Err(_) => return Err("could not download the binary within 5 minutes".to_owned()),
        }
        let downloaded = self.paths.new.with_extension("download");
        let _ = std::fs::remove_file(&downloaded);
        let exported = self.node.blobs.export(hash, &downloaded).await;
        let installed = match exported {
            Ok(_) => install(&self.paths, &downloaded, binary, crate::VERSION).await,
            Err(e) => Err(format!("could not read the downloaded binary: {e:#}")),
        };
        let _ = std::fs::remove_file(&downloaded);
        installed
    }

    /// Reports `Restarting` and exits, so the new binary starts.
    async fn restart(&mut self, version: &str) {
        tracing::info!(%version, "restarting into the new binary");
        self.report(UpgradeState::Restarting).await;
        std::process::exit(RESTART_STATUS);
    }

    /// This node runs the target: it reports so, and once every member
    /// does, it deletes `orchester.prev`.
    async fn when_done(&mut self, upgrade: &state::UpgradeInfo) -> anyhow::Result<()> {
        if self.state != UpgradeState::Running {
            self.report(UpgradeState::Running).await;
        }
        if !self.paths.previous.exists() {
            return Ok(());
        }
        let members = crate::health::member_ids(&self.node.registry).await?;
        let reports = self.node.registry.version_reports().await?;
        let everywhere = members.iter().all(|member| {
            reports
                .get(member)
                .is_some_and(|report| report.version == upgrade.version)
        });
        if everywhere {
            tracing::info!(version = %upgrade.version, "every member runs the new version; deleting orchester.prev");
            std::fs::remove_file(&self.paths.previous)?;
            let _ = std::fs::remove_file(&self.paths.previous_version);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use types::{Liveness, UpgradeBinary};

    fn node(n: u8) -> iroh::PublicKey {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    fn report(n: u8, version: &str) -> (iroh::PublicKey, VersionReport) {
        (
            node(n),
            VersionReport {
                node_id: *node(n).as_bytes(),
                version: version.to_owned(),
                target: "x86_64-unknown-linux-gnu".to_owned(),
                state: UpgradeState::Running,
            },
        )
    }

    #[test]
    fn waits_for_the_nodes_before_it() {
        let order = [node(1), node(2), node(3)];
        let alive = |_| Liveness::Alive;
        let none_yet = BTreeMap::from([report(1, "1.0.0"), report(2, "1.0.0"), report(3, "1.0.0")]);
        // The first goes at once; the others wait.
        assert!(may_start(&order, &none_yet, alive, node(1), "2.0.0"));
        assert!(!may_start(&order, &none_yet, alive, node(2), "2.0.0"));
        assert!(!may_start(&order, &none_yet, alive, node(3), "2.0.0"));

        let first_done =
            BTreeMap::from([report(1, "2.0.0"), report(2, "1.0.0"), report(3, "1.0.0")]);
        assert!(may_start(&order, &first_done, alive, node(2), "2.0.0"));
        assert!(!may_start(&order, &first_done, alive, node(3), "2.0.0"));

        // A node before it that failed blocks it; a dead one does not.
        let mut failed = first_done.clone();
        failed.get_mut(&node(2)).unwrap().state = UpgradeState::Failed {
            reason: "no binary for x".to_owned(),
        };
        assert!(!may_start(&order, &failed, alive, node(3), "2.0.0"));
        let second_dead = |id| {
            if id == node(2) {
                Liveness::Dead
            } else {
                Liveness::Alive
            }
        };
        assert!(may_start(
            &order,
            &first_done,
            second_dead,
            node(3),
            "2.0.0"
        ));
        // A node that has not reported yet blocks those after it.
        let silent = BTreeMap::from([report(2, "2.0.0"), report(3, "1.0.0")]);
        assert!(!may_start(&order, &silent, alive, node(3), "2.0.0"));
        // A node outside the order never starts.
        assert!(!may_start(&order, &first_done, alive, node(4), "2.0.0"));
    }

    fn info(version: &str, rollback: bool, targets: &[&str]) -> state::UpgradeInfo {
        state::UpgradeInfo {
            op: state::OpHash([9; 32]),
            seq: 1,
            version: version.to_owned(),
            binaries: targets
                .iter()
                .map(|target| UpgradeBinary {
                    target: (*target).to_owned(),
                    hash: [1; 32],
                    size: 3,
                })
                .collect(),
            rollback,
            published: Vec::new(),
        }
    }

    #[test]
    fn refuses_a_downgrade_without_rollback() {
        const T: &str = "x86_64-unknown-linux-gnu";
        assert_eq!(
            decide(&info("1.0.0", false, &[T]), "2.0.0", T, None),
            Decision::Fail("Refusing to downgrade from 2.0.0 to 1.0.0".to_owned())
        );
        // As a rollback it goes ahead.
        assert_eq!(
            decide(&info("1.0.0", true, &[T]), "2.0.0", T, None),
            Decision::Install(info("1.0.0", true, &[T]).binaries[0].clone())
        );
        // Up is fine; the same version is nothing to do.
        assert!(matches!(
            decide(&info("3.0.0", false, &[T]), "2.0.0", T, None),
            Decision::Install(_)
        ));
        assert_eq!(
            decide(&info("2.0.0", false, &[T]), "2.0.0", T, None),
            Decision::Nothing
        );
        // No binary for this target.
        assert_eq!(
            decide(
                &info("3.0.0", false, &["aarch64-unknown-linux-gnu"]),
                "2.0.0",
                T,
                None
            ),
            Decision::Fail(format!("no binary for {T}"))
        );
        // A rollback without binaries goes back to `orchester.prev` if it is
        // that version.
        assert_eq!(
            decide(&info("1.0.0", true, &[]), "2.0.0", T, Some("1.0.0")),
            Decision::RestorePrevious
        );
        for previous in [None, Some("1.5.0")] {
            assert_eq!(
                decide(&info("1.0.0", true, &[]), "2.0.0", T, previous),
                Decision::Fail("no previous binary for 1.0.0".to_owned())
            );
        }
    }

    #[tokio::test]
    async fn a_corrupt_blob_is_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = BinaryPaths::of(dir.path().join("orchester"));
        std::fs::write(&paths.current, b"the running binary").unwrap();
        let good = b"#!/bin/sh\necho good\n";
        let expected = UpgradeBinary {
            target: "x86_64-unknown-linux-gnu".to_owned(),
            hash: *blake3::hash(good).as_bytes(),
            size: good.len() as u64,
        };
        let downloaded = dir.path().join("downloaded");
        std::fs::write(&downloaded, b"#!/bin/sh\necho evil\n").unwrap();

        let result = install(&paths, &downloaded, &expected, "1.0.0").await;

        let reason = result.unwrap_err();
        assert!(reason.contains("hash"), "{reason}");
        assert_eq!(
            std::fs::read(&paths.current).unwrap(),
            b"the running binary"
        );
        assert!(!paths.new.exists());
        assert!(!paths.previous.exists());
        assert!(!paths.previous_version.exists());
    }
}
