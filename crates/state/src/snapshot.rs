//! What the fold produces.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use types::{Container, ContainerPath, NodeState, ObjectKey, Pin, SecretPath, SpacePath};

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
    /// Every generation of the cluster secrets key (D10.1); none is ever
    /// dropped.
    pub secrets_keys: BTreeMap<u32, SecretsKeyInfo>,
    /// The secrets, encrypted (D10.1).
    pub secrets: BTreeMap<SecretPath, SecretInfo>,
    /// Deleted secrets keep their `seq`, so the next `SetSecret` continues
    /// the count.
    pub deleted_secrets: BTreeMap<SecretPath, Tombstone>,
    /// The version the nodes upgrade to (D12.1), once one was published.
    pub upgrade: Option<UpgradeInfo>,
    /// The cluster's config (D14.3), once one was applied.
    pub cluster_config: Option<ClusterConfigInfo>,
    /// The highest `seq` any operation took of each object, also one that
    /// turned out `Invalid`: the next change must be numbered above it, or
    /// it would lose to the refused one for good.
    pub last_seq: BTreeMap<ObjectKey, u64>,
    /// How orchester-os updates itself (D19.8), once that was set.
    pub os_updates: Option<OsUpdatesInfo>,
}

/// The policy the newest valid `SetOsUpdates` set (D19.8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OsUpdatesInfo {
    /// `None`: updates were turned off.
    pub policy: Option<types::OsUpdatePolicy>,
    pub seq: u64,
    /// The operation that set it.
    pub version: OpHash,
}

/// The cluster config the newest valid `ApplyClusterConfig` set (D14.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusterConfigInfo {
    pub config: types::ClusterConfig,
    pub seq: u64,
    /// The operation that set it.
    pub version: OpHash,
}

/// The upgrade the newest valid `Upgrade` published (D12.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpgradeInfo {
    /// The operation that published it.
    pub op: OpHash,
    pub seq: u64,
    /// The target version.
    pub version: String,
    pub binaries: Vec<crate::UpgradeBinary>,
    pub rollback: bool,
    /// Every version a valid `Upgrade` among the retained ones named, with
    /// its binaries, oldest first; a rollback with binaries may name only
    /// one of them.
    pub published: Vec<crate::PublishedUpgrade>,
}

/// A generation of the cluster secrets key, as its `SetSecretsKey` set it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecretsKeyInfo {
    /// The operation that set it.
    pub version: OpHash,
    pub seq: u64,
    /// `age1…`
    pub recipient: String,
    /// `(node id, age ciphertext of the identity)`.
    pub wrapped: Vec<([u8; 32], Vec<u8>)>,
}

/// A secret as its newest `SetSecret` left it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecretInfo {
    /// The operation that last changed it.
    pub version: OpHash,
    pub seq: u64,
    /// The generation of the secrets key it is encrypted to.
    pub generation: u32,
    /// The age ciphertext of the value.
    pub ciphertext: Vec<u8>,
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
