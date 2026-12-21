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
    pub(crate) health: crate::health::SharedTracker,
}

impl Node {
    /// Whether this node sees a majority of the members alive (D9.2), which
    /// it needs before it places or reschedules anything (§13).
    #[allow(dead_code)] // D8's owners ask it.
    pub(crate) async fn sees_majority(&self) -> anyhow::Result<bool> {
        let members = crate::health::member_ids(&self.registry).await?;
        Ok(self
            .health
            .lock()
            .expect("tracker lock is not poisoned")
            .sees_majority(&members))
    }
}
