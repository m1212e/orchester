//! Which nodes should have copies of a volume, and what the nodes report
//! about them. Pure.

use iroh::PublicKey;
use serde::{Deserialize, Serialize};
use state::Snapshot;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use types::{ContainerPath, VolumeMode};
use volume::{NodeId, VolumeId, VolumeState};

use crate::node_registry::NodeReport;

/// How long a node with a copy may be dead before another one gets a copy
/// in its place.
pub(super) const REPLACE_AFTER: Duration = Duration::from_secs(5 * 60);

/// What a node knows about replicated volumes, under `copies/<id>`
/// (postcard).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CopyReport {
    pub(crate) node_id: [u8; 32],
    pub(crate) volumes: Vec<CopyState>,
}

impl NodeReport for CopyReport {
    const PREFIX: &'static [u8] = b"copies/";

    fn node_id(&self) -> [u8; 32] {
        self.node_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CopyState {
    pub(crate) container: ContainerPath,
    pub(crate) replica: u32,
    pub(crate) name: String,
    /// Whether the node has a copy, in sync or not.
    pub(crate) has_copy: bool,
    pub(crate) state: VolumeState,
    /// Whether the node serves the volume now.
    pub(crate) attached: bool,
    /// The nodes whose copies are being filled, and how many percent are
    /// done.
    pub(crate) filling: Vec<(NodeId, Option<u8>)>,
}

/// The latest that is known about each replicated volume, and whether it is
/// attached.
#[derive(Debug, Clone, Default)]
pub(crate) struct Attached(BTreeMap<(ContainerPath, u32, String), CopyState>);

impl Attached {
    pub(crate) fn new(reports: &BTreeMap<PublicKey, CopyReport>) -> Self {
        let mut latest: BTreeMap<_, CopyState> = BTreeMap::new();
        for state in reports.values().flat_map(|report| &report.volumes) {
            let key = (state.container.clone(), state.replica, state.name.clone());
            let rank = |s: &CopyState| (s.state.version, s.attached);
            if latest
                .get(&key)
                .is_none_or(|known| rank(known) < rank(state))
            {
                latest.insert(key, state.clone());
            }
        }
        Self(latest)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &CopyState> {
        self.0.values()
    }

    /// Whether the volume was ever attached and not deleted since.
    pub(crate) fn exists(&self, container: &ContainerPath, replica: u32, name: &str) -> bool {
        self.0
            .contains_key(&(container.clone(), replica, name.to_owned()))
    }

    /// The nodes that have all data of the volume. `None`: it did not get
    /// its first data yet.
    pub(crate) fn in_sync(
        &self,
        container: &ContainerPath,
        replica: u32,
        name: &str,
    ) -> Option<BTreeSet<PublicKey>> {
        let key = (container.clone(), replica, name.to_owned());
        let state = &self.0.get(&key)?.state;
        state.formatted.then(|| {
            state
                .in_sync
                .iter()
                .filter_map(|node| PublicKey::from_bytes(node).ok())
                .collect()
        })
    }
}

/// The nodes that report a copy of the volume, in sync or not.
pub(super) fn holding(
    reports: &BTreeMap<PublicKey, CopyReport>,
    volume: &VolumeId,
) -> BTreeSet<PublicKey> {
    let holds = |report: &CopyReport| {
        report.volumes.iter().any(|copy| {
            copy.has_copy && super::volume_id(&copy.container, copy.replica, &copy.name) == *volume
        })
    };
    reports
        .iter()
        .filter(|(_, report)| holds(report))
        .map(|(node, _)| *node)
        .collect()
}

/// How many copies the deployment asks for. `None` if there is none any
/// more: the copies stay as they are.
pub(super) fn copies_wanted(snapshot: &Snapshot, volume: &VolumeId) -> Option<usize> {
    let (container, _, name) = super::parts(volume)?;
    snapshot
        .deployments
        .values()
        .flat_map(|deployment| &deployment.containers)
        .find(|live| live.path() == container)?
        .spec
        .volumes
        .iter()
        .find(|spec| spec.name == name && spec.mode == VolumeMode::Dynamic)
        .map(|spec| spec.copies() as usize)
}

pub(super) struct Situation<'a> {
    pub(super) volume: &'a VolumeId,
    /// The node that serves the volume. It always has a copy.
    pub(super) own: PublicKey,
    pub(super) members: &'a [PublicKey],
    pub(super) takes_new: &'a dyn Fn(PublicKey) -> bool,
    /// Dead for so long that another node takes its place.
    pub(super) given_up: &'a dyn Fn(PublicKey) -> bool,
    /// Being drained: its copy goes elsewhere if there is a place.
    pub(super) leaves: &'a dyn Fn(PublicKey) -> bool,
    pub(super) in_sync: &'a BTreeSet<NodeId>,
    /// Where copies should be so far.
    pub(super) before: &'a BTreeSet<NodeId>,
    pub(super) holding: &'a BTreeSet<PublicKey>,
    pub(super) count: Option<usize>,
}

/// The nodes that should have a copy: those in sync, then those that were
/// chosen before, then those that have an old copy, which is quicker to
/// bring up to date, then any others. The order among equals differs from
/// volume to volume, so that the copies spread.
pub(super) fn choose(now: &Situation<'_>) -> BTreeSet<NodeId> {
    let rank = |node: &PublicKey| {
        let id = node.as_bytes();
        let class = if *node == now.own {
            0
        } else if now.in_sync.contains(id) {
            1
        } else if now.before.contains(id) {
            2
        } else if now.holding.contains(node) {
            3
        } else {
            4
        };
        let mut hash = blake3::Hasher::new();
        hash.update(now.volume.0.as_bytes()).update(id);
        (class, *hash.finalize().as_bytes())
    };
    let mut nodes: Vec<PublicKey> = now
        .members
        .iter()
        .copied()
        .filter(|node| {
            let had = now.in_sync.contains(node.as_bytes()) || now.before.contains(node.as_bytes());
            *node == now.own || (had && !(now.given_up)(*node)) || (now.takes_new)(*node)
        })
        .collect();
    nodes.sort_by_cached_key(rank);
    let count = now.count.unwrap_or_else(|| {
        let had = now.before.union(now.in_sync).count();
        had.max(1)
    });
    let (leaving, staying): (Vec<_>, Vec<_>) = nodes
        .into_iter()
        .partition(|node| *node != now.own && (now.leaves)(*node));
    let mut chosen: BTreeSet<NodeId> = staying
        .iter()
        .take(count.max(1))
        .map(|node| *node.as_bytes())
        .collect();
    // Those that leave keep their copy until the others have all data.
    if !chosen.is_subset(now.in_sync) {
        let leaving = leaving.iter().map(|node| *node.as_bytes());
        chosen.extend(leaving.filter(|node| now.in_sync.contains(node)));
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(n: u8) -> PublicKey {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    fn ids(nodes: &[u8]) -> BTreeSet<NodeId> {
        nodes.iter().map(|n| *node(*n).as_bytes()).collect()
    }

    #[test]
    fn copies_stay_where_they_are_and_replace_only_what_is_long_gone() {
        let members: Vec<PublicKey> = (1..=5).map(node).collect();
        let volume = VolumeId("a/db/0/data".into());
        let alive = |dead: &[u8]| {
            let dead: Vec<PublicKey> = dead.iter().map(|n| node(*n)).collect();
            move |node: PublicKey| !dead.contains(&node)
        };
        let choose_with =
            |in_sync: &[u8], before: &[u8], dead: &[u8], gone: &[u8], holding: &[u8]| {
                let gone: Vec<PublicKey> = gone.iter().map(|n| node(*n)).collect();
                choose(&Situation {
                    volume: &volume,
                    own: node(1),
                    members: &members,
                    takes_new: &alive(dead),
                    given_up: &|node| gone.contains(&node),
                    leaves: &|_| false,
                    in_sync: &ids(in_sync),
                    before: &ids(before),
                    holding: &holding.iter().map(|n| node(*n)).collect(),
                    count: Some(3),
                })
            };

        let drained = |in_sync: &[u8]| {
            choose(&Situation {
                volume: &volume,
                own: node(1),
                members: &members[..4],
                takes_new: &|candidate| candidate != node(2),
                given_up: &|_| false,
                leaves: &|candidate| candidate == node(2),
                in_sync: &ids(in_sync),
                before: &ids(&[1, 2, 3]),
                holding: &BTreeSet::new(),
                count: Some(3),
            })
        };
        assert_eq!(drained(&[1, 2, 3]), ids(&[1, 2, 3, 4]));
        assert_eq!(drained(&[1, 2, 3, 4]), ids(&[1, 3, 4]));

        let first = choose_with(&[], &[], &[], &[], &[]);
        assert_eq!(first.len(), 3);
        assert!(first.contains(node(1).as_bytes()));
        assert_eq!(choose_with(&[1, 4, 5], &[], &[], &[], &[]), ids(&[1, 4, 5]));
        // Dead for a moment, and out of sync since.
        assert_eq!(
            choose_with(&[1, 4], &[1, 4, 5], &[5], &[], &[]),
            ids(&[1, 4, 5])
        );
        // Dead for long: one with an old copy takes its place.
        assert_eq!(
            choose_with(&[1, 4], &[1, 4, 5], &[5], &[5], &[3]),
            ids(&[1, 3, 4])
        );
    }

    #[test]
    fn the_latest_report_says_which_nodes_have_all_data() {
        let report = |reporter: u8, version: u64, in_sync: &[u8]| {
            let volume = CopyState {
                container: "a/db".parse().unwrap(),
                replica: 0,
                name: "data".into(),
                has_copy: true,
                state: VolumeState {
                    version,
                    in_sync: ids(in_sync),
                    formatted: true,
                    ..VolumeState::default()
                },
                attached: false,
                filling: Vec::new(),
            };
            let report = CopyReport {
                node_id: *node(reporter).as_bytes(),
                volumes: vec![volume],
            };
            (node(reporter), report)
        };
        let reports = BTreeMap::from([report(1, 4, &[1, 2, 3]), report(2, 7, &[2, 3])]);
        let latest = Attached::new(&reports);
        let db = "a/db".parse().unwrap();
        assert_eq!(
            latest.in_sync(&db, 0, "data"),
            Some(BTreeSet::from([node(2), node(3)]))
        );
        assert_eq!(latest.in_sync(&db, 1, "data"), None);
    }
}
