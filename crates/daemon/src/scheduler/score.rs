//! Where an owner puts a replica (§13 "Scoring", D8.3): hard constraints
//! first, then fixed weights over free CPU, free memory and the number of
//! containers.

use iroh::PublicKey;
use types::{ContainerPath, ContainerSpec};

/// A node an owner may place a replica on, with what it reports.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Candidate {
    pub node: PublicKey,
    pub free_memory_mb: u64,
    pub free_cpu_millicores: u32,
    pub containers: u32,
    pub hosts_replica_of_same_container: bool,
}

/// The node to place a replica of `container` on, or `None` if no
/// candidate may take it.
pub(crate) fn choose(
    container: &ContainerPath,
    spec: &ContainerSpec,
    candidates: &[Candidate],
) -> Option<PublicKey> {
    let memory_mb = spec
        .resources
        .as_ref()
        .and_then(|resources| resources.memory_mb);
    let roomy: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| memory_mb.is_none_or(|needed| c.free_memory_mb >= needed))
        .collect();
    let mut allowed: Vec<&Candidate> = roomy
        .iter()
        .copied()
        .filter(|c| !c.hosts_replica_of_same_container)
        .collect();
    if allowed.is_empty() && spec.share_node {
        allowed = roomy;
    }
    let best = allowed.iter().map(|c| score(c)).max_by(f64::total_cmp)?;
    let tied: Vec<PublicKey> = allowed
        .iter()
        .filter(|c| score(c) == best)
        .map(|c| c.node)
        .collect();
    super::owner::rendezvous_order(container.to_string().as_bytes(), &tied)
        .first()
        .copied()
}

/// `free CPU / 1000 + free memory / 1024 − containers / 10`.
fn score(candidate: &Candidate) -> f64 {
    f64::from(candidate.free_cpu_millicores) / 1000.0 + candidate.free_memory_mb as f64 / 1024.0
        - f64::from(candidate.containers) / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use types::ResourceHints;

    fn container() -> ContainerPath {
        ContainerPath::new("my-app".parse().unwrap(), "web")
    }

    fn spec(memory_mb: Option<u64>) -> ContainerSpec {
        ContainerSpec {
            replicas: 2,
            resources: memory_mb.map(|memory_mb| ResourceHints {
                memory_mb: Some(memory_mb),
                cpu_millicores: None,
            }),
            ..ContainerSpec::new("nginx")
        }
    }

    fn candidate(free_memory_mb: u64, free_cpu_millicores: u32, containers: u32) -> Candidate {
        Candidate {
            node: iroh::SecretKey::generate().public(),
            free_memory_mb,
            free_cpu_millicores,
            containers,
            hosts_replica_of_same_container: false,
        }
    }

    #[test]
    fn prefers_the_node_with_more_free_resources() {
        let small = candidate(1024, 1000, 0);
        let big = candidate(8192, 4000, 0);
        let busy = candidate(8192, 4000, 200);

        let chosen = choose(
            &container(),
            &spec(None),
            &[small.clone(), busy.clone(), big.clone()],
        );

        assert_eq!(chosen, Some(big.node));
        assert_eq!(
            choose(&container(), &spec(None), &[small.clone(), busy]),
            Some(small.node)
        );
    }

    #[test]
    fn never_places_two_replicas_on_one_node() {
        let mut hosting = candidate(8192, 4000, 1);
        hosting.hosts_replica_of_same_container = true;
        let other = candidate(512, 500, 3);

        assert_eq!(
            choose(&container(), &spec(None), &[hosting.clone(), other.clone()]),
            Some(other.node)
        );
        assert_eq!(choose(&container(), &spec(None), &[hosting]), None);
    }

    #[test]
    fn replicas_share_a_node_only_if_they_may_and_have_to() {
        let mut hosting = candidate(8192, 4000, 1);
        hosting.hosts_replica_of_same_container = true;
        let other = candidate(512, 500, 3);
        let sharing = ContainerSpec {
            share_node: true,
            ..spec(None)
        };

        assert_eq!(
            choose(&container(), &sharing, &[hosting.clone(), other.clone()]),
            Some(other.node)
        );
        assert_eq!(
            choose(&container(), &sharing, std::slice::from_ref(&hosting)),
            Some(hosting.node)
        );
    }

    #[test]
    fn skips_nodes_without_enough_memory() {
        let roomy_cpu = candidate(256, 16000, 0);
        let enough = candidate(1024, 500, 0);

        assert_eq!(
            choose(
                &container(),
                &spec(Some(1024)),
                &[roomy_cpu.clone(), enough.clone()]
            ),
            Some(enough.node)
        );
        assert_eq!(
            choose(&container(), &spec(Some(2048)), &[roomy_cpu, enough]),
            None
        );
    }

    #[test]
    fn ties_are_broken_deterministically() {
        let candidates: Vec<Candidate> = (0..4).map(|_| candidate(2048, 2000, 1)).collect();
        let nodes: Vec<PublicKey> = candidates.iter().map(|c| c.node).collect();
        let first =
            crate::scheduler::owner::rendezvous_order(container().to_string().as_bytes(), &nodes)
                [0];

        let mut reversed = candidates.clone();
        reversed.reverse();

        assert_eq!(choose(&container(), &spec(None), &candidates), Some(first));
        assert_eq!(choose(&container(), &spec(None), &reversed), Some(first));
    }
}
