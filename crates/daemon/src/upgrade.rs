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

pub(crate) use types::UpgradeState;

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
/// `order` reports `target`, is `Dead`, or is asleep: that one upgrades
/// once it wakes. Pure.
pub(crate) fn may_start(
    order: &[iroh::PublicKey],
    reports: &std::collections::BTreeMap<iroh::PublicKey, VersionReport>,
    liveness: impl Fn(iroh::PublicKey) -> types::Liveness,
    asleep: impl Fn(iroh::PublicKey) -> bool,
    own: iroh::PublicKey,
    target: &str,
) -> bool {
    let done = |node| {
        reports
            .get(&node)
            .is_some_and(|report| report.version == target)
    };
    is_turn(order, done, liveness, asleep, own)
}

/// Whether every node before `own` in `order` is `done`, `Dead` or asleep.
/// Pure.
pub(crate) fn is_turn(
    order: &[iroh::PublicKey],
    done: impl Fn(iroh::PublicKey) -> bool,
    liveness: impl Fn(iroh::PublicKey) -> types::Liveness,
    asleep: impl Fn(iroh::PublicKey) -> bool,
    own: iroh::PublicKey,
) -> bool {
    order.contains(&own)
        && order
            .iter()
            .take_while(|node| **node != own)
            .all(|node| done(*node) || liveness(*node) == types::Liveness::Dead || asleep(*node))
}

/// The members that take part in an upgrade of the binary: those that run
/// orchester-os get theirs with the system (D19.8).
fn without_os_nodes<T>(
    mut members: Vec<iroh::PublicKey>,
    os_reports: &std::collections::BTreeMap<iroh::PublicKey, T>,
) -> Vec<iroh::PublicKey> {
    members.retain(|member| !os_reports.contains_key(member));
    members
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
/// is `expected` and its self-check says it is `version`: `orchester.new`
/// first, then the running binary is also kept as `orchester.prev` (its
/// version, `own_version`, next to it) and `orchester.new` takes its place. On any failure nothing
/// is swapped and `orchester.new` is gone.
pub(crate) async fn install(
    paths: &BinaryPaths,
    source: &Path,
    expected: &types::UpgradeBinary,
    version: &str,
    own_version: &str,
) -> Result<(), String> {
    let checked = match stage(paths, source, expected) {
        Ok(()) => self_check(&paths.new, version, &expected.target).await,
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
        // On disk before it takes the running binary's place.
        .and_then(|()| std::fs::File::open(&paths.new)?.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", paths.new.display()))
}

/// How long `orchester.new self-check` may take.
const SELF_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Runs `binary self-check` (D12.4); it must exit 0 within 30 s and print
/// `orchester <version> <target>` as published: a node whose binary calls
/// itself something else would install it again and again.
async fn self_check(binary: &Path, version: &str, target: &str) -> Result<(), String> {
    let run = tokio::process::Command::new(binary)
        .arg("self-check")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(SELF_CHECK_TIMEOUT, run).await {
        Err(_) => Err("the new binary's self-check took longer than 30 s".to_owned()),
        Ok(Err(e)) => Err(format!("the new binary does not run: {e}")),
        Ok(Ok(output)) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let printed = stdout.lines().next().unwrap_or("").trim();
            if printed == format!("orchester {version} {target}") {
                Ok(())
            } else {
                Err(format!(
                    "the binary published as {version} for {target} calls itself `{printed}`"
                ))
            }
        }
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

/// Keeps the running binary as `orchester.prev` too (with its version next
/// to it), then `orchester.new` takes its place. There is a binary to start
/// at every moment, whenever the power fails.
fn swap(paths: &BinaryPaths, own_version: &str) -> std::io::Result<()> {
    match std::fs::remove_file(&paths.previous) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    std::fs::write(&paths.previous_version, own_version)?;
    let kept = std::fs::hard_link(&paths.current, &paths.previous)
        // Not every file system has hard links.
        .or_else(|_| std::fs::copy(&paths.current, &paths.previous).map(|_| ()));
    if let Err(e) = kept.and_then(|()| std::fs::rename(&paths.new, &paths.current)) {
        let _ = std::fs::remove_file(&paths.previous);
        let _ = std::fs::remove_file(&paths.previous_version);
        return Err(e);
    }
    if let Some(dir) = paths.current.parent() {
        std::fs::File::open(dir)?.sync_all()?;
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

/// Each member's version report, for `cluster upgrade --status` (D12.4).
pub(crate) async fn status(
    registry: &crate::node_registry::NodeRegistry,
) -> anyhow::Result<Vec<types::VersionEntry>> {
    Ok(registry
        .version_reports()
        .await?
        .into_values()
        .map(|report| types::VersionEntry {
            node_id: report.node_id,
            version: report.version,
            target: report.target,
            state: report.state,
        })
        .collect())
}

/// How long a new binary has to start, sync and report `Running` (D12.4).
pub(crate) const START_WITHIN_SECS: u64 = 60;

/// The marker `<data dir>/upgrade-attempt` (D12.4): the version a node
/// restarted into and when, and, once that start failed, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Attempt {
    pub(crate) version: String,
    /// Unix seconds.
    pub(crate) started: u64,
    pub(crate) failed: Option<String>,
}

impl Attempt {
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        let mut lines = text.lines();
        let version = lines.next()?.trim().to_owned();
        let started = lines.next()?.trim().parse().ok()?;
        let failed = lines.next().map(|reason| reason.to_owned());
        Some(Self {
            version,
            started,
            failed,
        })
    }

    pub(crate) fn write(&self, path: &Path) -> std::io::Result<()> {
        let mut text = format!("{}\n{}\n", self.version, self.started);
        if let Some(reason) = &self.failed {
            // One line, so the marker stays three lines.
            text.push_str(&reason.replace('\n', " "));
            text.push('\n');
        }
        std::fs::write(path, text)
    }
}

/// Unix seconds now.
pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// After the daemon failed to start (D12.4): if `marker` says this start
/// is an upgrade to `own_version` that began less than 60 s before `now`,
/// and `orchester.prev` is another version, puts `orchester.prev` back and
/// records `reason` in the marker. Returns whether it did.
pub(crate) fn restore_after_failed_start(
    paths: &BinaryPaths,
    marker: &Path,
    own_version: &str,
    reason: &str,
    now: u64,
) -> bool {
    let Some(attempt) = Attempt::read(marker) else {
        return false;
    };
    if attempt.version != own_version
        || attempt.failed.is_some()
        || now >= attempt.started.saturating_add(START_WITHIN_SECS)
    {
        return false;
    }
    match previous_version(paths) {
        Some(previous) if previous != own_version => {}
        _ => return false,
    }
    if let Err(e) = restore_previous(paths) {
        tracing::error!(error = %e, "could not put orchester.prev back");
        return false;
    }
    let failed = Attempt {
        failed: Some(reason.to_owned()),
        ..attempt
    };
    if let Err(e) = failed.write(marker) {
        tracing::warn!(error = %e, "could not record the failed start");
    }
    true
}

/// [`restore_after_failed_start`] for the running binary, with the
/// daemon's start error (D12.4).
pub(crate) fn after_failed_start(marker: &Path, error: &anyhow::Error) -> bool {
    let Ok(current) = std::env::current_exe() else {
        return false;
    };
    let restored = restore_after_failed_start(
        &BinaryPaths::of(current),
        marker,
        crate::VERSION,
        &format!("{error:#}"),
        now_secs(),
    );
    if restored {
        tracing::error!(error = %format!("{error:#}"), version = crate::VERSION, "the new binary failed to start; going back to orchester.prev");
    }
    restored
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
    /// `<data dir>/upgrade-attempt` (D12.4).
    marker: std::path::PathBuf,
    /// This start is an upgrade not yet confirmed: the marker goes once the
    /// node has synced with a member.
    confirming: bool,
    /// The version whose start failed here: not tried again until another
    /// upgrade is published.
    failed_version: Option<String>,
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
    let marker = node.upgrade_attempt.clone();
    let mut upgrader = Upgrader {
        node,
        own,
        paths,
        state: UpgradeState::Running,
        marker,
        confirming: false,
        failed_version: None,
        tried: None,
    };
    upgrader.start().await;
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
            event = events.next() => if event.is_none() {
                // The registry stopped: the daemon is shutting down.
                return;
            },
            _ = tick.tick() => {}
        }
        if let Err(e) = upgrader.round().await {
            tracing::debug!(error = %e, "could not follow the upgrade");
        }
    }
}

impl Upgrader {
    /// The first report, after looking at the marker of an upgrade.
    async fn start(&mut self) {
        match Attempt::read(&self.marker) {
            Some(attempt) if attempt.version != crate::VERSION && attempt.failed.is_some() => {
                // The new binary failed to start and put this one back.
                let reason = format!(
                    "{} failed to start: {}",
                    attempt.version,
                    attempt.failed.unwrap_or_default()
                );
                tracing::warn!(%reason, "the upgrade failed");
                self.failed_version = Some(attempt.version);
                self.report(UpgradeState::Failed { reason }).await;
            }
            Some(attempt) if attempt.version == crate::VERSION && attempt.failed.is_none() => {
                self.confirming = true;
                self.report(UpgradeState::Running).await;
                self.confirm().await;
            }
            Some(_) => {
                let _ = std::fs::remove_file(&self.marker);
                self.report(UpgradeState::Running).await;
            }
            None => self.report(UpgradeState::Running).await,
        }
    }

    /// Ends the upgrade attempt once this node has reported `Running` and
    /// synced with a member (it sees another member's report), or is the
    /// only member.
    async fn confirm(&mut self) {
        if !self.confirming || self.state != UpgradeState::Running {
            return;
        }
        let synced = async {
            let members = crate::health::member_ids(&self.node.registry).await?;
            let reports = self.node.registry.version_reports().await?;
            anyhow::Ok(
                members.iter().all(|member| *member == self.own)
                    || reports.keys().any(|reporter| *reporter != self.own),
            )
        };
        if let Ok(true) = synced.await {
            tracing::info!(
                version = crate::VERSION,
                "the upgrade to this version started"
            );
            let _ = std::fs::remove_file(&self.marker);
            self.confirming = false;
        }
    }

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
        self.confirm().await;
        let snapshot = self.node.state.snapshot();
        let Some(upgrade) = snapshot.upgrade.as_ref() else {
            return Ok(());
        };
        if self
            .failed_version
            .as_ref()
            .is_some_and(|failed| *failed != upgrade.version)
        {
            // Another upgrade (or a rollback) is published: the failed one
            // is over.
            self.failed_version = None;
            let _ = std::fs::remove_file(&self.marker);
        }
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
                if self.tried == Some(upgrade.op)
                    || self.failed_version.is_some()
                    || !self.my_turn(upgrade).await?
                {
                    return Ok(());
                }
                self.tried = Some(upgrade.op);
                let done = match decision {
                    Decision::Install(binary) => self.install_marked(upgrade, &binary).await,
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
        let members = self.upgrading_members().await?;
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
                |id| health.is_asleep(id),
                self.own,
                &upgrade.version,
            )
        };
        Ok(turn && self.node.sees_majority().await?)
    }

    async fn upgrading_members(&self) -> anyhow::Result<Vec<iroh::PublicKey>> {
        let members = crate::health::member_ids(&self.node.registry).await?;
        Ok(without_os_nodes(
            members,
            &self.node.registry.os_reports().await?,
        ))
    }

    /// [`Self::install`], with the marker that gives the new binary 60 s
    /// to start (D12.4) written first, and removed again if it fails.
    async fn install_marked(
        &mut self,
        upgrade: &state::UpgradeInfo,
        binary: &types::UpgradeBinary,
    ) -> Result<(), String> {
        Attempt {
            version: upgrade.version.clone(),
            started: now_secs(),
            failed: None,
        }
        .write(&self.marker)
        .map_err(|e| format!("could not write the upgrade marker: {e}"))?;
        let installed = self.install(&upgrade.version, binary).await;
        if installed.is_err() {
            let _ = std::fs::remove_file(&self.marker);
        }
        installed
    }

    /// Downloads the binary from the members and installs it.
    async fn install(
        &mut self,
        version: &str,
        binary: &types::UpgradeBinary,
    ) -> Result<(), String> {
        self.report(UpgradeState::Downloading).await;
        tracing::info!(target = %binary.target, "downloading the new binary");
        let hash = iroh_blobs::Hash::from_bytes(binary.hash);
        // The member that published the binary may be restarting into it
        // right now, so a failed attempt is tried again.
        let downloader = crate::content::downloader(&self.node.blobs, &self.node.endpoint);
        let registry = &self.node.registry;
        let own = self.own;
        crate::content::download_within(
            &downloader,
            hash,
            move || registry.content_providers(own),
            DOWNLOAD_WITHIN,
        )
        .await
        .map_err(|e| format!("could not download the binary within 5 minutes: {e:#}"))?;
        let downloaded = self.paths.new.with_extension("download");
        let _ = std::fs::remove_file(&downloaded);
        let exported = self.node.blobs.export(hash, &downloaded).await;
        let installed = match exported {
            Ok(_) => install(&self.paths, &downloaded, binary, version, crate::VERSION).await,
            Err(e) => Err(format!("could not read the downloaded binary: {e:#}")),
        };
        let _ = std::fs::remove_file(&downloaded);
        installed
    }

    /// Reports `Restarting` and exits, so the new binary starts.
    async fn restart(&mut self, version: &str) {
        tracing::info!(%version, "restarting into the new binary");
        // The 60 s start from now, not from the download's start.
        if let Some(attempt) = Attempt::read(&self.marker).filter(|a| a.version == version) {
            let restarted = Attempt {
                started: now_secs(),
                ..attempt
            };
            if let Err(e) = restarted.write(&self.marker) {
                tracing::warn!(error = %e, "could not update the upgrade marker");
            }
        }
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
        let members = self.upgrading_members().await?;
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
        let awake = |_| false;
        let none_yet = BTreeMap::from([report(1, "1.0.0"), report(2, "1.0.0"), report(3, "1.0.0")]);
        // The first goes at once; the others wait.
        assert!(may_start(&order, &none_yet, alive, awake, node(1), "2.0.0"));
        assert!(!may_start(
            &order,
            &none_yet,
            alive,
            awake,
            node(2),
            "2.0.0"
        ));
        assert!(!may_start(
            &order,
            &none_yet,
            alive,
            awake,
            node(3),
            "2.0.0"
        ));

        let first_done =
            BTreeMap::from([report(1, "2.0.0"), report(2, "1.0.0"), report(3, "1.0.0")]);
        assert!(may_start(
            &order,
            &first_done,
            alive,
            awake,
            node(2),
            "2.0.0"
        ));
        assert!(!may_start(
            &order,
            &first_done,
            alive,
            awake,
            node(3),
            "2.0.0"
        ));

        // A node before it that failed blocks it; a dead one does not.
        let mut failed = first_done.clone();
        failed.get_mut(&node(2)).unwrap().state = UpgradeState::Failed {
            reason: "no binary for x".to_owned(),
        };
        assert!(!may_start(&order, &failed, alive, awake, node(3), "2.0.0"));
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
            awake,
            node(3),
            "2.0.0"
        ));
        // Nor does one that is asleep.
        let sleeps = |id| id == node(2);
        assert!(may_start(
            &order,
            &first_done,
            alive,
            sleeps,
            node(3),
            "2.0.0"
        ));
        // A node that has not reported yet blocks those after it.
        let silent = BTreeMap::from([report(2, "2.0.0"), report(3, "1.0.0")]);
        assert!(!may_start(&order, &silent, alive, awake, node(3), "2.0.0"));
        // A node outside the order never starts.
        assert!(!may_start(
            &order,
            &first_done,
            alive,
            awake,
            node(4),
            "2.0.0"
        ));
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
    fn a_binary_upgrade_does_not_wait_for_os_nodes() {
        let os_nodes = BTreeMap::from([(node(1), ())]);

        let order = without_os_nodes(vec![node(1), node(2), node(3)], &os_nodes);
        assert_eq!(order, [node(2), node(3)]);

        // The image brings its own binary, which stays at 1.0.0.
        let reports = BTreeMap::from([report(1, "1.0.0"), report(2, "2.0.0")]);
        let alive = |_| Liveness::Alive;
        let awake = |_| false;
        assert!(may_start(&order, &reports, alive, awake, node(3), "2.0.0"));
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

        let result = install(&paths, &downloaded, &expected, "2.0.0", "1.0.0").await;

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

    #[tokio::test]
    async fn only_a_binary_of_the_published_version_is_installed() {
        const T: &str = "x86_64-unknown-linux-gnu";
        let dir = tempfile::tempdir().unwrap();
        let paths = BinaryPaths::of(dir.path().join("orchester"));
        std::fs::write(&paths.current, "the running binary").unwrap();
        let downloaded = dir.path().join("downloaded");
        let binary = |prints: &str| {
            let script = format!("#!/bin/sh\necho {prints}\n");
            std::fs::write(&downloaded, &script).unwrap();
            UpgradeBinary {
                target: T.to_owned(),
                hash: *blake3::hash(script.as_bytes()).as_bytes(),
                size: script.len() as u64,
            }
        };

        let expected = binary(&format!("orchester 1.0.0 {T}"));
        let reason = install(&paths, &downloaded, &expected, "2.0.0", "1.0.0")
            .await
            .unwrap_err();
        assert!(reason.contains("calls itself"), "{reason}");
        assert!(!paths.new.exists() && !paths.previous.exists());

        let expected = binary(&format!("orchester 2.0.0 {T}"));
        install(&paths, &downloaded, &expected, "2.0.0", "1.0.0")
            .await
            .unwrap();
        assert!(!paths.new.exists());
        assert_eq!(
            std::fs::read_to_string(&paths.previous).unwrap(),
            "the running binary"
        );
        assert_eq!(previous_version(&paths).as_deref(), Some("1.0.0"));
        assert!(
            std::fs::read_to_string(&paths.current)
                .unwrap()
                .contains("2.0.0")
        );
        restore_previous(&paths).unwrap();
        assert_eq!(
            std::fs::read_to_string(&paths.current).unwrap(),
            "the running binary"
        );
    }

    #[test]
    fn a_failed_start_restores_the_previous_binary() {
        let dir = tempfile::tempdir().unwrap();
        let paths = BinaryPaths::of(dir.path().join("orchester"));
        let marker = dir.path().join("upgrade-attempt");
        let setup = |started: u64, previous: &str| {
            std::fs::write(&paths.current, "new").unwrap();
            std::fs::write(&paths.previous, "old").unwrap();
            std::fs::write(&paths.previous_version, previous).unwrap();
            Attempt {
                version: "2.0.0".to_owned(),
                started,
                failed: None,
            }
            .write(&marker)
            .unwrap();
        };
        let now = 1_000_000;

        // Within 60 s of the restart: the old binary comes back.
        setup(now - 5, "1.0.0");
        assert!(restore_after_failed_start(
            &paths, &marker, "2.0.0", "no sync", now
        ));
        assert_eq!(std::fs::read_to_string(&paths.current).unwrap(), "old");
        assert!(!paths.previous.exists());
        assert!(!paths.previous_version.exists());
        let attempt = Attempt::read(&marker).unwrap();
        assert_eq!(attempt.version, "2.0.0");
        assert_eq!(attempt.failed.as_deref(), Some("no sync"));

        // Too late: a failure after 60 s is not the upgrade's.
        setup(now - 61, "1.0.0");
        assert!(!restore_after_failed_start(
            &paths, &marker, "2.0.0", "x", now
        ));
        assert_eq!(std::fs::read_to_string(&paths.current).unwrap(), "new");

        // `orchester.prev` is the same version: nothing to go back to.
        setup(now - 5, "2.0.0");
        assert!(!restore_after_failed_start(
            &paths, &marker, "2.0.0", "x", now
        ));
        assert_eq!(std::fs::read_to_string(&paths.current).unwrap(), "new");

        // No marker, or one for another version: not an upgrade.
        setup(now - 5, "1.0.0");
        assert!(!restore_after_failed_start(
            &paths, &marker, "3.0.0", "x", now
        ));
        std::fs::remove_file(&marker).unwrap();
        assert!(!restore_after_failed_start(
            &paths, &marker, "2.0.0", "x", now
        ));
        assert_eq!(std::fs::read_to_string(&paths.current).unwrap(), "new");
    }
}
