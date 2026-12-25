//! Replaces the replicas of a container one after the other. Every node
//! reports in `rollout/<id>` what its replicas run and whether they are
//! ready; a replica that works is replaced only once those with a lower
//! number run the new version, and all others are ready. If the new version does not
//! work, the rest keeps running the old one.

use iroh::PublicKey;
use std::collections::BTreeMap;
use types::{ContainerPath, RolloutProgress};

use crate::node_registry::NodeReport;
use crate::placement::Placement;

/// What the replicas of a node run, under `rollout/<id>` (postcard).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct NodeRollout {
    pub(crate) node_id: [u8; 32],
    pub(crate) replicas: Vec<ReplicaVersion>,
}

impl NodeReport for NodeRollout {
    const PREFIX: &'static [u8] = b"rollout/";

    fn node_id(&self) -> [u8; 32] {
        self.node_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReplicaVersion {
    pub(crate) container: ContainerPath,
    pub(crate) replica: u32,
    pub(crate) version: Version,
    pub(crate) progress: Progress,
}

/// What a replica runs: a deployment of the same spec that restarts its
/// containers is another version.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(crate) struct Version {
    pub(crate) spec_hash: [u8; 32],
    pub(crate) restarts: u32,
}

/// How far a replica is. Only grows at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Progress {
    /// It does not work yet, or not any more.
    Started,
    Ready,
    /// It did what it had to do, and does not start again.
    Finished,
}

/// The replica that `replica` of `container` waits for before it changes
/// to `version`, if any: one with a lower number that does not have the
/// version, or any that is not ready. Fewer than `parallel` of them are no
/// reason to wait. A replica that has no node, or whose node is `away`, holds up nothing.
/// Pure.
pub(crate) fn waits_for(
    container: &ContainerPath,
    replica: u32,
    version: Version,
    parallel: u32,
    placements: &[Placement],
    reports: &BTreeMap<PublicKey, NodeRollout>,
    away: impl Fn(PublicKey) -> bool,
) -> Option<u32> {
    let mut changing = placements
        .iter()
        .filter(|placement| placement.container == *container && placement.replica != replica)
        .filter_map(|placement| Some((placement.replica, placement.node_id()?)))
        .filter(|(_, node)| !away(*node))
        .filter(|(other, node)| {
            !reports.get(node).is_some_and(|report| {
                report.replicas.iter().any(|r| {
                    r.container == *container
                        && r.replica == *other
                        && (r.version == version || *other > replica)
                        && r.progress != Progress::Started
                })
            })
        })
        .map(|(other, _)| other)
        .collect::<Vec<u32>>();
    changing.sort_unstable();
    (changing.len() >= parallel.max(1) as usize).then(|| changing[0])
}

/// How far `replica` is with `version`, as its `node` reports it. Pure.
pub(crate) fn progress_of(
    container: &ContainerPath,
    replica: u32,
    node: Option<PublicKey>,
    version: Version,
    reports: &BTreeMap<PublicKey, NodeRollout>,
) -> RolloutProgress {
    let reported =
        node.and_then(|node| reports.get(&node))
            .and_then(|report| {
                report.replicas.iter().find(|r| {
                    r.container == *container && r.replica == replica && r.version == version
                })
            })
            .map(|r| r.progress);
    match reported {
        None => RolloutProgress::Waiting,
        Some(Progress::Started) => RolloutProgress::Started,
        Some(Progress::Ready) => RolloutProgress::Ready,
        Some(Progress::Finished) => RolloutProgress::Finished,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: Version = Version {
        spec_hash: [1; 32],
        restarts: 0,
    };
    const NEW: Version = Version {
        spec_hash: [2; 32],
        restarts: 0,
    };

    fn node(n: u8) -> PublicKey {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    /// Replica `n` runs on node `n` in the given version.
    fn cluster(
        replicas: &[(Version, Progress)],
    ) -> (Vec<Placement>, BTreeMap<PublicKey, NodeRollout>) {
        let container: ContainerPath = "my-app/web".parse().unwrap();
        let placements = (0..replicas.len())
            .map(|n| Placement {
                container: container.clone(),
                replica: n as u32,
                node: Some(*node(n as u8).as_bytes()),
                fencing: 1,
                sticky: false,
                written_by: [0; 32],
            })
            .collect();
        let reports = replicas
            .iter()
            .enumerate()
            .map(|(n, (version, progress))| {
                let report = NodeRollout {
                    node_id: *node(n as u8).as_bytes(),
                    replicas: vec![ReplicaVersion {
                        container: container.clone(),
                        replica: n as u32,
                        version: *version,
                        progress: *progress,
                    }],
                };
                (node(n as u8), report)
            })
            .collect();
        (placements, reports)
    }

    fn waits(replicas: &[(Version, Progress)], parallel: u32, away: Option<u8>) -> Vec<bool> {
        let (placements, reports) = cluster(replicas);
        (0..replicas.len() as u32)
            .map(|replica| {
                waits_for(
                    &"my-app/web".parse().unwrap(),
                    replica,
                    NEW,
                    parallel,
                    &placements,
                    &reports,
                    |id| away.is_some_and(|n| id == node(n)),
                )
                .is_some()
            })
            .collect()
    }

    #[test]
    fn replicas_change_one_after_the_other() {
        use Progress::{Finished, Ready, Started};
        let old = (OLD, Ready);

        assert_eq!(waits(&[old, old, old], 1, None), [false, true, true]);
        assert_eq!(
            waits(&[(NEW, Started), old, old], 1, None),
            [false, true, true]
        );
        assert_eq!(
            waits(&[(NEW, Ready), old, old], 1, None),
            [false, false, true]
        );
        assert_eq!(
            waits(&[(NEW, Finished), (NEW, Ready), old], 1, None),
            [false; 3]
        );
    }

    #[test]
    fn a_replica_keeps_running_while_a_later_one_is_down() {
        let old = (OLD, Progress::Ready);
        let down = (OLD, Progress::Started);

        assert_eq!(waits(&[old, old, down], 1, None), [true, true, true]);
        assert_eq!(waits(&[old, old, down], 1, Some(2)), [false, true, true]);
    }

    #[test]
    fn several_replicas_change_at_once_if_asked_to() {
        let old = (OLD, Progress::Ready);

        assert_eq!(
            waits(&[old, old, old, old], 2, None),
            [false, false, true, true]
        );
    }

    #[test]
    fn a_node_that_is_away_holds_up_nothing() {
        let old = (OLD, Progress::Ready);

        assert_eq!(waits(&[old, old, old], 1, Some(0)), [false, false, true]);
    }

    #[test]
    fn a_replica_is_ready_once_its_node_reports_the_version() {
        let (_, reports) = cluster(&[(OLD, Progress::Ready), (NEW, Progress::Ready)]);
        let container: ContainerPath = "my-app/web".parse().unwrap();
        let progress =
            |replica, on| progress_of(&container, replica, Some(node(on)), NEW, &reports);

        assert_eq!(progress(0, 0), RolloutProgress::Waiting);
        assert_eq!(progress(1, 1), RolloutProgress::Ready);
        // It moved, and its new node has not reported it.
        assert_eq!(progress(1, 0), RolloutProgress::Waiting);
    }

    #[test]
    fn a_restart_of_the_same_spec_is_another_version() {
        let again = Version { restarts: 1, ..NEW };

        assert_eq!(
            waits(&[(again, Progress::Ready), (OLD, Progress::Ready)], 1, None),
            [false, true]
        );
    }
}
