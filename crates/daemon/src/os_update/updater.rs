//! Updates this node when its turn comes (D19.8).

use anyhow::Context;
use helper::{HelperRequest, HelperResponse};
use iroh::PublicKey;
use iroh_blobs::Hash;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use types::{OsReport, OsState};

use super::{LOOK_EVERY, OsNodes, Release, Trial, checker};
use crate::node::Node;

/// How long one file of a release may take from the other members.
const DOWNLOAD_WITHIN: Duration = Duration::from_secs(15 * 60);
/// How long the replicas may take to move to other nodes.
const DRAIN_WITHIN: Duration = Duration::from_secs(10 * 60);
/// The other nodes learn about the restart before it happens.
const TELL_WITHIN: Duration = Duration::from_secs(3);
const RESTART_WITHIN: Duration = Duration::from_secs(5 * 60);
const WARN_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// How far the reported start may be off before it is reported again, as
/// after the clock was set.
const CLOCK_TOLERANCE_SECS: u64 = 60;

/// An update this node tried, kept until the new version has proven itself:
/// if that does not start, the firmware goes back to the old one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Attempt {
    version: String,
    /// The `SetOsUpdates` it followed. A new one tries again.
    policy: String,
    /// Why it failed before the restart.
    error: Option<String>,
}

impl Attempt {
    fn read(path: &Path) -> Option<Self> {
        toml::from_str(&std::fs::read_to_string(path).ok()?).ok()
    }

    fn write(&self, path: &Path) -> anyhow::Result<()> {
        // Whole or not at all, also when the power fails.
        let new = path.with_extension("new");
        let mut file = std::fs::File::create(&new)?;
        file.write_all(toml::to_string(self)?.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(new, path)?;
        Ok(())
    }

    /// What it means for a node that runs `running`.
    fn outcome(&self, running: &str, proven: bool) -> Outcome {
        match (&self.error, self.version == running) {
            (Some(reason), _) => Outcome::Failed(reason.clone()),
            (None, true) if proven => Outcome::Done,
            (None, true) => Outcome::Proving,
            (None, false) => Outcome::Failed(format!("{} did not start", self.version)),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Failed(String),
    /// It runs, and may still fall back.
    Proving,
    Done,
}

/// What the helper says about the running system.
struct System {
    version: String,
    proven: bool,
    tpm: bool,
    secure_boot: bool,
    encrypted: bool,
}

struct Updater {
    node: Node,
    own: PublicKey,
    /// Where the files of a release are for the helper.
    files: PathBuf,
    attempt: PathBuf,
    system: System,
    reported: Option<OsReport>,
    warned: Option<Instant>,
    trial: Trial,
}

/// Reports what this node runs and follows the releases. `dir` is the
/// node's own.
pub(crate) async fn run(node: Node, dir: PathBuf) {
    let own = match node.registry.own_id() {
        Ok(own) => own,
        Err(e) => {
            tracing::warn!(error = %e, "cannot update without a node id");
            return;
        }
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(error = %e, "cannot update without {}", dir.display());
        return;
    }
    let system = loop {
        match ask_system().await {
            Ok(system) => break system,
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "cannot tell which system runs"),
        }
        tokio::time::sleep(LOOK_EVERY * 6).await;
    };
    let mut updater = Updater {
        node,
        own,
        files: dir.join("files"),
        attempt: dir.join("attempt.toml"),
        system,
        reported: None,
        warned: None,
        trial: Trial::from_env(),
    };
    loop {
        if let Err(e) = updater.look().await {
            tracing::warn!(error = %format!("{e:#}"), "could not follow the releases");
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
}

async fn ask(request: HelperRequest) -> anyhow::Result<HelperResponse> {
    match helper::request(Path::new(helper::SOCKET), &request).await? {
        HelperResponse::Error { message } => Err(anyhow::Error::msg(message)),
        response => Ok(response),
    }
}

async fn ask_system() -> anyhow::Result<System> {
    match ask(HelperRequest::SystemStatus).await? {
        HelperResponse::SystemStatus {
            version,
            counting,
            tpm,
            secure_boot,
            encrypted,
            ..
        } => Ok(System {
            version,
            proven: !counting,
            tpm,
            secure_boot,
            encrypted,
        }),
        other => anyhow::bail!("Unexpected answer of the helper: {other:?}"),
    }
}

/// When this machine started, in unix seconds.
fn started_at() -> anyhow::Result<u64> {
    let uptime = std::fs::read_to_string("/proc/uptime")?;
    let seconds: f64 = uptime
        .split_whitespace()
        .next()
        .context("/proc/uptime is empty")?
        .parse()?;
    Ok(crate::upgrade::now_secs().saturating_sub(seconds as u64))
}

impl Updater {
    async fn look(&mut self) -> anyhow::Result<()> {
        if !self.system.proven {
            self.system = ask_system().await?;
        }
        if self.node.reset.is_pending() {
            // The admin's command waits for this before it removes the node.
            return self.report(OsState::Resetting).await;
        }
        let snapshot = self.node.state.snapshot();
        let releases = self.node.registry.os_releases().await?;
        let running = Version::parse(&self.system.version)?;
        self.warn_if_overdue(&releases, &running);
        let now = crate::upgrade::now_secs();
        let updates = snapshot.os_updates.as_ref();
        let policy = updates.and_then(|updates| updates.policy.as_ref());
        let target = policy
            .and_then(|policy| super::target(&releases, policy, now))
            .filter(|target| target.version > running);

        if let Some(attempt) = Attempt::read(&self.attempt) {
            match attempt.outcome(&self.system.version, self.system.proven) {
                Outcome::Proving => return self.report(OsState::Restarting).await,
                Outcome::Done => std::fs::remove_file(&self.attempt)?,
                Outcome::Failed(reason) => {
                    let same_policy = updates
                        .is_some_and(|updates| updates.version.to_string() == attempt.policy);
                    let newer = target.is_some_and(|target| {
                        Version::parse(&attempt.version).is_ok_and(|failed| target.version > failed)
                    });
                    if same_policy && !newer {
                        return self.report(OsState::Failed { reason }).await;
                    }
                    std::fs::remove_file(&self.attempt)?;
                }
            }
        }
        match target {
            Some(target) if self.is_turn(target).await? => self.update(target).await,
            _ => self.report(OsState::Running).await,
        }
    }

    fn warn_if_overdue(&mut self, releases: &[Release], running: &Version) {
        let is_due = self
            .warned
            .is_none_or(|warned| warned.elapsed() >= WARN_EVERY);
        if is_due && super::is_overdue(releases, running, crate::upgrade::now_secs()) {
            tracing::warn!(version = %running, "this node still lacks a security release");
            self.warned = Some(Instant::now());
        }
    }

    /// Tells the other nodes, if they do not know it yet.
    async fn report(&mut self, state: OsState) -> anyhow::Result<()> {
        let since = started_at()?;
        let mut report = OsReport {
            node_id: *self.own.as_bytes(),
            version: self.system.version.clone(),
            state,
            since,
            tpm: self.system.tpm,
            secure_boot: self.system.secure_boot,
            encrypted: self.system.encrypted,
        };
        if let Some(reported) = &self.reported
            && reported.since.abs_diff(since) <= CLOCK_TOLERANCE_SECS
        {
            report.since = reported.since;
        }
        if self.reported.as_ref() == Some(&report) {
            return Ok(());
        }
        tracing::info!(version = report.version, state = %report.state, "orchester-os");
        self.node.registry.report_os(&report).await?;
        self.reported = Some(report);
        Ok(())
    }

    /// Whether this node may update to `target` now.
    async fn is_turn(&self, target: &Release) -> anyhow::Result<bool> {
        let snapshot = self.node.state.snapshot();
        let Some(policy) = super::policy(&snapshot) else {
            return Ok(false);
        };
        let releases = self.node.registry.os_releases().await?;
        let running = Version::parse(&self.system.version)?;
        let security = super::is_security_update(&releases, &running, &target.version);
        let now = crate::upgrade::now_secs();
        if !super::in_window(policy, security, now) || !self.node.sees_majority().await? {
            return Ok(false);
        }
        let Some(reports) = self.node.registry.all_os_reports().await? else {
            return Ok(false);
        };
        let health = self
            .node
            .health
            .lock()
            .expect("tracker lock is not poisoned")
            .clone();
        let nodes = OsNodes {
            reports: &reports,
            liveness: &|node| health.liveness(node),
            asleep: &|node| health.is_asleep(node),
            trial: self.trial,
        };
        Ok(nodes.may_start(self.own, &target.version, security, now))
    }

    async fn update(&mut self, target: &Release) -> anyhow::Result<()> {
        let _awake = self.node.own_work.begin();
        // While it cannot download, it stays the one whose turn it is.
        self.report(OsState::Downloading).await?;
        self.download(target).await?;
        if !self.is_turn(target).await? {
            return self.report(OsState::Running).await;
        }

        self.report(OsState::Draining).await?;
        self.drain().await?;
        if !self.is_turn(target).await? {
            return self.report(OsState::Running).await;
        }

        self.report(OsState::Installing).await?;
        let snapshot = self.node.state.snapshot();
        let mut attempt = Attempt {
            version: target.version.to_string(),
            policy: snapshot
                .os_updates
                .as_ref()
                .map(|updates| updates.version.to_string())
                .unwrap_or_default(),
            error: None,
        };
        attempt.write(&self.attempt)?;
        let installed = self.install(target).await;
        let _ = std::fs::remove_dir_all(&self.files);
        if let Err(e) = installed {
            tracing::warn!(version = %target.version, error = %format!("{e:#}"), "could not install the release");
            attempt.error = Some(format!("{e:#}"));
            return attempt.write(&self.attempt);
        }

        self.report(OsState::Restarting).await?;
        tokio::time::sleep(TELL_WITHIN).await;
        ask(HelperRequest::RestartSystem).await?;
        // The shutdown ends this process.
        tokio::time::sleep(RESTART_WITHIN).await;
        attempt.error = Some("this machine did not restart".to_owned());
        attempt.write(&self.attempt)
    }

    async fn download(&self, target: &Release) -> anyhow::Result<()> {
        let downloader = crate::content::downloader(&self.node.blobs, &self.node.endpoint);
        for file in checker::files(&target.manifest) {
            checker::keep(&self.node, &target.version, file).await?;
            let hash = Hash::from_bytes(file.hash);
            if self.node.blobs.has(hash).await? {
                continue;
            }
            tracing::info!(version = %target.version, file = file.name, "downloading a file of the release");
            crate::content::download_within(
                &downloader,
                hash,
                || self.node.registry.content_providers(self.own),
                DOWNLOAD_WITHIN,
            )
            .await
            .with_context(|| format!("Could not download {}", file.name))?;
        }
        Ok(())
    }

    /// Waits until the owners have moved what can run elsewhere.
    async fn drain(&self) -> anyhow::Result<()> {
        let started = Instant::now();
        loop {
            let placements = self.node.placements.all().await?;
            let snapshot = self.node.state.snapshot();
            if !super::has_movable_replica(self.own, &placements, &snapshot) {
                return Ok(());
            }
            if started.elapsed() >= DRAIN_WITHIN {
                tracing::warn!("some replicas have nowhere else to run; restarting with them");
                return Ok(());
            }
            tokio::time::sleep(LOOK_EVERY).await;
        }
    }

    async fn install(&self, target: &Release) -> anyhow::Result<()> {
        let manifest = self
            .node
            .registry
            .signed_os_release(target)
            .await?
            .context("The release is gone")?;
        let _ = std::fs::remove_dir_all(&self.files);
        std::fs::create_dir_all(&self.files)?;
        for file in checker::files(&target.manifest) {
            let hash = Hash::from_bytes(file.hash);
            self.node
                .blobs
                .export(hash, self.files.join(&file.name))
                .await?;
        }
        let dir = self.files.to_str().context("The path is not UTF-8")?;
        ask(HelperRequest::InstallSystem {
            manifest,
            dir: dir.to_owned(),
        })
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attempt_is_over_once_the_new_version_has_proven_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attempt.toml");
        let mut attempt = Attempt {
            version: "1.1.0".into(),
            policy: "aa".into(),
            error: None,
        };
        attempt.write(&path).unwrap();
        assert_eq!(Attempt::read(&path).unwrap(), attempt);

        assert_eq!(attempt.outcome("1.1.0", false), Outcome::Proving);
        assert_eq!(attempt.outcome("1.1.0", true), Outcome::Done);
        // The firmware went back to the old version.
        let failed = |reason: &str| Outcome::Failed(reason.into());
        assert_eq!(
            attempt.outcome("1.0.0", true),
            failed("1.1.0 did not start")
        );

        attempt.error = Some("no space".into());
        assert_eq!(attempt.outcome("1.0.0", true), failed("no space"));
    }
}
