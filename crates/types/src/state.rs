//! What the control socket says about cluster state (D3.4).

use serde::{Deserialize, Serialize};

use crate::{Container, ContainerPath, SecretPath, SpacePath};

/// An object of cluster state, versioned by its own sequence number. Grows
/// at the end (D8, D10, D12, D14).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ObjectKey {
    Deployment(SpacePath),
    /// A delegated key, by name (D4.2).
    Key(String),
    /// A container's operator pin (D8.7).
    Pin(ContainerPath),
    /// Whether a node takes containers (D8.8), by node id.
    NodeState([u8; 32]),
    /// The cluster secrets key, all generations together (D10.1).
    SecretsKey,
    /// A secret (D10.1).
    Secret(SecretPath),
    /// The cluster's upgrade (D12.1).
    Upgrade,
    /// The cluster's config (D14.3).
    ClusterConfig,
    /// When the nodes update their orchester-os (D19.8).
    OsUpdates,
}

/// Whether a node takes containers (D8.8). A node no operation names is
/// `Active`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum NodeState {
    #[default]
    Active,
    /// Keeps what it runs, takes nothing new.
    Cordoned,
    /// Its replicas move to other nodes, and it takes nothing new.
    Draining,
}

/// What became of a submitted operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationStatus {
    /// The node does not hold it (yet).
    Unknown,
    Applied,
    /// Another operation set the same version of the object first.
    Conflict {
        current: Option<[u8; 32]>,
    },
    Invalid {
        reason: String,
    },
}

/// A delegated key, as `keys list` shows it (D4.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyEntry {
    pub name: String,
    /// OpenSSH public key.
    pub key: String,
    pub rights: Vec<String>,
    /// Empty means all spaces.
    pub spaces: Vec<SpacePath>,
    /// Unix milliseconds.
    pub expires_at: Option<u64>,
    pub revoked: bool,
    /// The revocation id of the token's root block, which `keys revoke`
    /// names.
    pub revocation_id: Vec<u8>,
}

/// A live deployment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeploymentInfo {
    pub root: SpacePath,
    /// The hash of the operation that last changed it.
    pub version: [u8; 32],
    pub containers: Vec<Container>,
    pub restarts: u32,
}

/// What a node makes of another node's heartbeats (D9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Liveness {
    Alive,
    /// Missed some heartbeats, or not heard from since this node started.
    Suspect,
    Dead,
}

/// The binary of an upgrade for one target (D12.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeBinary {
    /// The Rust target triple, e.g. `x86_64-unknown-linux-gnu`.
    pub target: String,
    /// Its blake3 hash: its name in the blob store.
    pub hash: [u8; 32],
    pub size: u64,
}

/// A version an `Upgrade` published, with its binaries (D12.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedUpgrade {
    pub version: String,
    pub binaries: Vec<UpgradeBinary>,
}
