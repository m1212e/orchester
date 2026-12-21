//! What the fold produces.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use types::{Container, ContainerPath, NodeState, Pin, SpacePath};

use crate::OpHash;

/// Cluster state as folded from a set of signed operations.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub deployments: BTreeMap<SpacePath, Deployment>,
    pub deleted_deployments: BTreeMap<SpacePath, Tombstone>,
    /// What became of every operation in the set.
    pub outcomes: BTreeMap<OpHash, Outcome>,
    /// How many operations of the set retention drops (D3.7).
    pub pruned: usize,
    /// The delegated keys, by name (D4.2).
    pub keys: BTreeMap<String, KeyInfo>,
    /// Every token revocation id a valid `RevokeKey` names (D4.4): new
    /// actions outside the state document (D4.8) check against them.
    pub revoked_ids: BTreeSet<Vec<u8>>,
    /// The operators' pins, by container (D8.7); a cleared one keeps its
    /// `seq` with `pin: None`.
    pub pins: BTreeMap<ContainerPath, PinInfo>,
    /// The nodes an operator cordoned, drained or set active again, by
    /// node id (D8.8); a node not in it is `Active`.
    pub node_states: BTreeMap<[u8; 32], NodeStateInfo>,
}

/// A node's state as its newest `SetNodeState` left it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeStateInfo {
    /// The operation that last changed it.
    pub version: OpHash,
    pub seq: u64,
    pub state: NodeState,
}

/// A container's operator pin as its newest `SetPin` or `ClearPin` left it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PinInfo {
    /// The operation that last changed it.
    pub version: OpHash,
    pub seq: u64,
    /// `None` once cleared.
    pub pin: Option<Pin>,
}

/// A delegated key as its newest `RegisterKey` records it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyInfo {
    /// The operation that last changed it.
    pub version: OpHash,
    pub seq: u64,
    /// OpenSSH public key.
    pub key: String,
    pub rights: Vec<String>,
    /// Empty means all spaces.
    pub spaces: Vec<SpacePath>,
    /// Unix milliseconds.
    pub expires_at: Option<u64>,
    pub revocation_id: Vec<u8>,
    pub revoked: bool,
}

/// A live deployment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Deployment {
    /// The operation that last changed it.
    pub version: OpHash,
    pub seq: u64,
    /// The `seq` of the `Deploy` that set its containers.
    pub deploy_seq: u64,
    pub containers: Vec<Container>,
    /// Redeploys since that deploy.
    pub restarts: u32,
}

/// A deleted object: it keeps its `seq`, so the next change continues the
/// count.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tombstone {
    pub seq: u64,
    pub version: OpHash,
}

/// What became of one operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Applied,
    /// Another operation set this `seq` of the object first.
    Conflict {
        current: Option<OpHash>,
    },
    Invalid {
        reason: String,
    },
}
