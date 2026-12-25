//! What the daemon's parts share about this node (Part III "The daemon's
//! shared handle"). Later phases add fields here instead of parameters.

use crate::cluster_state::ClusterState;
use crate::node_registry::NodeRegistry;
use std::sync::Arc;
use types::ContainerRuntime;

#[derive(Clone)]
pub(crate) struct Node {
    pub(crate) registry: NodeRegistry,
    pub(crate) state: ClusterState,
    /// The members' addresses the endpoint dials them by (D2.1).
    pub(crate) lookup: iroh::address_lookup::MemoryLookup,
    /// The node's gossip topics (D2.3).
    pub(crate) topics: crate::gossip::Topics,
    /// The members' liveness, from their heartbeats (D9.1).
    pub(crate) health: crate::health::SharedTracker,
    /// Runs this node's containers (D7.4).
    pub(crate) runtime: Arc<dyn ContainerRuntime>,
    /// The placements in the registry (D8.2).
    pub(crate) placements: crate::placement::PlacementStore,
    /// What the replicas this node runs take (D8.5).
    pub(crate) usage: crate::health::SharedUsage,
    /// The overlay /24 this node owns, once it owns one (D6.1).
    pub(crate) subnet: tokio::sync::watch::Receiver<Option<[u8; 3]>>,
    /// The subnets the members own (D6.1).
    pub(crate) subnets:
        tokio::sync::watch::Receiver<std::collections::BTreeMap<iroh::PublicKey, [u8; 3]>>,
    /// The helper's network requests; `None` runs without a network (D6.2).
    pub(crate) net_host: Option<Arc<dyn crate::net::host::NetHost>>,
    /// The isolation and egress rules of this node's containers (D6.5).
    pub(crate) firewall: Option<Arc<crate::net::firewall::Firewall>>,
    /// The node's overlay address while `orch0` has it (D6.2).
    pub(crate) tun: tokio::sync::watch::Receiver<Option<std::net::Ipv4Addr>>,
    /// The cluster's IPv6 /48 (D6.9).
    pub(crate) v6_prefix: std::net::Ipv6Addr,
    /// The path each peer's subnet is routed over (D6.6).
    pub(crate) net_paths: crate::net::wireguard::NetPaths,
    /// Which peers the iroh path reaches through a relay (D6.7).
    pub(crate) net_relay: crate::net::path::RelayStates,
    /// The iroh path, once it runs (D6.3).
    pub(crate) forwarder: Arc<std::sync::OnceLock<crate::net::forward::Forwarder>>,
    /// The replicated volumes, once they are open (§15).
    pub(crate) volumes: crate::replication::VolumeProtocol,
    /// The generations of the cluster secrets key this node holds (D10.2).
    pub(crate) secrets: crate::secrets::SecretsKeys,
    /// The replicas this node runs with an address, for DNS (D11.1).
    pub(crate) own_records: crate::dns::OwnRecords,
    /// Every member's replicas by name (D11.1).
    pub(crate) zone: crate::dns::SharedZone,
    /// The node's blob store: registry content and upgrade binaries (D12.2).
    pub(crate) blobs: iroh_blobs::api::Store,
    /// Where `AddBlob` takes files from (D12.2).
    pub(crate) incoming: std::path::PathBuf,
    /// `<data dir>/upgrade-attempt` (D12.4).
    pub(crate) upgrade_attempt: std::path::PathBuf,
    /// The node's endpoint, to download upgrade binaries (D12.3).
    pub(crate) endpoint: iroh::Endpoint,
    /// Suspends this machine (D14.1).
    pub(crate) power: Arc<dyn types::PowerControl>,
    /// Why this node is about to sleep, for the log (D14.2).
    pub(crate) sleep_reason: crate::power::SleepReason,
    /// Whether an admin asked this node to reset itself (D19.10).
    pub(crate) reset: crate::reset::PendingReset,
    /// Whether this machine is asleep, from `PrepareForSleep` (D14.2). A
    /// sleeping machine runs nothing; with the fake power control the
    /// daemon goes on, and must not plan meanwhile.
    pub(crate) asleep: Arc<std::sync::atomic::AtomicBool>,
    /// The node's own work in progress, which keeps it awake (D14.4).
    pub(crate) own_work: crate::power::idle::OwnWork,
    /// `[power] wake_hook` of the node's own config (D14.3).
    pub(crate) wake_hook: Option<String>,
    /// When this node last sent a wake to each node (D14.5).
    pub(crate) wakes: crate::power::wake::Wakes,
    /// The cluster this node is a member of.
    pub(crate) cluster_id: crate::cluster_id::ClusterId,
    /// Wakes other machines (D14.1).
    pub(crate) waker: Arc<dyn types::Waker>,
}

impl std::fmt::Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Node")
            .field("registry", &self.registry)
            .field("state", &self.state)
            .field("lookup", &self.lookup)
            .field("topics", &self.topics)
            .field("health", &self.health)
            .field("placements", &self.placements)
            .field("usage", &self.usage)
            .field("subnet", &*self.subnet.borrow())
            .field("net_host", &self.net_host)
            .field("tun", &*self.tun.borrow())
            .finish_non_exhaustive()
    }
}

impl Node {
    /// Whether this node sees a majority of the members alive (D9.2), which
    /// it needs before it places or reschedules anything (§13).
    pub(crate) async fn sees_majority(&self) -> anyhow::Result<bool> {
        let members = crate::health::member_ids(&self.registry).await?;
        Ok(self
            .health
            .lock()
            .expect("tracker lock is not poisoned")
            .sees_majority(&members))
    }

    /// What this node can take on now, its running replicas counted
    /// (D9.1, D8.5).
    pub(crate) fn own_capacity(&self) -> crate::health::Capacity {
        crate::health::capacity_with(*self.usage.lock().expect("usage lock is not poisoned"))
    }
}
