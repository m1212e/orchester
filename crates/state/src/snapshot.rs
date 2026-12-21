//! What the fold produces.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use types::{Container, SpacePath};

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
