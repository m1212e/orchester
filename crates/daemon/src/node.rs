//! What the daemon's parts share about this node (Part III "The daemon's
//! shared handle"). Later phases add fields here instead of parameters.

use crate::cluster_state::ClusterState;
use crate::node_registry::NodeRegistry;

// The control socket uses it from D3.4 on.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub(crate) registry: NodeRegistry,
    pub(crate) state: ClusterState,
}
