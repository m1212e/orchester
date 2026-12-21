use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

use crate::{DeploymentInfo, KeyEntry, Liveness, ObjectKey, OperationStatus};

/// A single node's record in the node registry document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeRegistryEntry {
    pub node_id: [u8; 32],
    pub capabilities: Vec<String>,
    /// Direct addresses the node reported for itself, so other nodes can
    /// sync with it without address lookup.
    pub addrs: Vec<SocketAddr>,
}

/// A member as `orchester nodes` shows it (D9.3): its report, the
/// hostname it reports in `names/<id>`, and its liveness as the answering
/// node sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeStatusEntry {
    pub entry: NodeRegistryEntry,
    pub name: Option<String>,
    pub liveness: Liveness,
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
    /// Stores a signed operation (a postcard `state::SignedOperation`) in the
    /// state document.
    SubmitOperation { operation: Vec<u8> },
    /// Asks what became of an operation.
    OperationStatus { hash: [u8; 32] },
    /// Asks for the current version of an object.
    ObjectVersion { object: ObjectKey },
    /// Asks for the live deployments.
    Deployments,
    /// Asks for the delegated keys (D4.3).
    Keys,
    /// Asks for the applied operations signed with the token of the
    /// delegated key `name` (D4.4).
    KeptOperations { name: String },
    /// Stores a root key rotation (a postcard `RootRotation`) and follows it
    /// (D4.6).
    RotateRoot { rotation: Vec<u8> },
    /// Asks for the applied operations signed by the current root key
    /// (D4.7), answered with `KeptOperations`.
    RootSignedOperations,
    /// Asks for the sequence of the last root rotation followed (D4.7).
    RootSequence,
    /// Asks for the members with their names and liveness (D9.3).
    NodeStatus,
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
    OperationSubmitted {
        hash: [u8; 32],
    },
    OperationStatus {
        status: OperationStatus,
    },
    /// `seq` 0 for an object that never existed; `live` false for a missing
    /// or deleted one.
    ObjectVersion {
        seq: u64,
        live: bool,
    },
    Deployments {
        deployments: Vec<DeploymentInfo>,
    },
    Keys {
        keys: Vec<KeyEntry>,
    },
    KeptOperations {
        hashes: Vec<[u8; 32]>,
    },
    RootRotated {
        sequence: u64,
    },
    RootSequence {
        last: u64,
    },
    NodeStatus {
        nodes: Vec<NodeStatusEntry>,
    },
}
