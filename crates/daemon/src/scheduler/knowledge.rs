//! Whether this node knows enough to plan. An owner that takes "not here
//! yet" for "does not exist" places a replica a second time, and one with
//! data then starts without it.

use state::Snapshot;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};
use types::ContainerPath;

use crate::node_registry::NodeRegistry;
use crate::placement::{FENCING_STEP, Placement};

/// How long an owner waits at most for what it knows to be missing. What is
/// not here then may be lost with the node that had it.
const PATIENCE: Duration = Duration::from_secs(30);
/// How often it asks the members for a sync meanwhile.
const ASK_EVERY: Duration = Duration::from_secs(5);
/// A node this new to the majority may own what another one just placed.
const NEW_FOR: Duration = Duration::from_secs(10);
/// How long a node is new to the majority enough to take others for dead
/// that it only could not hear: as long as it takes to notice a death.
const DEATHS_TAKE: Duration = Duration::from_secs(22);
/// How long such a node lets the news of that placement travel.
const NEWS_TAKE: Duration = Duration::from_secs(3);

/// What the planner must not touch now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Held {
    everything: bool,
    /// The containers with a volume.
    with_data: bool,
    containers: BTreeSet<ContainerPath>,
}

#[derive(Debug, Default)]
pub(crate) struct Knowledge {
    /// Since when this node sees a majority.
    majority_since: Option<Instant>,
    asked: Option<Instant>,
    /// Since when it knows what the majority knew then.
    settled_since: Option<Instant>,
    /// Since when the content of these entries is missing.
    missing: BTreeMap<Vec<u8>, Instant>,
    /// Since when these replicas have no placement.
    unplaced: BTreeMap<(ContainerPath, u32), Instant>,
}

impl Knowledge {
    /// Whether this node has synced the registry since it sees a majority:
    /// before, it may have missed what the others decided. Asks for a sync
    /// while it has not. `alone`: there is no other member.
    pub(crate) async fn settled(
        &mut self,
        registry: &NodeRegistry,
        sees_majority: bool,
        alone: bool,
    ) -> anyhow::Result<bool> {
        let now = Instant::now();
        let settled = self.settles(sees_majority, alone, registry.last_sync(), now);
        if sees_majority
            && !settled
            && self
                .asked
                .is_none_or(|at| now.duration_since(at) >= ASK_EVERY)
        {
            self.asked = Some(now);
            registry.start_sync(registry.own_id()?).await?;
        }
        Ok(settled)
    }

    /// Whether this node has seen the majority for long enough to know who
    /// is dead. One that was cut off took all others for dead, and hears of
    /// them one by one.
    pub(crate) fn knows_the_dead(&self) -> bool {
        self.knows_the_dead_at(Instant::now())
    }

    fn knows_the_dead_at(&self, now: Instant) -> bool {
        self.majority_since
            .is_some_and(|since| now.saturating_duration_since(since) >= DEATHS_TAKE)
    }

    fn settles(
        &mut self,
        sees_majority: bool,
        alone: bool,
        synced: Option<Instant>,
        now: Instant,
    ) -> bool {
        if !sees_majority {
            self.majority_since = None;
            self.settled_since = None;
            self.asked = None;
            return false;
        }
        let since = *self.majority_since.get_or_insert(now);
        if self.settled_since.is_none()
            && (alone
                || synced.is_some_and(|synced| synced >= since)
                || now.duration_since(since) >= PATIENCE)
        {
            self.settled_since = Some(now);
        }
        self.settled_since.is_some()
    }

    /// What must stay as it is because entries about it are known here, but
    /// not what they say (`missing`, from `NodeRegistry::missing_for_plans`).
    pub(crate) fn held(&mut self, missing: Vec<Vec<u8>>) -> Held {
        self.held_at(missing, Instant::now())
    }

    fn held_at(&mut self, missing: Vec<Vec<u8>>, now: Instant) -> Held {
        let before = std::mem::take(&mut self.missing);
        let mut held = Held::default();
        for key in missing {
            let since = before.get(&key).copied().unwrap_or(now);
            if now.duration_since(since) < PATIENCE {
                if let Some((container, _)) = crate::placement::parse_key(&key) {
                    held.containers.insert(container);
                } else if NodeRegistry::is_about_members(&key) {
                    held.everything = true;
                } else {
                    held.with_data = true;
                }
            }
            self.missing.insert(key, since);
        }
        held
    }

    /// Takes from `written` what this node should not write yet.
    pub(crate) fn withhold(
        &mut self,
        written: &mut Vec<Placement>,
        held: &Held,
        snapshot: &Snapshot,
    ) {
        self.withhold_at(written, held, snapshot, Instant::now());
    }

    fn withhold_at(
        &mut self,
        written: &mut Vec<Placement>,
        held: &Held,
        snapshot: &Snapshot,
        now: Instant,
    ) {
        let new_here = self
            .settled_since
            .is_none_or(|since| now.duration_since(since) < NEW_FOR);
        let before = std::mem::take(&mut self.unplaced);
        let has_data = |path: &ContainerPath| {
            snapshot
                .deployments
                .values()
                .flat_map(|deployment| &deployment.containers)
                .any(|container| container.path() == *path && !container.spec.volumes.is_empty())
        };
        written.retain(|placement| {
            let path = &placement.container;
            if placement.fencing == FENCING_STEP {
                // No placement of it is known here.
                let replica = (path.clone(), placement.replica);
                let since = before.get(&replica).copied().unwrap_or(now);
                self.unplaced.insert(replica, since);
                if new_here && now.duration_since(since) < NEWS_TAKE {
                    return false;
                }
            }
            !(held.everything || held.containers.contains(path) || held.with_data && has_data(path))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signed::tests::root_key;
    use crate::test_support::test_node;
    use state::{Deployment, OpHash};
    use types::{Container, ContainerSpec, VolumeSpec};

    fn path(name: &str) -> ContainerPath {
        ContainerPath::new("my-app".parse().unwrap(), name)
    }

    fn placement(name: &str, fencing: u64) -> Placement {
        Placement {
            container: path(name),
            replica: 0,
            node: Some([1; 32]),
            fencing,
            sticky: false,
            written_by: [1; 32],
        }
    }

    /// `web`, and `db` with a volume.
    fn snapshot() -> Snapshot {
        let container = |name: &str, volumes| Container {
            space: "my-app".parse().unwrap(),
            name: name.to_owned(),
            spec: ContainerSpec {
                volumes,
                ..ContainerSpec::new("nginx")
            },
        };
        let data = VolumeSpec {
            name: "data".to_owned(),
            mount: "/data".to_owned(),
            mode: Default::default(),
            replicas: None,
            size_gb: None,
            host_path: None,
            read_only: false,
        };
        let mut snapshot = Snapshot::default();
        snapshot.deployments.insert(
            "my-app".parse().unwrap(),
            Deployment {
                version: OpHash([1; 32]),
                seq: 1,
                deploy_seq: 1,
                containers: vec![container("web", Vec::new()), container("db", vec![data])],
                restarts: 0,
            },
        );
        snapshot
    }

    /// Of a node that has seen the majority for long.
    fn settled(now: Instant) -> Knowledge {
        Knowledge {
            settled_since: now.checked_sub(NEW_FOR),
            ..Knowledge::default()
        }
    }

    fn written(knowledge: &mut Knowledge, held: &Held, fencing: u64, now: Instant) -> Vec<String> {
        let mut written = vec![placement("web", fencing), placement("db", fencing)];
        knowledge.withhold_at(&mut written, held, &snapshot(), now);
        written.into_iter().map(|p| p.container.name).collect()
    }

    #[test]
    fn a_node_that_sees_a_majority_again_syncs_before_it_plans() {
        let mut knowledge = Knowledge::default();
        let start = Instant::now();
        let later = start + Duration::from_secs(5);

        assert!(!knowledge.settles(false, false, Some(start), start));
        // That sync was before the others decided without this node.
        assert!(!knowledge.settles(true, false, Some(start), later));
        assert!(knowledge.settles(true, false, Some(later), later));
        assert!(!knowledge.settles(false, false, Some(later), later));
        assert!(!knowledge.settles(true, false, Some(later), later + ASK_EVERY));
    }

    #[test]
    fn a_node_that_was_cut_off_does_not_trust_the_deaths_it_saw() {
        let mut knowledge = Knowledge::default();
        let start = Instant::now();
        assert!(!knowledge.knows_the_dead_at(start));

        knowledge.settles(true, false, None, start);
        assert!(!knowledge.knows_the_dead_at(start + NEW_FOR));
        assert!(knowledge.knows_the_dead_at(start + DEATHS_TAKE));

        knowledge.settles(false, false, None, start + DEATHS_TAKE);
        assert!(!knowledge.knows_the_dead_at(start + DEATHS_TAKE));
    }

    #[test]
    fn a_node_that_can_not_sync_plans_in_the_end() {
        let mut knowledge = Knowledge::default();
        let start = Instant::now();

        assert!(!knowledge.settles(true, false, None, start));
        assert!(knowledge.settles(true, false, None, start + PATIENCE));
    }

    #[test]
    fn a_node_without_others_plans_at_once() {
        assert!(Knowledge::default().settles(true, true, None, Instant::now()));
    }

    #[test]
    fn a_replica_whose_placement_is_still_downloading_is_not_placed_again() {
        let now = Instant::now();
        let mut knowledge = settled(now);
        let missing = vec![crate::placement::key(&path("web"), 0)];

        let held = knowledge.held_at(missing.clone(), now);
        assert_eq!(written(&mut knowledge, &held, 1, now), ["db"]);

        // Its content may be lost with the node that wrote it.
        let late = now + PATIENCE;
        let held = knowledge.held_at(missing, late);
        assert_eq!(written(&mut knowledge, &held, 1, late), ["web", "db"]);
    }

    #[test]
    fn a_replica_with_data_stays_while_a_report_of_volumes_is_missing() {
        let now = Instant::now();
        let mut knowledge = settled(now);

        for key in [b"volumes/x".to_vec(), b"copies/x".to_vec()] {
            let held = knowledge.held_at(vec![key], now);
            assert_eq!(written(&mut knowledge, &held, 4, now), ["web"]);
        }
    }

    #[test]
    fn nothing_moves_while_a_member_may_be_unknown() {
        let now = Instant::now();
        let mut knowledge = settled(now);

        let held = knowledge.held_at(vec![b"members/x".to_vec()], now);

        assert_eq!(written(&mut knowledge, &held, 4, now), [""; 0]);
    }

    #[test]
    fn a_node_new_to_the_majority_waits_for_news_of_a_placement() {
        let now = Instant::now();
        let mut knowledge = Knowledge {
            settled_since: Some(now),
            ..Knowledge::default()
        };
        let nothing = Held::default();

        assert_eq!(written(&mut knowledge, &nothing, 1, now), [""; 0]);
        // One it knows moves at once.
        assert_eq!(written(&mut knowledge, &nothing, 2, now), ["web", "db"]);
        assert_eq!(written(&mut knowledge, &nothing, 1, now), [""; 0]);
        let later = now + NEWS_TAKE;
        assert_eq!(written(&mut knowledge, &nothing, 1, later), ["web", "db"]);
    }

    #[tokio::test]
    async fn an_entry_without_its_content_counts_as_missing() {
        let node = test_node().await;
        node.found(&root_key());
        let registry = node.registry().await;
        let author = node.docs.author_default().await.unwrap();
        let key = crate::placement::key(&path("web"), 0);
        assert!(registry.missing_for_plans().await.unwrap().is_empty());

        registry
            .doc()
            .set_hash(author, key.clone(), iroh_blobs::Hash::new(b"elsewhere"), 9)
            .await
            .unwrap();

        assert_eq!(registry.missing_for_plans().await.unwrap(), [key]);
    }
}
