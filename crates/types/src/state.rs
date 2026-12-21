//! What the control socket says about cluster state (D3.4).

use serde::{Deserialize, Serialize};

use crate::{Container, SpacePath};

/// An object of cluster state, versioned by its own sequence number. Grows
/// at the end (D8, D10, D12, D14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ObjectKey {
    Deployment(SpacePath),
    /// A delegated key, by name (D4.2).
    Key(String),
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

/// A live deployment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeploymentInfo {
    pub root: SpacePath,
    /// The hash of the operation that last changed it.
    pub version: [u8; 32],
    pub containers: Vec<Container>,
    pub restarts: u32,
}
