//! What a backup of the cluster holds: what was signed for it, as plain
//! data that can be signed again for another cluster.

use serde::{Deserialize, Serialize};

use crate::{ClusterConfig, Container, ContainerPath, Pin, SecretPath, SpacePath};

/// The layout this version writes. A version reads those up to its own.
pub const BACKUP_FORMAT: u32 = 1;

/// Written as JSON, so that an admin can look into it. Fields are only added.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusterBackup {
    pub format: u32,
    /// The version of orchester that wrote it.
    pub orchester: String,
    /// The cluster it is of, in hex.
    pub cluster: String,
    /// Unix milliseconds.
    pub created_at: u64,
    pub deployments: Vec<BackupDeployment>,
    /// The pins of `orchester pin set`.
    #[serde(default)]
    pub pins: Vec<BackupPin>,
    #[serde(default)]
    pub config: Option<ClusterConfig>,
    /// The secrets and the credentials for registries, in the clear.
    #[serde(default)]
    pub secrets: Vec<BackupSecret>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupDeployment {
    pub root: SpacePath,
    pub containers: Vec<Container>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupPin {
    pub container: ContainerPath,
    pub pin: Pin,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupSecret {
    pub path: SecretPath,
    pub value: String,
}

/// A [`ClusterBackup`] as JSON, on its way from a node to the admin.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupJson(pub String);

impl std::fmt::Debug for BackupJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BackupJson({} bytes)", self.0.len())
    }
}

// Neither shows the value of a secret.
impl std::fmt::Debug for ClusterBackup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterBackup")
            .field("cluster", &self.cluster)
            .field("created_at", &self.created_at)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for BackupSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupSecret")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}
