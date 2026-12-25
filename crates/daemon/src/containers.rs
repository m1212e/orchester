//! What `orchester ps` shows (D8.6): every replica of the live deployments,
//! joined with its resolved placement and the report of the node it is
//! placed on.

use iroh::PublicKey;
use state::Snapshot;
use std::collections::BTreeMap;
use types::{Container, ContainerEntry, ContainerPath, ContainerStatus, Liveness, SpacePath};

use crate::node_registry::NodeContainers;
use crate::placement::Placement;

/// Why a replica without a placement has no node yet.
pub(crate) const NOT_PLACED_YET: &str = "waiting for its owner";
/// Why an unplaced replica has no node (D8.3).
pub(crate) const NOT_ENOUGH_NODES: &str = "not enough nodes";

/// Why a sticky replica on a `Dead` node does not move (D9.4).
pub(crate) fn waiting_for_node(name: &str) -> String {
    format!("waiting for node {name}")
}

/// Why a replica whose data lies on nodes that cannot take it now has no
/// node.
pub(crate) fn waiting_for_data(names: &[String]) -> String {
    match names {
        [] => "its volumes are on different nodes".to_owned(),
        [name] => format!("waiting for node {name}, which has its volumes"),
        names => format!(
            "waiting for one of the nodes {}, which have its volumes",
            names.join(", ")
        ),
    }
}

/// The replicas below each container's `replicas` in the live deployments
/// in `space` (and the spaces below it; all with `None`), sorted by
/// container path and replica. Pure.
///
/// A replica's node comes from its resolved placement; its status and
/// message from that node's report, if the report names the placement's
/// fencing token or a newer one. Without a node the message says why; a
/// sticky replica whose node is `Dead` says it waits for that node (D9.4).
pub(crate) fn entries(
    snapshot: &Snapshot,
    placements: &[Placement],
    reports: &BTreeMap<PublicKey, NodeContainers>,
    names: &BTreeMap<PublicKey, String>,
    space: Option<&SpacePath>,
    unplaced_reason: &dyn Fn(&Container, u32) -> String,
    liveness: &dyn Fn(PublicKey) -> Liveness,
) -> Vec<ContainerEntry> {
    let placed: BTreeMap<(&ContainerPath, u32), &Placement> = placements
        .iter()
        .map(|placement| ((&placement.container, placement.replica), placement))
        .collect();
    let mut entries = Vec::new();
    for deployment in snapshot.deployments.values() {
        for container in &deployment.containers {
            let path = container.path();
            if !space.is_none_or(|space| within(&path.space, space)) {
                continue;
            }
            for replica in 0..container.spec.replicas {
                let placement = placed.get(&(&path, replica));
                let node = placement.and_then(|placement| placement.node_id());
                let report = node.and_then(|node| {
                    reports.get(&node)?.containers.iter().find(|report| {
                        report.container == path
                            && report.replica == replica
                            && placement.is_some_and(|p| report.fencing >= p.fencing)
                    })
                });
                // What a node said before it died says nothing about now.
                let dead = node.is_some_and(|node| liveness(node) == Liveness::Dead);
                let message = match (placement, node) {
                    (None, _) => Some(NOT_PLACED_YET.to_owned()),
                    (Some(_), None) => Some(unplaced_reason(container, replica)),
                    (Some(placement), Some(node)) if placement.sticky && dead => {
                        let name = names
                            .get(&node)
                            .cloned()
                            .unwrap_or_else(|| node.to_string());
                        Some(waiting_for_node(&name))
                    }
                    (Some(_), Some(_)) => report.and_then(|report| report.message.clone()),
                };
                entries.push(ContainerEntry {
                    container: path.clone(),
                    replica,
                    node: node.map(|node| *node.as_bytes()),
                    node_name: node.and_then(|node| names.get(&node).cloned()),
                    status: report.map(|report| match dead {
                        true => ContainerStatus::Unknown,
                        false => report.status,
                    }),
                    message,
                    address: report.and_then(|report| report.address),
                    // The node's handle mirrors it (D6.9).
                    address_v6: None,
                });
            }
        }
    }
    entries.sort_by(|a, b| (&a.container, a.replica).cmp(&(&b.container, b.replica)));
    entries
}

/// Whether `space` is `parent` or lies below it.
pub(crate) fn within(space: &SpacePath, parent: &SpacePath) -> bool {
    let (space, parent) = (space.as_str(), parent.as_str());
    space == parent
        || space
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_registry::ContainerReport;
    use state::{Deployment, OpHash};
    use types::ContainerSpec;

    fn node(seed: u8) -> PublicKey {
        iroh::SecretKey::from_bytes(&[seed; 32]).public()
    }

    fn snapshot(root: &str, name: &str, replicas: u32) -> Snapshot {
        let container = Container {
            space: root.parse().unwrap(),
            name: name.to_owned(),
            spec: ContainerSpec {
                replicas,
                ..ContainerSpec::new("registry:5000/orchester-test:1")
            },
        };
        let mut snapshot = Snapshot::default();
        snapshot.deployments.insert(
            root.parse().unwrap(),
            Deployment {
                version: OpHash([1; 32]),
                seq: 1,
                deploy_seq: 1,
                containers: vec![container],
                restarts: 0,
            },
        );
        snapshot
    }

    fn placement(path: &str, replica: u32, node: Option<PublicKey>, fencing: u64) -> Placement {
        Placement {
            container: path.parse().unwrap(),
            replica,
            node: node.map(|node| *node.as_bytes()),
            fencing,
            sticky: false,
            written_by: [0; 32],
        }
    }

    #[test]
    fn joins_placements_with_the_reports_of_their_nodes() {
        let snapshot = snapshot("my-app", "web", 3);
        let placements = [
            placement("my-app/web", 0, Some(node(1)), 2),
            placement("my-app/web", 1, None, 1),
        ];
        let reports = BTreeMap::from([(
            node(1),
            NodeContainers {
                node_id: *node(1).as_bytes(),
                containers: vec![ContainerReport {
                    container: "my-app/web".parse().unwrap(),
                    replica: 0,
                    fencing: 2,
                    status: ContainerStatus::Running,
                    message: None,
                    address: None,
                }],
            },
        )]);
        let names = BTreeMap::from([(node(1), "node1".to_owned())]);

        let entries = entries(
            &snapshot,
            &placements,
            &reports,
            &names,
            None,
            &|_, _| NOT_ENOUGH_NODES.to_owned(),
            &|_| Liveness::Alive,
        );

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].node_name.as_deref(), Some("node1"));
        assert_eq!(entries[0].status, Some(ContainerStatus::Running));
        assert_eq!(entries[1].node, None);
        assert_eq!(entries[1].message.as_deref(), Some(NOT_ENOUGH_NODES));
        assert_eq!(entries[2].message.as_deref(), Some(NOT_PLACED_YET));
    }

    #[test]
    fn a_report_under_an_older_fencing_token_does_not_count() {
        let snapshot = snapshot("my-app", "web", 1);
        let placements = [placement("my-app/web", 0, Some(node(1)), 3)];
        let reports = BTreeMap::from([(
            node(1),
            NodeContainers {
                node_id: *node(1).as_bytes(),
                containers: vec![ContainerReport {
                    container: "my-app/web".parse().unwrap(),
                    replica: 0,
                    fencing: 2,
                    status: ContainerStatus::Running,
                    message: None,
                    address: None,
                }],
            },
        )]);

        let entries = entries(
            &snapshot,
            &placements,
            &reports,
            &BTreeMap::new(),
            None,
            &|_, _| String::new(),
            &|_| Liveness::Alive,
        );

        assert_eq!(entries[0].status, None);
    }

    #[test]
    fn a_space_filter_keeps_that_space_and_those_below() {
        let mut snapshot = snapshot("my-app", "web", 1);
        snapshot
            .deployments
            .extend(self::snapshot("my-app-2", "web", 1).deployments);

        let only = |space: &str| {
            entries(
                &snapshot,
                &[],
                &BTreeMap::new(),
                &BTreeMap::new(),
                Some(&space.parse().unwrap()),
                &|_, _| String::new(),
                &|_| Liveness::Alive,
            )
        };

        assert_eq!(only("my-app").len(), 1);
        assert_eq!(only("my-app-2").len(), 1);
        assert_eq!(only("other").len(), 0);
    }

    #[test]
    fn a_replica_on_a_dead_node_does_not_count_as_running() {
        let snapshot = snapshot("my-app", "web", 1);
        let placements = [placement("my-app/web", 0, Some(node(1)), 1)];
        let reports = BTreeMap::from([(
            node(1),
            NodeContainers {
                node_id: *node(1).as_bytes(),
                containers: vec![ContainerReport {
                    container: "my-app/web".parse().unwrap(),
                    replica: 0,
                    fencing: 1,
                    status: ContainerStatus::Running,
                    message: None,
                    address: None,
                }],
            },
        )]);

        let status = |liveness: Liveness| {
            entries(
                &snapshot,
                &placements,
                &reports,
                &BTreeMap::new(),
                None,
                &|_, _| String::new(),
                &|_| liveness,
            )[0]
            .status
        };

        assert_eq!(status(Liveness::Suspect), Some(ContainerStatus::Running));
        assert_eq!(status(Liveness::Dead), Some(ContainerStatus::Unknown));
    }

    #[test]
    fn a_sticky_replica_on_a_dead_node_waits_for_it() {
        let snapshot = snapshot("my-app", "web", 2);
        let sticky = |replica, node| Placement {
            sticky: true,
            ..placement("my-app/web", replica, Some(node), 1)
        };
        let placements = [sticky(0, node(1)), sticky(1, node(2))];
        let names = BTreeMap::from([(node(1), "node1".to_owned())]);

        let entries = entries(
            &snapshot,
            &placements,
            &BTreeMap::new(),
            &names,
            None,
            &|_, _| String::new(),
            &|_| Liveness::Dead,
        );

        assert_eq!(
            entries[0].message.as_deref(),
            Some("waiting for node node1")
        );
        assert_eq!(
            entries[1].message,
            Some(format!("waiting for node {}", node(2)))
        );

        // Not while the node is alive or suspect, nor for a replica that is
        // not sticky.
        let alive = self::entries(
            &snapshot,
            &[
                sticky(0, node(1)),
                placement("my-app/web", 1, Some(node(2)), 1),
            ],
            &BTreeMap::new(),
            &names,
            None,
            &|_, _| String::new(),
            &|node| {
                if node == self::node(1) {
                    Liveness::Suspect
                } else {
                    Liveness::Dead
                }
            },
        );
        assert_eq!(alive[0].message, None);
        assert_eq!(alive[1].message, None);
    }
}
