//! Where the data of volumes lies. Each node reports the volumes it holds
//! in `volumes/<id>`; a replica that keeps data starts on the node that has
//! it, also after an undeploy.

use iroh::PublicKey;
use state::Snapshot;
use std::collections::{BTreeMap, BTreeSet};
use types::{ContainerId, ContainerPath, ContainerSpec, VolumeCopy, VolumeEntry, VolumeMode};

use crate::node::Node;
use crate::node_registry::{NodeRegistry, NodeReport};
use crate::replication::{Attached, CopyReport};

/// The volumes a node holds, under `volumes/<id>` (postcard).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct NodeVolumes {
    pub(crate) node_id: [u8; 32],
    pub(crate) volumes: Vec<HeldVolume>,
}

impl NodeReport for NodeVolumes {
    const PREFIX: &'static [u8] = b"volumes/";

    fn node_id(&self) -> [u8; 32] {
        self.node_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct HeldVolume {
    pub(crate) container: ContainerPath,
    pub(crate) replica: u32,
    pub(crate) name: String,
    /// When its directory had last changed, as of this report.
    pub(crate) modified_ms: u64,
}

impl HeldVolume {
    fn key(&self) -> (&ContainerPath, u32, &str) {
        (&self.container, self.replica, &self.name)
    }
}

/// Which nodes hold data of a replica.
#[derive(Debug, Clone, Default)]
pub(crate) struct Homes {
    /// For each of its volumes that lie on one node: the node, the volume's
    /// name and when it had last changed.
    held: BTreeMap<(ContainerPath, u32), Vec<Holder>>,
    replicated: Attached,
}

type Holder = (PublicKey, String, u64);

impl Homes {
    pub(crate) async fn read(registry: &NodeRegistry) -> anyhow::Result<Self> {
        Ok(Self::new(
            &registry.reports().await?,
            &registry.reports().await?,
        ))
    }

    pub(crate) fn new(
        reports: &BTreeMap<PublicKey, NodeVolumes>,
        copies: &BTreeMap<PublicKey, CopyReport>,
    ) -> Self {
        let mut homes: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (node, report) in reports {
            for volume in &report.volumes {
                homes
                    .entry((volume.container.clone(), volume.replica))
                    .or_default()
                    .push((*node, volume.name.clone(), volume.modified_ms));
            }
        }
        Self {
            held: homes,
            replicated: Attached::new(copies),
        }
    }

    /// The nodes that have all data the replica needs. `None`: any, as
    /// there is none yet.
    pub(crate) fn all_of(
        &self,
        container: &ContainerPath,
        replica: u32,
        spec: &ContainerSpec,
        placed: Option<PublicKey>,
    ) -> Option<BTreeSet<PublicKey>> {
        let mut all = self
            .of(container, replica, spec, placed)
            .map(|home| BTreeSet::from([home]));
        for volume in &spec.volumes {
            if volume.mode != VolumeMode::Dynamic {
                continue;
            }
            // One that was static before starts with the data of that time.
            let nodes = self
                .replicated
                .in_sync(container, replica, &volume.name)
                .or_else(|| {
                    let held = self.newest(container, replica, |name| name == volume.name)?;
                    Some(BTreeSet::from([held]))
                });
            all = match (all, nodes) {
                (Some(all), Some(nodes)) => Some(all.intersection(&nodes).copied().collect()),
                (all, nodes) => all.or(nodes),
            };
        }
        all
    }

    /// The node that holds the data the replica needs, if any: the one it
    /// is placed on (`placed`), else the one with the newest data.
    pub(crate) fn of(
        &self,
        container: &ContainerPath,
        replica: u32,
        spec: &ContainerSpec,
        placed: Option<PublicKey>,
    ) -> Option<PublicKey> {
        if !spec.keeps_data() {
            return None;
        }
        let has = |name: &str| {
            spec.volumes.iter().any(|volume| {
                volume.mode == VolumeMode::Static
                    && volume.host_path.is_none()
                    && volume.name == *name
            })
        };
        placed
            .filter(|placed| {
                self.holders(container, replica)
                    .any(|(node, name, _)| node == placed && has(name))
            })
            .or_else(|| self.newest(container, replica, has))
    }

    fn holders(&self, container: &ContainerPath, replica: u32) -> impl Iterator<Item = &Holder> {
        self.held
            .get(&(container.clone(), replica))
            .into_iter()
            .flatten()
    }

    fn newest(
        &self,
        container: &ContainerPath,
        replica: u32,
        counts: impl Fn(&str) -> bool,
    ) -> Option<PublicKey> {
        self.holders(container, replica)
            .filter(|(_, name, _)| counts(name))
            .max_by_key(|(node, _, modified_ms)| (*modified_ms, *node))
            .map(|(node, _, _)| *node)
    }
}

/// Reports the volumes this node holds, if they are not the ones it
/// reported last.
pub(crate) async fn report(node: &Node) -> anyhow::Result<()> {
    let own_id = node.registry.own_id()?;
    let mut volumes: Vec<HeldVolume> = node
        .runtime
        .list_volumes()
        .await?
        .into_iter()
        .filter_map(|volume| {
            let (space, name, replica) = volume.id.parts()?;
            Some(HeldVolume {
                container: ContainerPath::new(space, name),
                replica,
                name: volume.name,
                modified_ms: volume.modified_ms,
            })
        })
        .collect();
    volumes.sort_by(|a, b| a.key().cmp(&b.key()));
    let known = node.registry.reports::<NodeVolumes>().await?;
    let reported = known.get(&own_id).map_or(&[][..], |report| &report.volumes);
    // A change of their data alone is no news.
    if reported
        .iter()
        .map(HeldVolume::key)
        .eq(volumes.iter().map(HeldVolume::key))
    {
        return Ok(());
    }
    node.registry
        .report(&NodeVolumes {
            node_id: *own_id.as_bytes(),
            volumes,
        })
        .await
}

/// Refuses to start a replica without its data because a replicated volume
/// is to lie on one node from now on: its data would seem to be gone.
pub(crate) async fn check_modes(
    node: &Node,
    container: &ContainerPath,
    replica: u32,
    spec: &ContainerSpec,
) -> anyhow::Result<()> {
    if !spec.keeps_data() {
        return Ok(());
    }
    let copies = Attached::new(&node.registry.reports().await?);
    let hidden = spec.volumes.iter().find(|volume| {
        volume.mode == VolumeMode::Static
            && volume.host_path.is_none()
            && copies.in_sync(container, replica, &volume.name).is_some()
    });
    anyhow::ensure!(
        hidden.is_none(),
        "The volume {0} has replicated data, which VolumeMode::Static would leave behind. Keep VolumeMode::Dynamic, give the volume another name, or delete the data with `orchester volumes remove {container} {0}`",
        hidden.map_or("", |volume| &volume.name)
    );
    Ok(())
}

/// Whether a live deployment uses the volume.
fn in_use(
    snapshot: &Snapshot,
    container: &ContainerPath,
    replica: u32,
    name: &str,
    mode: VolumeMode,
) -> bool {
    snapshot
        .deployments
        .values()
        .flat_map(|deployment| &deployment.containers)
        .any(|live| {
            live.path() == *container
                && replica < live.spec.replicas
                && live
                    .spec
                    .volumes
                    .iter()
                    .any(|v| v.host_path.is_none() && v.name == name && v.mode == mode)
        })
}

/// What `orchester volumes list` shows, sorted. Pure.
pub(crate) fn entries(
    snapshot: &Snapshot,
    reports: &BTreeMap<PublicKey, NodeVolumes>,
    copies: &BTreeMap<PublicKey, CopyReport>,
    names: &BTreeMap<PublicKey, String>,
) -> Vec<VolumeEntry> {
    let mut entries: Vec<VolumeEntry> = reports
        .iter()
        .flat_map(|(node, report)| {
            report.volumes.iter().map(|volume| VolumeEntry {
                container: volume.container.clone(),
                replica: volume.replica,
                name: volume.name.clone(),
                node: *node.as_bytes(),
                node_name: names.get(node).cloned(),
                in_use: in_use(
                    snapshot,
                    &volume.container,
                    volume.replica,
                    &volume.name,
                    VolumeMode::Static,
                ),
                copy: None,
            })
        })
        .collect();
    for volume in Attached::new(copies).iter() {
        let entry = |node: &[u8; 32], copy: VolumeCopy| VolumeEntry {
            container: volume.container.clone(),
            replica: volume.replica,
            name: volume.name.clone(),
            node: *node,
            node_name: PublicKey::from_bytes(node)
                .ok()
                .and_then(|node| names.get(&node).cloned()),
            in_use: in_use(
                snapshot,
                &volume.container,
                volume.replica,
                &volume.name,
                VolumeMode::Dynamic,
            ),
            copy: Some(copy),
        };
        let serves = |node: &[u8; 32]| volume.state.primary == Some(*node);
        let in_sync = &volume.state.in_sync;
        entries.extend(in_sync.iter().map(|node| {
            entry(
                node,
                match serves(node) {
                    true => VolumeCopy::Serving,
                    false => VolumeCopy::InSync,
                },
            )
        }));
        entries.extend(
            volume
                .filling
                .iter()
                .filter(|(node, _)| !in_sync.contains(node))
                .map(|(node, percent)| entry(node, VolumeCopy::Behind { percent: *percent })),
        );
    }
    entries.sort_by(|a, b| {
        (&a.container, a.replica, &a.name, a.node).cmp(&(&b.container, b.replica, &b.name, b.node))
    });
    entries
}

/// Deletes the data of a volume this node holds, unless a deployment uses
/// it: first what was left here when the volume became a replicated one.
pub(crate) async fn remove(
    node: &Node,
    container: &ContainerPath,
    replica: u32,
    name: &str,
) -> anyhow::Result<()> {
    let copies = Attached::new(&node.registry.reports().await?);
    let id = ContainerId::of(&container.space, &container.name, replica);
    let mut held = node.runtime.list_volumes().await?.into_iter();
    let held_here = held.any(|volume| volume.id == id && volume.name == name);
    let replicated = in_use(
        &node.state.snapshot(),
        container,
        replica,
        name,
        VolumeMode::Dynamic,
    );
    anyhow::ensure!(
        !replicated || !held_here || copies.in_sync(container, replica, name).is_some(),
        "The data was not copied into the replicated volume yet; try again when {container} runs"
    );
    if copies.exists(container, replica, name) && !held_here {
        anyhow::ensure!(
            !replicated,
            "{container} uses the volume {name}. Undeploy it or take the volume out of its compose.rhai first."
        );
        let replication = node.volumes.get().ok_or_else(|| {
            anyhow::anyhow!("This node has not opened its replicated volumes yet; try again")
        })?;
        return replication
            .delete(&crate::replication::volume_id(container, replica, name))
            .await;
    }
    // Data on a node the replica is not on is a leftover, used or not.
    let placed_here = node.placements.all().await?.iter().any(|placement| {
        placement.container == *container
            && placement.replica == replica
            && placement.node_id() == node.registry.own_id().ok()
    });
    let sole = Homes::read(&node.registry)
        .await?
        .held
        .get(&(container.clone(), replica))
        .is_none_or(|holders| holders.iter().filter(|(_, held, _)| held == name).count() <= 1);
    let mode = VolumeMode::Static;
    if in_use(&node.state.snapshot(), container, replica, name, mode) && (placed_here || sole) {
        anyhow::bail!(
            "{container} uses the volume {name}. Undeploy it or take the volume out of its compose.rhai first."
        );
    }
    node.runtime.delete_volume(&id, name).await?;
    report(node).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replication::CopyState;
    use types::VolumeSpec;

    fn node(seed: u8) -> PublicKey {
        iroh::SecretKey::from_bytes(&[seed; 32]).public()
    }

    fn holds(node: PublicKey, volumes: &[(&str, u32, u64)]) -> (PublicKey, NodeVolumes) {
        let report = NodeVolumes {
            node_id: *node.as_bytes(),
            volumes: volumes
                .iter()
                .map(|(name, replica, modified_ms)| HeldVolume {
                    container: "my-app/db".parse().unwrap(),
                    replica: *replica,
                    name: (*name).to_owned(),
                    modified_ms: *modified_ms,
                })
                .collect(),
        };
        (node, report)
    }

    fn spec(volume: &str) -> ContainerSpec {
        ContainerSpec {
            volumes: vec![VolumeSpec {
                name: volume.to_owned(),
                mount: "/data".to_owned(),
                mode: Default::default(),
                replicas: None,
                host_path: None,
                size_gb: None,
                read_only: false,
            }],
            ..ContainerSpec::new("postgres:17")
        }
    }

    #[test]
    fn a_replica_belongs_where_its_data_is() {
        let db = "my-app/db".parse().unwrap();
        let homes = Homes::new(
            &BTreeMap::from([
                holds(node(1), &[("data", 0, 10)]),
                holds(node(2), &[("data", 0, 20), ("data", 1, 5), ("old", 2, 5)]),
            ]),
            &BTreeMap::new(),
        );

        // The newest data, unless the replica is placed with older data.
        assert_eq!(homes.of(&db, 0, &spec("data"), None), Some(node(2)));
        assert_eq!(
            homes.of(&db, 0, &spec("data"), Some(node(1))),
            Some(node(1))
        );
        assert_eq!(
            homes.of(&db, 1, &spec("data"), Some(node(3))),
            Some(node(2))
        );
        // Data of a volume the container does not have does not count.
        assert_eq!(homes.of(&db, 2, &spec("data"), None), None);
        assert_eq!(homes.of(&db, 0, &ContainerSpec::new("nginx"), None), None);
    }

    #[test]
    fn a_replica_with_a_replicated_volume_belongs_to_any_node_that_has_all_of_it() {
        let db: ContainerPath = "my-app/db".parse().unwrap();
        let copies = CopyReport {
            node_id: *node(1).as_bytes(),
            volumes: vec![CopyState {
                container: db.clone(),
                replica: 0,
                name: "data".to_owned(),
                has_copy: true,
                state: volume::VolumeState {
                    version: 3,
                    primary: Some(*node(1).as_bytes()),
                    in_sync: [1, 2].map(|n| *node(n).as_bytes()).into(),
                    formatted: true,
                    ..Default::default()
                },
                attached: true,
                filling: vec![(*node(3).as_bytes(), Some(40))],
            }],
        };
        let copies = BTreeMap::from([(node(1), copies)]);
        let held = BTreeMap::from([holds(node(3), &[("data", 0, 10), ("data", 1, 10)])]);
        let homes = Homes::new(&held, &copies);
        let mut spec = spec("data");
        spec.volumes[0].mode = VolumeMode::Dynamic;

        let both = BTreeSet::from([node(1), node(2)]);
        assert_eq!(homes.all_of(&db, 0, &spec, None), Some(both));
        // It was static so far: it starts with that data.
        assert_eq!(
            homes.all_of(&db, 1, &spec, None),
            Some(BTreeSet::from([node(3)]))
        );
        assert_eq!(homes.all_of(&db, 2, &spec, None), None);

        let names = BTreeMap::new();
        let entries = entries(&Snapshot::default(), &held, &copies, &names);
        let mut copies: Vec<_> = entries.iter().filter_map(|entry| entry.copy).collect();
        copies.sort_by_key(|copy| format!("{copy:?}"));
        assert_eq!(
            copies,
            [
                VolumeCopy::Behind { percent: Some(40) },
                VolumeCopy::InSync,
                VolumeCopy::Serving
            ]
        );
    }
}
