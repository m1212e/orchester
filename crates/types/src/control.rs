use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

/// A single node's record in the node registry document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeRegistryEntry {
    pub node_id: [u8; 32],
    pub capabilities: Vec<String>,
    /// Direct addresses the node reported for itself, so other nodes can
    /// sync with it without address lookup.
    pub addrs: Vec<SocketAddr>,
}

/// A request from the CLI to the daemon on the same machine, sent over the
/// daemon's control socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlRequest {
    /// Asks for the node's id and iroh port.
    NodeInfo,
    /// Removes another node from the cluster, with a removal signed by the
    /// root key.
    RemoveNode { removal: Vec<u8> },
    /// Asks for the members of the cluster.
    Nodes,
}

/// The daemon's answer to a [`ControlRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlResponse {
    NodeInfo {
        node_id: [u8; 32],
        iroh_port: u16,
        cluster_id: Option<[u8; 16]>,
    },
    NodeRemoved {
        node_id: [u8; 32],
    },
    Error {
        message: String,
    },
    Nodes {
        nodes: Vec<NodeRegistryEntry>,
    },
}
