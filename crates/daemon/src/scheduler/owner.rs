//! Who owns a container (§13 rule 1): the node with the highest rendezvous
//! hash of `(container path, node id)` among the alive members it sees.

use iroh::PublicKey;
use state::Snapshot;
use std::collections::{BTreeMap, BTreeSet};
use types::{Container, ContainerPath, ContainerSpec, Liveness, NodeState, Pin};

use super::score::{Candidate, choose};
use crate::health::Capacity;
use crate::net::ports::{NodePort, taken_by};
use crate::placement::{FENCING_STEP, Placement};
use crate::volumes::Homes;

/// The placements this node must write as the owner of containers (D8.4).
/// Pure; `placements` are the resolved ones.
///
/// Nothing without a majority (§13 rule 2). For every container this node
/// owns, each replica below `replicas` whose placement is missing, unplaced
/// or on a node that is no member or `Dead` gets a node chosen by
/// `score::choose`; a placement on a `Suspect` member stays, and so does a
/// sticky one (`Pin::Auto`, Q11) on a `Dead` member: it waits for its node
/// (D9.4). Replicas above `replicas`, and those of containers no longer
/// deployed, are unplaced. Each rewrite raises the fencing token.
///
/// A container pinned to a node (the operator's pin, else the one in
/// `compose.rhai`, D8.7) only goes to the one member the pin names, by
/// `names` or id prefix, and stays there while it is a member; a pin that
/// names no member or several leaves its replicas unplaced.
///
/// Owners never choose a cordoned or draining node (`node_states`, D8.8;
/// a missing node is `Active`). A replica on a draining node is moved, but
/// only one per container in each plan (the loop spaces those moves 10 s
/// apart), and it stays while no other node can take it.
///
/// A replica that keeps data on its node (`keeps_data`) is sticky and does
/// not leave a draining node. It starts only where its data is (`homes`);
/// while that node takes nothing, or a pin names another one, it stays
/// unplaced rather than start without its data.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan(
    snapshot: &Snapshot,
    placements: &[Placement],
    liveness: &dyn Fn(PublicKey) -> Liveness,
    capacity: &BTreeMap<PublicKey, Capacity>,
    members: &[PublicKey],
    own_id: PublicKey,
    sees_majority: bool,
    names: &BTreeMap<PublicKey, String>,
    node_states: &BTreeMap<PublicKey, NodeState>,
    homes: &Homes,
) -> Vec<Placement> {
    if !sees_majority {
        return Vec::new();
    }
    let alive: Vec<PublicKey> = members
        .iter()
        .copied()
        .filter(|node| liveness(*node) == Liveness::Alive)
        .collect();
    let state_of = |node: PublicKey| node_states.get(&node).copied().unwrap_or_default();
    // The nodes that take new replicas.
    let open: Vec<PublicKey> = alive
        .iter()
        .copied()
        .filter(|node| state_of(*node) == NodeState::Active)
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
    let mut ports = PortsInUse::new(snapshot, placements);
    for container in containers {
        let path = container.path();
        deployed.insert(path.clone());
        if !owns(&path) {
            continue;
        }
        let existing = resolved.get(&path).cloned().unwrap_or_default();
        let replicas = container.spec.replicas;
        let pin = effective_pin(snapshot, container);
        let keeps_data = container.spec.keeps_data();
        let sticky = pin.as_ref() == Some(&Pin::Auto) || keeps_data;
        let pinned_to = match pin.as_ref().map(|pin| resolve_pin(pin, members, names)) {
            None => None,
            Some(Ok(node)) => node,
            // The pin names no member, or several: nothing runs anywhere.
            Some(Err(_)) => {
                for replica in 0..replicas {
                    match existing.get(&replica) {
                        Some(previous) if previous.node.is_none() => {}
                        Some(previous) => written.push(unplace(previous)),
                        None => written.push(Placement {
                            container: path.clone(),
                            replica,
                            node: None,
                            fencing: FENCING_STEP,
                            sticky,
                            written_by: *own_id.as_bytes(),
                        }),
                    }
                }
                unplace_extra(&existing, replicas, &unplace, &mut written);
                continue;
            }
        };

        // The placements that stay where they are, and the one replica
        // that leaves a draining node in this plan.
        let mut kept: BTreeMap<u32, PublicKey> = BTreeMap::new();
        let mut leaving: Option<u32> = None;
        for replica in 0..replicas {
            let Some(node) = existing.get(&replica).and_then(|p| p.node_id()) else {
                continue;
            };
            let home = homes.of(&path, replica, &container.spec, Some(node));
            let stays = match pinned_to {
                // It runs with its data here; a pin does not take it away.
                _ if home == Some(node) => members.contains(&node),
                // Pinned: on its node while that is a member, whatever its
                // liveness, since it cannot go anywhere else.
                Some(pinned) => node == pinned && members.contains(&node),
                None => members.contains(&node) && (liveness(node) != Liveness::Dead || sticky),
            };
            // Two owners may have given one port of a node to two containers:
            // the first by name keeps it.
            let stays = stays && !ports.held_by_another(node, container, |other| other < &path);
            if stays && state_of(node) == NodeState::Draining && leaving.is_none() && !keeps_data {
                leaving = Some(replica);
            } else if stays {
                kept.insert(replica, node);
            }
        }
        for replica in 0..replicas {
            if kept.contains_key(&replica) {
                continue;
            }
            let previous = existing.get(&replica).copied();
            let homes = homes.all_of(&path, replica, &container.spec, None);
            let candidates: Vec<Candidate> = open
                .iter()
                .filter(|node| pinned_to.is_none_or(|pinned| **node == pinned))
                .filter(|node| homes.as_ref().is_none_or(|homes| homes.contains(*node)))
                .filter(|node| !ports.held_by_another(**node, container, |_| true))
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
                    ports.hold(node, container);
                    written.push(Placement {
                        container: path.clone(),
                        replica,
                        node: Some(*node.as_bytes()),
                        fencing,
                        sticky,
                        written_by: *own_id.as_bytes(),
                    });
                }
                // Nowhere to go from a draining node: it stays there.
                None if leaving == Some(replica) => {
                    if let Some(node) = previous.and_then(Placement::node_id) {
                        kept.insert(replica, node);
                    }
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
        unplace_extra(&existing, replicas, &unplace, &mut written);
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

/// [`plan`] while the `restarting` nodes update their orchester-os (D19.8):
/// as if they were draining, except that a sticky replica stays with its
/// data, since its node comes back in a moment.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_around_restarts(
    snapshot: &Snapshot,
    placements: &[Placement],
    liveness: &dyn Fn(PublicKey) -> Liveness,
    capacity: &BTreeMap<PublicKey, Capacity>,
    members: &[PublicKey],
    own_id: PublicKey,
    sees_majority: bool,
    names: &BTreeMap<PublicKey, String>,
    node_states: &BTreeMap<PublicKey, NodeState>,
    homes: &Homes,
    restarting: &BTreeSet<PublicKey>,
) -> Vec<Placement> {
    let mut closed = node_states.clone();
    closed.extend(restarting.iter().map(|node| (*node, NodeState::Draining)));
    let mut written = plan(
        snapshot,
        placements,
        liveness,
        capacity,
        members,
        own_id,
        sees_majority,
        names,
        &closed,
        homes,
    );
    let only_restarts = |node: PublicKey| {
        restarting.contains(&node) && node_states.get(&node) != Some(&NodeState::Draining)
    };
    written.retain(|new| {
        let old = placements
            .iter()
            .find(|old| old.container == new.container && old.replica == new.replica);
        let leaves_for_restart = old.and_then(Placement::node_id).is_some_and(only_restarts);
        !(new.sticky && new.node.is_some() && leaves_for_restart)
    });
    written
}

/// Which containers have which ports of which nodes.
struct PortsInUse(BTreeMap<(PublicKey, NodePort), BTreeSet<ContainerPath>>);

impl PortsInUse {
    fn new(snapshot: &Snapshot, placements: &[Placement]) -> Self {
        let containers: BTreeMap<ContainerPath, &Container> = snapshot
            .deployments
            .values()
            .flat_map(|deployment| &deployment.containers)
            .filter(|container| !container.spec.ports.is_empty())
            .map(|container| (container.path(), container))
            .collect();
        let mut ports = Self(BTreeMap::new());
        for placement in placements {
            if let Some(container) = containers.get(&placement.container)
                && let Some(node) = placement.node_id()
                && placement.replica < container.spec.replicas
            {
                ports.hold(node, container);
            }
        }
        ports
    }

    fn hold(&mut self, node: PublicKey, container: &Container) {
        for port in taken_by(&container.spec.ports) {
            self.0
                .entry((node, port))
                .or_default()
                .insert(container.path());
        }
    }

    /// Whether another container that `counts` has a port of `node` that
    /// `container` needs.
    fn held_by_another(
        &self,
        node: PublicKey,
        container: &Container,
        counts: impl Fn(&ContainerPath) -> bool,
    ) -> bool {
        let path = container.path();
        taken_by(&container.spec.ports).any(|port| {
            self.0
                .get(&(node, port))
                .is_some_and(|holders| holders.iter().any(|other| *other != path && counts(other)))
        })
    }
}

/// The asleep members to wake for the containers in `unplaced` (D14.5):
/// the one a container's pin names, if it is asleep; for one without a
/// pin, the asleep member first in its rendezvous order that takes
/// containers (not enough awake capacity).
pub(crate) fn to_wake(
    snapshot: &Snapshot,
    unplaced: &std::collections::BTreeSet<ContainerPath>,
    members: &[PublicKey],
    names: &BTreeMap<PublicKey, String>,
    asleep: &[PublicKey],
    node_states: &BTreeMap<PublicKey, NodeState>,
    homes: &Homes,
) -> std::collections::BTreeSet<PublicKey> {
    let mut wake = std::collections::BTreeSet::new();
    let containers = snapshot
        .deployments
        .values()
        .flat_map(|deployment| deployment.containers.iter());
    for container in containers {
        let path = container.path();
        if !unplaced.contains(&path) {
            continue;
        }
        match effective_pin(snapshot, container)
            .as_ref()
            .map(|pin| resolve_pin(pin, members, names))
        {
            Some(Ok(Some(pinned))) => {
                if asleep.contains(&pinned) {
                    wake.insert(pinned);
                }
            }
            Some(Err(_)) => {}
            Some(Ok(None)) | None
                if container.spec.keeps_data()
                    || (0..container.spec.replicas).any(|replica| {
                        let homes = homes.all_of(&path, replica, &container.spec, None);
                        homes.is_some()
                    }) =>
            {
                // One of the nodes with the data of each replica.
                wake.extend(
                    (0..container.spec.replicas)
                        .filter_map(|replica| homes.all_of(&path, replica, &container.spec, None))
                        .filter_map(|nodes| nodes.into_iter().find(|node| asleep.contains(node))),
                );
            }
            Some(Ok(None)) | None => {
                let open: Vec<PublicKey> = asleep
                    .iter()
                    .copied()
                    .filter(|node| {
                        node_states.get(node).copied().unwrap_or_default() == NodeState::Active
                    })
                    .collect();
                if let Some(first) = rendezvous_order(path.to_string().as_bytes(), &open).first() {
                    wake.insert(*first);
                }
            }
        }
    }
    wake
}

/// Unplaces the placed replicas at or above `replicas`.
fn unplace_extra(
    existing: &BTreeMap<u32, &Placement>,
    replicas: u32,
    unplace: &dyn Fn(&Placement) -> Placement,
    written: &mut Vec<Placement>,
) {
    for (_, placement) in existing.range(replicas..) {
        if placement.node.is_some() {
            written.push(unplace(placement));
        }
    }
}

/// The pin that counts for a container: the operator's (`pin set`), else
/// the one in `compose.rhai` (D8.7).
pub(crate) fn effective_pin(snapshot: &Snapshot, container: &Container) -> Option<Pin> {
    match snapshot.pins.get(&container.path()) {
        Some(info) if info.pin.is_some() => info.pin.clone(),
        _ => container.spec.pin.clone(),
    }
}

/// The member a pin names: `Ok(None)` for `Pin::Auto`, which names none.
/// `Pin::Node` matches by the names the members report, `Pin::NodeId` by
/// a prefix of at least 8 hex characters of the id. The error says the pin
/// matches no member or several.
pub(crate) fn resolve_pin(
    pin: &Pin,
    members: &[PublicKey],
    names: &BTreeMap<PublicKey, String>,
) -> Result<Option<PublicKey>, String> {
    let (label, matching): (&str, Vec<PublicKey>) = match pin {
        Pin::Auto => return Ok(None),
        Pin::Node(name) => (
            name,
            members
                .iter()
                .copied()
                .filter(|member| names.get(member) == Some(name))
                .collect(),
        ),
        Pin::NodeId(prefix) => (
            prefix,
            if state::is_id_prefix(prefix) {
                members
                    .iter()
                    .copied()
                    .filter(|member| member.to_string().starts_with(prefix.as_str()))
                    .collect()
            } else {
                Vec::new()
            },
        ),
    };
    let mut matching = matching;
    matching.sort();
    matching.dedup();
    match matching.as_slice() {
        [node] => Ok(Some(*node)),
        [] => Err(format!("pin {label} matches no node")),
        _ => Err(format!("pin {label} matches several nodes")),
    }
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
    use types::ContainerSpec;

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
            replicas,
            ..ContainerSpec::new("nginx")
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
            &BTreeMap::new(),
            &BTreeMap::new(),
            &Homes::default(),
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
            &BTreeMap::new(),
            &BTreeMap::new(),
            &Homes::default(),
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
            &BTreeMap::new(),
            &BTreeMap::new(),
            &Homes::default(),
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
            &BTreeMap::new(),
            &BTreeMap::new(),
            &Homes::default(),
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
            &BTreeMap::new(),
            &BTreeMap::new(),
            &Homes::default(),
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
            &BTreeMap::new(),
            &BTreeMap::new(),
            &Homes::default(),
        );

        assert_eq!(written, Vec::new());
    }

    /// `liveness` with `dead` as the only `Dead` member.
    fn dead_one(dead: PublicKey) -> impl Fn(PublicKey) -> Liveness {
        move |node| {
            if node == dead {
                Liveness::Dead
            } else {
                Liveness::Alive
            }
        }
    }

    #[test]
    fn a_replica_on_a_dead_node_moves() {
        let (members, own) = members();
        let dead = *members.iter().find(|m| **m != own).unwrap();
        let placements = vec![placed(0, dead, 3, own)];

        let written = plan(
            &snapshot(1),
            &placements,
            &dead_one(dead),
            &capacity(&members),
            &members,
            own,
            true,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &Homes::default(),
        );

        assert_eq!(written.len(), 1, "{written:?}");
        assert_eq!(written[0].replica, 0);
        assert!(written[0].fencing > 3, "{written:?}");
        let node = written[0].node_id().expect("placed on a node");
        assert!(members.contains(&node) && node != dead, "{written:?}");
    }

    #[test]
    fn a_sticky_replica_waits_for_its_node() {
        let (members, own) = members();
        let dead = *members.iter().find(|m| **m != own).unwrap();
        let mut snapshot = snapshot(1);
        snapshot.deployments.values_mut().next().unwrap().containers[0]
            .spec
            .pin = Some(Pin::Auto);
        let placements = vec![Placement {
            sticky: true,
            ..placed(0, dead, 3, own)
        }];

        let written = plan(
            &snapshot,
            &placements,
            &dead_one(dead),
            &capacity(&members),
            &members,
            own,
            true,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &Homes::default(),
        );

        assert_eq!(written, Vec::new());
    }

    /// Its volume was static and is replicated now, or its pin was cleared.
    #[test]
    fn a_replica_that_was_sticky_once_leaves_a_dead_node() {
        let (members, own) = members();
        let dead = *members.iter().find(|m| **m != own).unwrap();
        let placements = vec![Placement {
            sticky: true,
            ..placed(0, dead, 3, own)
        }];

        let written = plan(
            &snapshot(1),
            &placements,
            &dead_one(dead),
            &capacity(&members),
            &members,
            own,
            true,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &Homes::default(),
        );

        assert_eq!(written.len(), 1);
        assert_ne!(written[0].node_id(), Some(dead));
        assert!(!written[0].sticky);
    }

    #[test]
    fn containers_with_the_same_host_port_run_on_different_nodes() {
        let (members, _) = members();
        let mut snapshot = snapshot(1);
        let deployment = snapshot.deployments.values_mut().next().unwrap();
        deployment.containers[0].spec.ports = vec![types::Port {
            container: 80,
            host: Some(80),
            expose: false,
            protocol: Default::default(),
        }];
        let mut other = deployment.containers[0].clone();
        other.name = "api".to_owned();
        deployment.containers.push(other);
        let plan_all = |placements: &[Placement]| -> Vec<Placement> {
            members
                .iter()
                .flat_map(|own| {
                    plan(
                        &snapshot,
                        placements,
                        &all_alive,
                        &capacity(&members),
                        &members,
                        *own,
                        true,
                        &BTreeMap::new(),
                        &BTreeMap::new(),
                        &Homes::default(),
                    )
                })
                .collect()
        };

        // Both ended up on one node: `web` leaves, whoever owns it.
        let api = Placement {
            container: path("api"),
            ..placed(0, members[0], 1, members[0])
        };
        let written = plan_all(&[api.clone(), placed(0, members[0], 1, members[0])]);
        assert_eq!(written.len(), 1, "{written:?}");
        assert_eq!(written[0].container, path("web"));
        assert_ne!(written[0].node_id().unwrap(), members[0]);
        // Apart they stay.
        assert_eq!(plan_all(&[api, placed(0, members[1], 1, members[0])]), []);
    }

    #[test]
    fn a_replica_with_a_volume_starts_only_where_its_data_is() {
        let (members, own) = members();
        let home = *members.iter().find(|m| **m != own).unwrap();
        let mut snapshot = snapshot(1);
        snapshot.deployments.values_mut().next().unwrap().containers[0]
            .spec
            .volumes = vec![types::VolumeSpec {
            name: "data".to_owned(),
            mount: "/data".to_owned(),
            mode: Default::default(),
            replicas: None,
            host_path: None,
            size_gb: None,
            read_only: false,
        }];
        let homes = Homes::new(
            &BTreeMap::from([(
                home,
                crate::volumes::NodeVolumes {
                    node_id: *home.as_bytes(),
                    volumes: vec![crate::volumes::HeldVolume {
                        container: path("web"),
                        replica: 0,
                        name: "data".to_owned(),
                        modified_ms: 1,
                    }],
                },
            )]),
            &BTreeMap::new(),
        );
        let plan_with = |placements: &[Placement], state: NodeState, home_dead: bool| {
            plan(
                &snapshot,
                placements,
                &|node| {
                    if home_dead && node == home {
                        Liveness::Dead
                    } else {
                        Liveness::Alive
                    }
                },
                &capacity(&members),
                &members,
                own,
                true,
                &BTreeMap::new(),
                &BTreeMap::from([(home, state)]),
                &homes,
            )
        };

        // Deployed again, it goes back to its data, or waits for it.
        let written = plan_with(&[], NodeState::Active, false);
        assert_eq!(written[0].node_id(), Some(home));
        assert!(written[0].sticky);
        let written = plan_with(&[], NodeState::Active, true);
        assert_eq!(written[0].node, None, "{written:?}");

        // Neither a drain nor the node's death takes it away.
        let there = [placed(0, home, 1, own)];
        assert_eq!(plan_with(&there, NodeState::Draining, false), []);
        assert_eq!(plan_with(&there, NodeState::Active, true), []);
    }

    /// The owner of `my-app/web` among three members named `node-0`,
    /// `node-1` and `node-2`, and the snapshot with `web` pinned by `pin`.
    fn pinned(
        pin: Pin,
    ) -> (
        Vec<PublicKey>,
        PublicKey,
        BTreeMap<PublicKey, String>,
        Snapshot,
    ) {
        let (members, own) = members();
        let names = members
            .iter()
            .enumerate()
            .map(|(i, member)| (*member, format!("node-{i}")))
            .collect();
        let mut snapshot = snapshot(1);
        snapshot.pins.insert(
            path("web"),
            state::PinInfo {
                version: OpHash([2; 32]),
                seq: 1,
                pin: Some(pin),
            },
        );
        (members, own, names, snapshot)
    }

    #[test]
    fn a_pinned_replica_goes_only_to_its_node() {
        let (members, own, names, snapshot) = pinned(Pin::Node("node-1".to_owned()));
        let elsewhere = placed(0, members[0], 3, own);

        // However much more room the other nodes have.
        let mut room = capacity(&members);
        room.get_mut(&members[1]).unwrap().free_memory_mb = 1;
        let fresh = plan(
            &snapshot,
            &[],
            &all_alive,
            &room,
            &members,
            own,
            true,
            &names,
            &BTreeMap::new(),
            &Homes::default(),
        );
        assert_eq!(fresh.len(), 1, "{fresh:?}");
        assert_eq!(fresh[0].node_id(), Some(members[1]));

        let moved = plan(
            &snapshot,
            &[elsewhere],
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
            &names,
            &BTreeMap::new(),
            &Homes::default(),
        );
        assert_eq!(moved.len(), 1, "{moved:?}");
        assert_eq!(moved[0].node_id(), Some(members[1]));
        assert_eq!(moved[0].fencing, 4);

        let stays = plan(
            &snapshot,
            &[placed(0, members[1], 4, own)],
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
            &names,
            &BTreeMap::new(),
            &Homes::default(),
        );
        assert_eq!(stays, Vec::new());

        // By id prefix, the operator's pin wins over compose.rhai's.
        let mut by_id = snapshot.clone();
        by_id.pins.get_mut(&path("web")).unwrap().pin =
            Some(Pin::NodeId(members[2].to_string()[..8].to_owned()));
        by_id.deployments.values_mut().next().unwrap().containers[0]
            .spec
            .pin = Some(Pin::Node("node-1".to_owned()));
        let written = plan(
            &by_id,
            &[],
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
            &names,
            &BTreeMap::new(),
            &Homes::default(),
        );
        assert_eq!(written.len(), 1, "{written:?}");
        assert_eq!(written[0].node_id(), Some(members[2]));
    }

    #[test]
    fn an_ambiguous_name_leaves_the_replica_unplaced() {
        let (members, own, mut names, snapshot) = pinned(Pin::Node("node-1".to_owned()));
        names.insert(members[2], "node-1".to_owned());

        let fresh = plan(
            &snapshot,
            &[],
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
            &names,
            &BTreeMap::new(),
            &Homes::default(),
        );
        assert_eq!(fresh.len(), 1, "{fresh:?}");
        assert_eq!((fresh[0].node, fresh[0].fencing), (None, 1));

        let running = plan(
            &snapshot,
            &[placed(0, members[1], 2, own)],
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
            &names,
            &BTreeMap::new(),
            &Homes::default(),
        );
        assert_eq!(running.len(), 1, "{running:?}");
        assert_eq!((running[0].node, running[0].fencing), (None, 3));

        assert_eq!(
            resolve_pin(&Pin::Node("node-1".to_owned()), &members, &names),
            Err("pin node-1 matches several nodes".to_owned())
        );
        assert_eq!(
            resolve_pin(&Pin::Node("node-9".to_owned()), &members, &names),
            Err("pin node-9 matches no node".to_owned())
        );
    }

    #[test]
    fn a_draining_node_is_emptied_and_a_cordoned_one_keeps_its_replicas() {
        let members = nodes(5);
        let own = owner(&path("web"), &members).unwrap();
        let [a, b, c, d, e] = members[..] else {
            unreachable!()
        };
        let states = BTreeMap::from([
            (a, NodeState::Draining),
            (b, NodeState::Draining),
            (c, NodeState::Cordoned),
        ]);
        let placements = vec![
            placed(0, a, 1, own),
            placed(1, b, 1, own),
            placed(2, c, 1, own),
        ];

        let written = plan(
            &snapshot(3),
            &placements,
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
            &BTreeMap::new(),
            &states,
            &Homes::default(),
        );

        // One replica per container leaves a draining node at a time; the
        // cordoned node keeps its replica.
        assert_eq!(written.len(), 1, "{written:?}");
        assert!(written[0].replica < 2, "{written:?}");
        assert_eq!(written[0].fencing, 2);
        let to = written[0].node_id().unwrap();
        assert!(to == d || to == e, "moved to a closed node");

        // Once the first has moved, the second follows.
        let mut after = placements.clone();
        after[written[0].replica as usize] = written[0].clone();
        let next = plan(
            &snapshot(3),
            &after,
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
            &BTreeMap::new(),
            &states,
            &Homes::default(),
        );
        assert_eq!(next.len(), 1, "{next:?}");
        assert_ne!(next[0].replica, written[0].replica);
        let next_to = next[0].node_id().unwrap();
        assert!((next_to == d || next_to == e) && next_to != to, "{next:?}");

        // New replicas only go to active nodes.
        let fresh = plan(
            &snapshot(2),
            &[],
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
            &BTreeMap::new(),
            &states,
            &Homes::default(),
        );
        let mut chosen: Vec<PublicKey> = fresh.iter().filter_map(Placement::node_id).collect();
        chosen.sort();
        let mut open = vec![d, e];
        open.sort();
        assert_eq!(chosen, open);
    }

    #[test]
    fn a_node_draining_for_an_update_keeps_no_movable_replica() {
        let members = nodes(3);
        let own = owner(&path("web"), &members).unwrap();
        let updating = members[0];
        let mut existing = vec![placed(0, updating, 1, own)];
        let moved = |snapshot: &Snapshot, existing: &[Placement]| {
            plan_around_restarts(
                snapshot,
                existing,
                &all_alive,
                &capacity(&members),
                &members,
                own,
                true,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &Homes::default(),
                &BTreeSet::from([updating]),
            )
        };

        let written = moved(&snapshot(1), &existing);
        assert_eq!(written.len(), 1, "{written:?}");
        assert_ne!(written[0].node_id(), Some(updating));

        // One with its data on the node waits for it.
        existing[0].sticky = true;
        let mut with_data = snapshot(1);
        with_data
            .deployments
            .values_mut()
            .next()
            .unwrap()
            .containers[0]
            .spec
            .pin = Some(Pin::Auto);
        assert!(moved(&with_data, &existing).is_empty());
    }

    #[test]
    fn a_replica_on_a_draining_node_stays_while_no_node_can_take_it() {
        let (members, own) = members();
        let states: BTreeMap<PublicKey, NodeState> = members
            .iter()
            .map(|member| (*member, NodeState::Draining))
            .collect();

        let written = plan(
            &snapshot(1),
            &[placed(0, members[0], 1, own)],
            &all_alive,
            &capacity(&members),
            &members,
            own,
            true,
            &BTreeMap::new(),
            &states,
            &Homes::default(),
        );

        assert_eq!(written, Vec::new());
    }
}
