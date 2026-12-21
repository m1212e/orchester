//! What the daemon's parts share about this node (Part III "The daemon's
//! shared handle"). Later phases add fields here instead of parameters.

use crate::cluster_state::ClusterState;
use crate::node_registry::NodeRegistry;

#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub(crate) registry: NodeRegistry,
    pub(crate) state: ClusterState,
    /// The members' addresses the endpoint dials them by (D2.1).
    pub(crate) lookup: iroh::address_lookup::MemoryLookup,
    /// The node's gossip topics (D2.3).
    pub(crate) topics: crate::gossip::Topics,
    /// The members' liveness, from their heartbeats (D9.1).
    #[allow(dead_code)] // Read from D9.2 on.
    pub(crate) health: crate::health::SharedTracker,
}
