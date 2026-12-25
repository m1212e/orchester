//! Where the data of volumes lies. Each node reports the volumes it holds
//! in `volumes/<id>`; a replica that keeps data starts on the node that has
//! it, also after an undeploy.

use iroh::PublicKey;
use state::Snapshot;
use std::collections::BTreeMap;
use types::{ContainerId, ContainerPath, ContainerSpec, VolumeEntry};

use crate::node::Node;
use crate::node_registry::NodeReport;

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

/// Which nodes hold data of a replica: for each of its volumes, the node,
/// the volume's name and when it had last changed.
#[derive(Debug, Clone, Default)]
pub(crate) struct Homes(BTreeMap<(ContainerPath, u32), Vec<Holder>>);

type Holder = (PublicKey, String, u64);

impl Homes {
    pub(crate) fn new(reports: &BTreeMap<PublicKey, NodeVolumes>) -> Self {
        let mut homes: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (node, report) in reports {
            for volume in &report.volumes {
                homes
                    .entry((volume.container.clone(), volume.replica))
                    .or_default()
                    .push((*node, volume.name.clone(), volume.modified_ms));
            }
        }
        Self(homes)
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
        let holders = || {
            self.0
                .get(&(container.clone(), replica))
                .into_iter()
                .flatten()
                .filter(|(_, name, _)| {
                    spec.volumes
                        .iter()
                        .any(|volume| volume.host_path.is_none() && volume.name == *name)
                })
        };
        placed
            .filter(|placed| holders().any(|(node, _, _)| node == placed))
            .or_else(|| {
                holders()
                    .max_by_key(|(node, _, modified_ms)| (*modified_ms, *node))
                    .map(|(node, _, _)| *node)
            })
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

/// The live container a volume belongs to, if a deployment uses it.
fn in_use(snapshot: &Snapshot, container: &ContainerPath, replica: u32, name: &str) -> bool {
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
                    .any(|volume| volume.host_path.is_none() && volume.name == name)
        })
}

/// What `orchester volumes list` shows, sorted. Pure.
pub(crate) fn entries(
    snapshot: &Snapshot,
    reports: &BTreeMap<PublicKey, NodeVolumes>,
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
                in_use: in_use(snapshot, &volume.container, volume.replica, &volume.name),
            })
        })
        .collect();
    entries.sort_by(|a, b| {
        (&a.container, a.replica, &a.name, a.node).cmp(&(&b.container, b.replica, &b.name, b.node))
    });
    entries
}

/// Deletes the data of a volume this node holds, unless a deployment uses
/// it.
pub(crate) async fn remove(
    node: &Node,
    container: &ContainerPath,
    replica: u32,
    name: &str,
) -> anyhow::Result<()> {
    // Data on a node the replica is not on is a leftover, used or not.
    let placed_here = node.placements.all().await?.iter().any(|placement| {
        placement.container == *container
            && placement.replica == replica
            && placement.node_id() == node.registry.own_id().ok()
    });
    let sole = Homes::new(&node.registry.reports().await?)
        .0
        .get(&(container.clone(), replica))
        .is_none_or(|holders| holders.iter().filter(|(_, held, _)| held == name).count() <= 1);
    if in_use(&node.state.snapshot(), container, replica, name) && (placed_here || sole) {
        anyhow::bail!(
            "{container} uses the volume {name}. Undeploy it or take the volume out of its compose.rhai first."
        );
    }
    let id = ContainerId::of(&container.space, &container.name, replica);
    node.runtime.delete_volume(&id, name).await?;
    report(node).await
}

#[cfg(test)]
mod tests {
    use super::*;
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
                read_only: false,
            }],
            ..ContainerSpec::new("postgres:17")
        }
    }

    #[test]
    fn a_replica_belongs_where_its_data_is() {
        let db = "my-app/db".parse().unwrap();
        let homes = Homes::new(&BTreeMap::from([
            holds(node(1), &[("data", 0, 10)]),
            holds(node(2), &[("data", 0, 20), ("data", 1, 5), ("old", 2, 5)]),
        ]));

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
}
