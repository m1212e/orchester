//! Who owns a container (§13 rule 1): the node with the highest rendezvous
//! hash of `(container path, node id)` among the alive members it sees.

use iroh::PublicKey;
use types::ContainerPath;

/// The owner of `container` among the `alive` nodes, if there is one.
#[allow(dead_code)] // D8.4's owner loop asks it.
pub(crate) fn owner(container: &ContainerPath, alive: &[PublicKey]) -> Option<PublicKey> {
    rendezvous_order(container.to_string().as_bytes(), alive)
        .first()
        .copied()
}

/// `nodes` ordered by `blake3(key ‖ node id)`, highest first. Equal nodes
/// keep one place each; the order does not depend on the order of `nodes`.
#[allow(dead_code)] // D8.3 and D14 use it.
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
    use std::collections::BTreeMap;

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
}
