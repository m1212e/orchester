//! The nodes that run orchester-os update themselves, one after another
//! (D19.8).

mod checker;
mod updater;

use helper::release::{OsManifest, SignedManifest};
use iroh::PublicKey;
use semver::Version;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use types::{ContainerPath, Liveness, OsReport, OsState, OsUpdatePolicy};

pub(crate) use checker::run as check_releases;
pub(crate) use updater::run;

use crate::placement::Placement;
use crate::scheduler::owner;

/// The longest a security release waits after it came out.
const MAX_SECURITY_SOAK_SECS: u64 = 2 * 60 * 60;
/// After this, a node without a security release is shown as overdue.
const OVERDUE_SECS: u64 = 48 * 60 * 60;

/// How often a node looks at the releases and the other nodes.
const LOOK_EVERY: Duration = Duration::from_secs(5);

/// A release the release key signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    pub(crate) version: Version,
    pub(crate) manifest: OsManifest,
}

impl Release {
    /// From when on the nodes may install it, in unix seconds.
    fn ready_at(&self, policy: &OsUpdatePolicy) -> u64 {
        let soak = match self.manifest.security {
            true => policy.soak_secs.min(MAX_SECURITY_SOAK_SECS),
            false => policy.soak_secs,
        };
        self.manifest.released_at.saturating_add(soak)
    }
}

/// The releases for this machine's target among the registry's `entries`,
/// oldest version first. Any member can write an entry; only the release
/// key makes it count.
pub(crate) fn releases(
    entries: impl IntoIterator<Item = Vec<u8>>,
    release_key: &ssh_key::PublicKey,
) -> Vec<Release> {
    let mut releases: BTreeMap<Version, OsManifest> = BTreeMap::new();
    for entry in entries {
        let manifest =
            SignedManifest::from_bytes(&entry).and_then(|signed| signed.verify(release_key));
        let manifest = match manifest {
            Ok(manifest) => manifest,
            Err(e) => {
                tracing::debug!(error = %e, "ignoring a release");
                continue;
            }
        };
        let Ok(version) = Version::parse(&manifest.version) else {
            continue;
        };
        if manifest.target != crate::TARGET {
            continue;
        }
        // The same version signed twice: every node takes the later one.
        match releases.get(&version) {
            Some(known) if known.released_at >= manifest.released_at => {}
            _ => {
                releases.insert(version, manifest);
            }
        }
    }
    releases
        .into_iter()
        .map(|(version, manifest)| Release { version, manifest })
        .collect()
}

/// The version the nodes update to at `now`: the highest whose soak time is
/// over.
pub(crate) fn target<'a>(
    releases: &'a [Release],
    policy: &OsUpdatePolicy,
    now: u64,
) -> Option<&'a Release> {
    releases
        .iter()
        .rfind(|release| release.ready_at(policy) <= now)
}

/// Whether going from `own` to `target` closes a serious hole: a release in
/// between counts too, since the target contains it.
fn is_security_update(releases: &[Release], own: &Version, target: &Version) -> bool {
    releases.iter().any(|release| {
        release.manifest.security && release.version > *own && release.version <= *target
    })
}

/// The members that run orchester-os, as this node sees them.
struct OsNodes<'a> {
    reports: &'a BTreeMap<PublicKey, OsReport>,
    liveness: &'a dyn Fn(PublicKey) -> Liveness,
    asleep: &'a dyn Fn(PublicKey) -> bool,
    trial: Trial,
}

/// How many seconds the first node must run a release before the second
/// follows.
#[derive(Debug, Clone, Copy)]
struct Trial {
    normal: u64,
    security: u64,
}

impl Trial {
    const DEFAULT: Self = Self {
        normal: 60 * 60,
        security: 30 * 60,
    };

    /// `ORCHESTER_OS_TRIAL_SECS` shortens it; the image tests cannot wait
    /// that long.
    fn from_env() -> Self {
        let secs = std::env::var("ORCHESTER_OS_TRIAL_SECS").ok();
        match secs.and_then(|secs| secs.parse().ok()) {
            Some(secs) => Self {
                normal: secs,
                security: secs,
            },
            None => Self::DEFAULT,
        }
    }
}

impl OsNodes<'_> {
    /// Whether `node` runs `target`, or a newer version, and is done with
    /// its update.
    fn runs(&self, node: PublicKey, target: &Version) -> bool {
        self.reports.get(&node).is_some_and(|report| {
            report.state == OsState::Running
                && Version::parse(&report.version).is_ok_and(|version| version >= *target)
        })
    }

    /// Whether `node` was off before its turn came, so it says nothing
    /// about the release. One that went off during its update does.
    fn missed(&self, node: PublicKey, target: &Version) -> bool {
        let off = (self.liveness)(node) == Liveness::Dead || (self.asleep)(node);
        let idle = self
            .reports
            .get(&node)
            .is_none_or(|report| report.state == OsState::Running);
        off && idle && !self.runs(node, target)
    }

    /// Whether a node other than `own` is restarting for an update. It stays
    /// so if it does not come back: `Dead` may only mean that it needs long.
    fn is_another_away(&self, own: PublicKey) -> bool {
        self.reports.iter().any(|(node, report)| {
            *node != own && matches!(report.state, OsState::Installing | OsState::Restarting)
        })
    }

    /// Whether it is `own`'s turn to update to `target`: every node before
    /// it runs that or was off all along, the first one has for long enough,
    /// and no other node is away.
    fn may_start(&self, own: PublicKey, target: &Version, security: bool, now: u64) -> bool {
        let members: Vec<PublicKey> = self.reports.keys().copied().collect();
        let order = owner::rendezvous_order(
            blake3::hash(target.to_string().as_bytes()).as_bytes(),
            &members,
        );
        let runs = |node| self.runs(node, target);
        let is_turn = order
            .iter()
            .take_while(|node| **node != own)
            .all(|node| runs(*node) || self.missed(*node, target));
        if !is_turn || self.is_another_away(own) {
            return false;
        }
        let mut candidates = order
            .into_iter()
            .filter(|node| *node == own || !self.missed(*node, target));
        let Some(trial) = candidates.next().filter(|trial| *trial != own) else {
            return true;
        };
        // The trial is over once another node followed it.
        if candidates.any(runs) {
            return true;
        }
        let wait = if security {
            self.trial.security
        } else {
            self.trial.normal
        };
        runs(trial)
            && (self.liveness)(trial) == Liveness::Alive
            && self.reports[&trial].since.saturating_add(wait) <= now
    }
}

/// Whether nodes may restart at `now` for this update.
fn in_window(policy: &OsUpdatePolicy, security: bool, now: u64) -> bool {
    let minute = (now / 60 % (24 * 60)) as u16;
    policy.is_open(minute) || (security && !policy.strict_window)
}

/// The members that are about to restart into another version. The owners
/// move what they can off them.
pub(crate) fn restarting_nodes(reports: &BTreeMap<PublicKey, OsReport>) -> BTreeSet<PublicKey> {
    reports
        .iter()
        .filter(|(_, report)| {
            matches!(
                report.state,
                OsState::Draining | OsState::Installing | OsState::Restarting
            )
        })
        .map(|(node, _)| *node)
        .collect()
}

/// Whether `node` still has a replica that could run elsewhere.
fn has_movable_replica(
    node: PublicKey,
    placements: &[Placement],
    snapshot: &state::Snapshot,
) -> bool {
    let pinned: BTreeSet<ContainerPath> = snapshot
        .deployments
        .values()
        .flat_map(|deployment| &deployment.containers)
        .filter(|container| owner::effective_pin(snapshot, container).is_some())
        .map(|container| container.path())
        .collect();
    placements.iter().any(|placement| {
        placement.node_id() == Some(node)
            && !placement.sticky
            && !pinned.contains(&placement.container)
    })
}

/// Whether a node that runs `own` should have installed a security release
/// long ago.
fn is_overdue(releases: &[Release], own: &Version, now: u64) -> bool {
    releases.iter().any(|release| {
        release.manifest.security
            && release.version > *own
            && release.manifest.released_at.saturating_add(OVERDUE_SECS) < now
    })
}

/// What `cluster os-updates --status` and `nodes` show.
pub(crate) async fn status(
    registry: &crate::node_registry::NodeRegistry,
    snapshot: &state::Snapshot,
) -> anyhow::Result<types::OsUpdateStatus> {
    let now = crate::upgrade::now_secs();
    let releases = registry.os_releases().await?;
    let nodes: Vec<OsReport> = registry.os_reports().await?.into_values().collect();
    let policy = policy(snapshot).cloned();
    Ok(types::OsUpdateStatus {
        target: policy
            .as_ref()
            .and_then(|policy| target(&releases, policy, now))
            .map(|release| release.version.to_string()),
        overdue: nodes
            .iter()
            .filter(|node| {
                Version::parse(&node.version).is_ok_and(|own| is_overdue(&releases, &own, now))
            })
            .map(|node| node.node_id)
            .collect(),
        releases: releases
            .into_iter()
            .map(|release| types::OsRelease {
                version: release.manifest.version,
                released_at: release.manifest.released_at,
                security: release.manifest.security,
            })
            .collect(),
        policy,
        nodes,
    })
}

/// The policy in force, unless updates are off.
fn policy(snapshot: &state::Snapshot) -> Option<&OsUpdatePolicy> {
    snapshot.os_updates.as_ref()?.policy.as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;
    use helper::release::OsFile;

    const HOUR: u64 = 60 * 60;
    /// Midnight, UTC.
    const NOW: u64 = 20_000 * 24 * HOUR;

    fn key(seed: u8) -> ssh_key::PrivateKey {
        ssh_key::private::Ed25519Keypair::from_seed(&[seed; 32]).into()
    }

    fn release(version: &str, released_at: u64, security: bool) -> Release {
        let file = OsFile::describe("file", &b""[..]).unwrap();
        Release {
            version: version.parse().unwrap(),
            manifest: OsManifest {
                version: version.into(),
                target: crate::TARGET.into(),
                released_at,
                security,
                image: file.clone(),
                store: file.clone(),
                verity: file.clone(),
                uki: file,
                roothash: [0; 32],
            },
        }
    }

    fn policy(window: Option<(u16, u16)>) -> OsUpdatePolicy {
        OsUpdatePolicy {
            window,
            soak_secs: 24 * HOUR,
            strict_window: false,
            source: "https://releases.example".into(),
        }
    }

    fn found(releases: &[Release], now: u64) -> Option<String> {
        target(releases, &policy(None), now).map(|release| release.version.to_string())
    }

    /// Three nodes on 1.0.0 in the order in which they update to 1.1.0.
    struct Cluster {
        order: Vec<PublicKey>,
        reports: BTreeMap<PublicKey, OsReport>,
        dead: BTreeSet<PublicKey>,
        now: u64,
    }

    impl Cluster {
        fn new() -> Self {
            let nodes: Vec<PublicKey> = (1..=3)
                .map(|n| iroh::SecretKey::from_bytes(&[n; 32]).public())
                .collect();
            let order = owner::rendezvous_order(blake3::hash(b"1.1.0").as_bytes(), &nodes);
            let mut cluster = Self {
                order,
                reports: BTreeMap::new(),
                dead: BTreeSet::new(),
                now: NOW,
            };
            for index in 0..3 {
                cluster.report(index, "1.0.0", OsState::Running);
            }
            cluster
        }

        /// The node restarts, and says this from now on.
        fn report(&mut self, index: usize, version: &str, state: OsState) {
            let node = self.order[index];
            let report = OsReport {
                node_id: *node.as_bytes(),
                version: version.into(),
                state,
                since: self.now,
                tpm: true,
                secure_boot: true,
                encrypted: true,
            };
            self.reports.insert(node, report);
        }

        /// The nodes whose turn it is.
        fn turns(&self, security: bool) -> Vec<usize> {
            let nodes = OsNodes {
                reports: &self.reports,
                liveness: &|node| match self.dead.contains(&node) {
                    true => Liveness::Dead,
                    false => Liveness::Alive,
                },
                asleep: &|_| false,
                trial: Trial::DEFAULT,
            };
            let target = "1.1.0".parse().unwrap();
            (0..3)
                .filter(|index| !nodes.runs(self.order[*index], &target))
                .filter(|index| !self.dead.contains(&self.order[*index]))
                .filter(|index| nodes.may_start(self.order[*index], &target, security, self.now))
                .collect()
        }
    }

    #[test]
    fn a_release_waits_for_its_soak_time() {
        let releases = [
            release("1.0.0", NOW - 100 * HOUR, false),
            release("1.1.0", NOW, false),
        ];

        assert_eq!(found(&releases, NOW + 24 * HOUR - 1).unwrap(), "1.0.0");
        assert_eq!(found(&releases, NOW + 24 * HOUR).unwrap(), "1.1.0");
        assert_eq!(found(&releases[1..], NOW), None);
    }

    #[test]
    fn a_security_release_skips_the_window_and_most_of_the_soak() {
        let releases = [
            release("1.1.0", NOW, true),
            release("1.2.0", NOW + HOUR, false),
        ];
        assert_eq!(found(&releases, NOW + 2 * HOUR - 1), None);
        assert_eq!(found(&releases, NOW + 2 * HOUR).unwrap(), "1.1.0");

        // A later release contains the fix.
        let version = |text: &str| text.parse::<Version>().unwrap();
        let security = |own, target| is_security_update(&releases, &version(own), &version(target));
        assert!(security("1.0.0", "1.1.0"));
        assert!(security("1.0.0", "1.2.0"));
        assert!(!security("1.1.0", "1.2.0"));

        let mut policy = policy(Some((120, 300)));
        assert!(in_window(&policy, true, NOW));
        assert!(!in_window(&policy, false, NOW));
        policy.strict_window = true;
        assert!(!in_window(&policy, true, NOW));
        // Less soak than the security limit stays less.
        policy.soak_secs = 60;
        assert!(target(&releases, &policy, NOW + 60).is_some());

        assert!(!is_overdue(&releases, &version("1.0.0"), NOW + 48 * HOUR));
        assert!(is_overdue(&releases, &version("1.0.0"), NOW + 49 * HOUR));
        assert!(!is_overdue(&releases, &version("1.1.0"), NOW + 99 * HOUR));
    }

    #[test]
    fn the_second_node_waits_for_the_trial() {
        let mut cluster = Cluster::new();
        cluster.report(0, "1.1.0", OsState::Running);
        cluster.now += HOUR / 2;
        assert_eq!(cluster.turns(true), [1]);
        assert!(cluster.turns(false).is_empty());
        cluster.now += HOUR / 2;
        assert_eq!(cluster.turns(false), [1]);

        // A restart starts the hour again.
        cluster.report(0, "1.1.0", OsState::Running);
        cluster.now += HOUR - 1;
        assert!(cluster.turns(false).is_empty());
        cluster.now += 1;
        assert_eq!(cluster.turns(false), [1]);

        // The trial went off: nobody follows.
        cluster.dead.insert(cluster.order[0]);
        assert!(cluster.turns(false).is_empty());
        cluster.report(0, "1.0.0", OsState::Restarting);
        cluster.now += HOUR;
        assert!(cluster.turns(false).is_empty());

        // A node that was off all along is no trial, the next one is.
        cluster.report(0, "1.0.0", OsState::Running);
        assert_eq!(cluster.turns(false), [1]);
        cluster.report(1, "1.1.0", OsState::Running);
        assert!(cluster.turns(false).is_empty());
        cluster.now += HOUR;
        assert_eq!(cluster.turns(false), [2]);
    }

    #[test]
    fn nothing_starts_outside_the_window() {
        let at = |window, hours: u64, minutes: u64| {
            in_window(&policy(window), false, NOW + hours * HOUR + minutes * 60)
        };
        let night = Some((120, 300));
        assert!(!at(night, 1, 59));
        assert!(at(night, 2, 0));
        assert!(at(night, 4, 59));
        assert!(!at(night, 5, 0));

        let across_midnight = Some((23 * 60, 60));
        assert!(!at(across_midnight, 22, 59));
        assert!(at(across_midnight, 23, 0));
        assert!(at(across_midnight, 0, 59));
        assert!(!at(across_midnight, 1, 0));

        assert!(at(None, 12, 0));
    }

    #[test]
    fn nodes_update_one_at_a_time() {
        let mut cluster = Cluster::new();
        assert_eq!(cluster.turns(false), [0]);

        let steps = [
            OsState::Downloading,
            OsState::Draining,
            OsState::Installing,
            OsState::Restarting,
        ];
        for state in steps {
            cluster.report(0, "1.0.0", state);
            cluster.now += 2 * HOUR;
            assert_eq!(cluster.turns(false), [0]);
        }
        // The new version runs, but may still fall back.
        cluster.report(0, "1.1.0", OsState::Restarting);
        cluster.now += 2 * HOUR;
        assert!(!cluster.turns(false).contains(&1));

        cluster.report(0, "1.1.0", OsState::Running);
        cluster.now += 2 * HOUR;
        assert_eq!(cluster.turns(false), [1]);
        // Only the first node is a trial.
        cluster.report(1, "1.1.0", OsState::Running);
        assert_eq!(cluster.turns(false), [2]);

        // A failed node stops the others.
        let reason = String::new();
        cluster.report(1, "1.0.0", OsState::Failed { reason });
        assert!(!cluster.turns(false).contains(&2));
    }

    #[test]
    fn nobody_starts_while_another_node_is_away() {
        let mut cluster = Cluster::new();
        cluster.report(0, "1.1.0", OsState::Running);
        cluster.now += 2 * HOUR;
        // A server may need longer to restart than it takes to count as dead.
        for state in [OsState::Installing, OsState::Restarting] {
            cluster.report(1, "1.0.0", state);
            cluster.dead.insert(cluster.order[1]);
            assert!(!cluster.turns(false).contains(&2));
        }

        // The second node seemed dead, so the third one started.
        cluster.report(1, "1.0.0", OsState::Running);
        assert_eq!(cluster.turns(false), [2]);
        cluster.report(2, "1.0.0", OsState::Installing);
        cluster.dead.clear();
        assert!(!cluster.turns(false).contains(&1));
        cluster.report(2, "1.1.0", OsState::Running);
        assert_eq!(cluster.turns(false), [1]);
    }

    #[test]
    fn an_unsigned_release_does_not_count() {
        let signed = |release: &Release, seed| {
            SignedManifest::sign(&release.manifest, &key(seed))
                .unwrap()
                .to_bytes()
                .unwrap()
        };
        let good = release("1.1.0", 1, false);
        let mut other_machine = release("1.2.0", 1, false);
        other_machine.manifest.target = "riscv64gc-unknown-linux-gnu".into();
        let entries = [
            signed(&good, 1),
            signed(&release("9.0.0", 1, true), 2),
            signed(&other_machine, 1),
            b"nonsense".to_vec(),
        ];

        assert_eq!(releases(entries, key(1).public_key()), [good]);
    }
}
