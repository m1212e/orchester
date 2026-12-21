//! Who owns a container (§13 rule 1): the node with the highest rendezvous
//! hash of `(container path, node id)` among the alive members it sees.

use iroh::PublicKey;
use state::Snapshot;
use std::collections::BTreeMap;
use types::{ContainerPath, ContainerSpec, Liveness, Pin};

use super::score::{Candidate, choose};
use crate::health::Capacity;
use crate::placement::{FENCING_STEP, Placement};

/// The placements this node must write as the owner of containers (D8.4).
/// Pure; `placements` are the resolved ones.
///
/// Nothing without a majority (§13 rule 2). For every container this node
/// owns, each replica below `replicas` whose placement is missing, unplaced
/// or on a node that is no member (or a `Dead` one, until D9.4 heals it)
/// gets a node chosen by `score::choose`; a placement on a `Suspect` member
/// stays. Replicas above `replicas`, and those of containers no longer
/// deployed, are unplaced. Each rewrite raises the fencing token.
pub(crate) fn plan(
    snapshot: &Snapshot,
    placements: &[Placement],
    liveness: &dyn Fn(PublicKey) -> Liveness,
    capacity: &BTreeMap<PublicKey, Capacity>,
    members: &[PublicKey],
    own_id: PublicKey,
    sees_majority: bool,
) -> Vec<Placement> {
    if !sees_majority {
        return Vec::new();
    }
    let alive: Vec<PublicKey> = members
        .iter()
        .copied()
        .filter(|node| liveness(*node) == Liveness::Alive)
        .collect();
    let owns = |container: &ContainerPath| owner(container, &alive) == Some(own_id);
    let mut resolved: BTreeMap<&ContainerPath, BTreeMap<u32, &Placement>> = BTreeMap::new();
    for placement in placements {
        resolved
            .entry(&placement.container)
            .or_default()
            .insert(placement.replica, placement);
    }
    // What the nodes can take, less what this plan already put on them.
    let mut capacity = capacity.clone();
    let mut written = Vec::new();
    let unplace = |placement: &Placement| Placement {
        node: None,
        fencing: placement.fencing + FENCING_STEP,
        written_by: *own_id.as_bytes(),
        ..placement.clone()
    };

    let containers = snapshot
        .deployments
        .values()
        .flat_map(|deployment| deployment.containers.iter());
    let mut deployed = std::collections::BTreeSet::new();
    for container in containers {
        let path = container.path();
        deployed.insert(path.clone());
        if !owns(&path) {
            continue;
        }
        let existing = resolved.get(&path).cloned().unwrap_or_default();
        let replicas = container.spec.replicas;
        let sticky = container.spec.pin == Some(Pin::Auto);

        // The placements that stay where they are.
        let mut kept: BTreeMap<u32, PublicKey> = BTreeMap::new();
        for replica in 0..replicas {
            let Some(node) = existing.get(&replica).and_then(|p| p.node_id()) else {
                continue;
            };
            let sticky_kept = existing[&replica].sticky;
            let stays =
                members.contains(&node) && (liveness(node) != Liveness::Dead || sticky_kept);
            if stays {
                kept.insert(replica, node);
            }
        }
        for replica in 0..replicas {
            if kept.contains_key(&replica) {
                continue;
            }
            let previous = existing.get(&replica).copied();
            let candidates: Vec<Candidate> = alive
                .iter()
                .map(|node| {
                    let free = capacity.get(node).copied().unwrap_or_default();
                    Candidate {
                        node: *node,
                        free_memory_mb: free.free_memory_mb,
                        free_cpu_millicores: free.free_cpu_millicores,
                        containers: free.containers,
                        hosts_replica_of_same_container: kept.values().any(|n| n == node),
                    }
                })
                .collect();
            let fencing = previous.map_or(0, |p| p.fencing) + FENCING_STEP;
            match choose(&path, &container.spec, &candidates) {
                Some(node) => {
                    kept.insert(replica, node);
                    take(&mut capacity, node, &container.spec);
                    written.push(Placement {
                        container: path.clone(),
                        replica,
                        node: Some(*node.as_bytes()),
                        fencing,
                        sticky,
                        written_by: *own_id.as_bytes(),
                    });
                }
                // Not enough nodes: the replica stays unplaced, and a node
                // that still has it stops it.
                None => match previous {
                    Some(previous) if previous.node.is_none() => {}
                    Some(previous) => written.push(unplace(previous)),
                    None => written.push(Placement {
                        container: path.clone(),
                        replica,
                        node: None,
                        fencing,
                        sticky,
                        written_by: *own_id.as_bytes(),
                    }),
                },
            }
        }
        for (replica, placement) in existing.range(replicas..) {
            debug_assert!(*replica >= replicas);
            if placement.node.is_some() {
                written.push(unplace(placement));
            }
        }
    }

    // Containers no longer deployed: their owner unplaces what is left,
    // but only where the state knows the deployment they belonged to, so a
    // node that has not synced a deployment yet does not unplace it.
    for (path, existing) in &resolved {
        if deployed.contains(*path) || !knows_root_of(snapshot, path) || !owns(path) {
            continue;
        }
        for placement in existing.values() {
            if placement.node.is_some() {
                written.push(unplace(placement));
            }
        }
    }
    written
}

/// Whether `container` lies under a deployment root the snapshot holds,
/// live or deleted.
fn knows_root_of(snapshot: &Snapshot, container: &ContainerPath) -> bool {
    let space = container.space.as_str();
    snapshot
        .deployments
        .keys()
        .chain(snapshot.deleted_deployments.keys())
        .any(|root| {
            let root = root.as_str();
            space == root
                || space
                    .strip_prefix(root)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

/// Counts a new replica against what `node` can take.
fn take(capacity: &mut BTreeMap<PublicKey, Capacity>, node: PublicKey, spec: &ContainerSpec) {
    let free = capacity.entry(node).or_default();
    let resources = spec.resources.as_ref();
    free.free_memory_mb = free
        .free_memory_mb
        .saturating_sub(resources.and_then(|r| r.memory_mb).unwrap_or(0));
    free.free_cpu_millicores = free
        .free_cpu_millicores
        .saturating_sub(resources.and_then(|r| r.cpu_millicores).unwrap_or(0));
    free.containers += 1;
}

/// The owner of `container` among the `alive` nodes, if there is one.
pub(crate) fn owner(container: &ContainerPath, alive: &[PublicKey]) -> Option<PublicKey> {
    rendezvous_order(container.to_string().as_bytes(), alive)
        .first()
        .copied()
}

/// `nodes` ordered by `blake3(key ‖ node id)`, highest first. Equal nodes
/// keep one place each; the order does not depend on the order of `nodes`.
pub(crate) fn rendezvous_order(key: &[u8], nodes: &[PublicKey]) -> Vec<PublicKey> {
    let mut ranked: Vec<([u8; 32], PublicKey)> = nodes
        .iter()
        .map(|node| (rendezvous_hash(key, node), *node))
        .collect();
    // Highest hash first; the node id only breaks a tie no hash will give.
    ranked.sort_by(|a, b| b.cmp(a));
    ranked.dedup_by_key(|(_, node)| *node);
    ranked.into_iter().map(|(_, node)| node).collect()
}

/// `blake3(key ‖ node id)`.
pub(crate) fn rendezvous_hash(key: &[u8], node: &PublicKey) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(key);
    hasher.update(node.as_bytes());
    *hasher.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use state::{Deployment, OpHash};
    use types::{Container, ContainerSpec};

    fn nodes(count: usize) -> Vec<PublicKey> {
        (0..count)
            .map(|_| iroh::SecretKey::generate().public())
            .collect()
    }

    fn path(name: &str) -> ContainerPath {
        ContainerPath::new("my-app".parse().unwrap(), name)
    }

    #[test]
    fn the_owner_is_the_same_whatever_the_order_of_nodes() {
        let mut nodes = nodes(5);
        let container = path("web");

        let first = owner(&container, &nodes).unwrap();
        nodes.reverse();
        let reversed = owner(&container, &nodes).unwrap();
        nodes.rotate_left(2);
        let rotated = owner(&container, &nodes).unwrap();

        assert_eq!(first, reversed);
        assert_eq!(first, rotated);
        assert!(nodes.contains(&first));
        let order = rendezvous_order(container.to_string().as_bytes(), &nodes);
        assert_eq!(order.first(), Some(&first));
        assert_eq!(order.len(), nodes.len());
    }

    #[test]
    fn losing_a_node_moves_only_its_containers() {
        let nodes = nodes(5);
        let containers: Vec<ContainerPath> = (0..100).map(|i| path(&format!("web-{i}"))).collect();
        let before: BTreeMap<&ContainerPath, PublicKey> = containers
            .iter()
            .map(|c| (c, owner(c, &nodes).unwrap()))
            .collect();
        let lost = nodes[2];
        let remaining: Vec<PublicKey> = nodes.iter().copied().filter(|n| *n != lost).collect();

        let mut moved = 0;
        for container in &containers {
            let after = owner(container, &remaining).unwrap();
            if before[container] == lost {
                assert_ne!(after, lost);
                moved += 1;
            } else {
                assert_eq!(after, before[container], "{container} changed its owner");
            }
        }
        assert!(moved > 0, "the lost node owned no container of 100");
    }

    #[test]
    fn no_alive_nodes_means_no_owner() {
        assert_eq!(owner(&path("web"), &[]), None);
    }

    fn spec(replicas: u32) -> ContainerSpec {
        ContainerSpec {
            image: "nginx".to_owned(),
            replicas,
            volumes: Vec::new(),
            env: Default::default(),
            ports: Vec::new(),
            resources: None,
            pin: None,
            proxy: None,
            backend: None,
            command: None,
            power: None,
        }
    }

    fn snapshot(replicas: u32) -> Snapshot {
        let mut snapshot = Snapshot::default();
        snapshot.deployments.insert(
            "my-app".parse().unwrap(),
            Deployment {
                version: OpHash([1; 32]),
                seq: 1,
                deploy_seq: 1,
                containers: vec![Container {
                    space: "my-app".parse().unwrap(),
                    name: "web".to_owned(),
                    spec: spec(replicas),
                }],
                restarts: 0,
            },
        );
        snapshot
    }

    fn capacity(nodes: &[PublicKey]) -> BTreeMap<PublicKey, Capacity> {
        nodes
            .iter()
            .map(|node| {
                (
                    *node,
                    Capacity {
                        free_memory_mb: 4096,
                        free_cpu_millicores: 4000,
                        containers: 0,
                    },
                )
            })
            .collect()
    }

    fn placed(replica: u32, node: PublicKey, fencing: u64, writer: PublicKey) -> Placement {
        Placement {
            container: path("web"),
            replica,
            node: Some(*node.as_bytes()),
            fencing,
            sticky: false,
            written_by: *writer.as_bytes(),
        }
    }

    /// Three alive members and the owner of `my-app/web` among them.
    fn members() -> (Vec<PublicKey>, PublicKey) {
        let members = nodes(3);
        let owner = owner(&path("web"), &members).unwrap();
        (members, owner)
    }

    fn all_alive(_: PublicKey) -> Liveness {
        Liveness::Alive
    }

    #[test]
    fn the_owner_places_every_replica_of_a_new_deployment() {
        let (members, own) = members();

        let written = plan(
            &snapshot(2),
            &[],
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
        );

        assert_eq!(written.len(), 2);
        let mut replicas: Vec<u32> = written.iter().map(|p| p.replica).collect();
        replicas.sort();
        assert_eq!(replicas, vec![0, 1]);
        assert_ne!(written[0].node, written[1].node);
        for placement in &written {
            assert_eq!(placement.container, path("web"));
            let node = placement.node_id().expect("placed on a node");
            assert!(members.contains(&node));
            assert_eq!(placement.fencing, 1);
            assert_eq!(placement.written_by, *own.as_bytes());
            assert!(!placement.sticky);
        }
    }

    #[test]
    fn a_non_owner_writes_nothing() {
        let (members, own) = members();
        let other = *members.iter().find(|m| **m != own).unwrap();

        let written = plan(
            &snapshot(2),
            &[],
            &all_alive,
            &capacity(&members),
            &members,
            other,
            true,
        );

        assert_eq!(written, Vec::new());
    }

    #[test]
    fn a_placement_on_a_removed_node_is_replaced_with_a_higher_fencing_token() {
        let (members, own) = members();
        let removed = iroh::SecretKey::generate().public();
        let fine = *members.iter().find(|m| **m != own).unwrap();
        let placements = vec![placed(0, removed, 4, own), placed(1, fine, 2, own)];

        let written = plan(
            &snapshot(2),
            &placements,
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
        );

        assert_eq!(written.len(), 1, "{written:?}");
        assert_eq!(written[0].replica, 0);
        assert_eq!(written[0].fencing, 5);
        let node = written[0].node_id().unwrap();
        assert!(members.contains(&node) && node != fine);
    }

    #[test]
    fn scaling_down_unplaces_the_extra_replicas() {
        let (members, own) = members();
        let placements = vec![
            placed(0, members[0], 1, own),
            placed(1, members[1], 3, own),
            placed(2, members[2], 1, own),
        ];

        let mut written = plan(
            &snapshot(1),
            &placements,
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
        );
        written.sort_by_key(|p| p.replica);

        assert_eq!(written.len(), 2, "{written:?}");
        assert_eq!(
            (written[0].replica, written[0].node, written[0].fencing),
            (1, None, 4)
        );
        assert_eq!(
            (written[1].replica, written[1].node, written[1].fencing),
            (2, None, 2)
        );
    }

    #[test]
    fn without_a_majority_the_owner_writes_nothing() {
        let (members, own) = members();

        let written = plan(
            &snapshot(2),
            &[],
            &all_alive,
            &capacity(&members),
            &members,
            own,
            false,
        );

        assert_eq!(written, Vec::new());
    }

    #[test]
    fn a_replica_on_a_suspect_node_stays() {
        let (members, own) = members();
        let suspect = *members.iter().find(|m| **m != own).unwrap();
        let placements = vec![placed(0, suspect, 1, own)];

        let written = plan(
            &snapshot(1),
            &placements,
            &|node| {
                if node == suspect {
                    Liveness::Suspect
                } else {
                    Liveness::Alive
                }
            },
            &capacity(&members),
            &members,
            own,
            true,
        );

        assert_eq!(written, Vec::new());
    }
}
