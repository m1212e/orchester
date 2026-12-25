use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

use crate::{
    ContainerPath, ContainerStatus, DeploymentInfo, KeyEntry, Liveness, NodeState, ObjectKey,
    OperationStatus, Pin, SecretPath, SpacePath,
};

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
    /// Whether it takes containers (D8.8).
    pub state: NodeState,
}

/// Which path a peer's overlay subnet is routed over (D6.6): kernel
/// WireGuard (`orchwg0`) or QUIC datagrams over iroh (`orch0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PeerPath {
    WireGuard,
    Iroh,
}

/// What a node reports about its overlay paths (D6.7): the path to each
/// peer, and the peers reached through a relay with whether the relay
/// warning holds.
pub type NetPaths = (Vec<([u8; 32], PeerPath)>, Vec<([u8; 32], bool)>);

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
    /// Asks where the replicas of the live deployments run, in `space` and
    /// the spaces below it, or everywhere (D8.6).
    Containers { space: Option<SpacePath> },
    /// Asks how a container is pinned (D8.7).
    Pin { container: ContainerPath },
    /// Asks for the last `lines` lines a replica this node runs wrote
    /// (D8.9).
    Logs {
        container: ContainerPath,
        replica: u32,
        lines: u32,
    },
    /// Asks which path this node's overlay traffic takes to each peer
    /// (D6.7).
    NetPaths,
    /// Asks for the newest generation of the cluster secrets key (D10.3).
    SecretsKey,
    /// Asks for the secrets in `scope` and the spaces below it, or every
    /// secret; names only, never values (D10.3).
    Secrets { scope: Option<SpacePath> },
    /// Imports a file of the data directory's `incoming/` folder into the
    /// node's blob store and removes it (D12.2). Control socket only.
    AddBlob { path: String },
    /// Asks for the upgrade the cluster state publishes (D12.2).
    Upgrade,
    /// Asks for each member's version report (D12.4).
    UpgradeStatus,
    /// Asks for the applied cluster config (D14.3).
    ClusterConfig,
    /// Wakes a node (D14.5): this node, and the members on the node's
    /// subnet it relays the request to, send the magic packet.
    WakeNode { node: [u8; 32] },
    /// An admin's signed request that a node sleeps (D14.5): a postcard
    /// `Statement<SleepClaims>`, relayed to the node it names.
    SleepNode { statement: Vec<u8> },
    /// Asks for the members' power reports (D14.5).
    PowerStates,
    /// Asks for the machines that wait for approval (D19.3).
    PendingNodes,
    /// Makes the node of a join token (its text) a member (D19.3).
    AdmitNode { token: String },
    /// Asks which volumes hold data, and on which nodes, in `space` and the
    /// spaces below it, or everywhere.
    Volumes { space: Option<SpacePath> },
    /// Deletes the data of a volume on this node, for good.
    RemoveVolume {
        container: ContainerPath,
        replica: u32,
        name: String,
    },
    /// Asks how orchester-os updates itself (D19.8).
    OsUpdates,
    /// Asks for the node's own journal (D19.10): of one unit, or of all that
    /// belong to orchester.
    SystemLogs { unit: Option<String>, lines: u32 },
    /// An admin's signed request that a node destroys its data once it is
    /// removed (D19.10): a postcard `Statement<ResetClaims>`, relayed to the
    /// node it names.
    ResetNode { statement: Vec<u8> },
    /// Asks how far the replicas of a live deployment are with what it says
    /// now.
    Rollout { root: SpacePath },
    /// Asks for what a backup of the cluster holds, secrets in the clear.
    /// Control socket only.
    Backup,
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
    Containers {
        containers: Vec<ContainerEntry>,
    },
    /// `operator`: the pin `pin set` gave, which wins; `compose`: the pin in
    /// `compose.rhai` of the live deployment, if it is deployed.
    Pin {
        operator: Option<Pin>,
        compose: Option<Pin>,
    },
    Logs {
        lines: Vec<String>,
    },
    /// `paths`: the path to each peer that owns a subnet while this node
    /// has a network; `relayed`: the peers whose iroh connection goes
    /// through a relay now, and whether the relay warning holds (D6.7).
    NetPaths {
        paths: Vec<([u8; 32], PeerPath)>,
        relayed: Vec<([u8; 32], bool)>,
    },
    /// The newest generation of the cluster secrets key and its `age1…`
    /// recipient; generation 0 and no recipient while there is none
    /// (D10.3).
    SecretsKey {
        generation: u32,
        recipient: Option<String>,
    },
    /// Sorted by path (D10.3).
    Secrets {
        secrets: Vec<SecretEntry>,
    },
    /// The blake3 hash and size of an imported blob (D12.2).
    BlobAdded {
        hash: [u8; 32],
        size: u64,
    },
    /// The published upgrade; `None` before the first (D12.2).
    Upgrade {
        upgrade: Option<UpgradeEntry>,
    },
    /// Each member's version report (D12.4).
    UpgradeStatus {
        nodes: Vec<VersionEntry>,
    },
    /// The applied cluster config; `None` before the first (D14.3).
    ClusterConfig {
        config: Option<crate::ClusterConfig>,
    },
    /// The wake was sent (D14.5).
    WakeSent,
    /// The sleep request was passed on (D14.5).
    SleepSent,
    /// The members' power reports (D14.5).
    PowerStates {
        reports: Vec<crate::PowerReport>,
    },
    /// Sorted by name (D19.3).
    PendingNodes {
        nodes: Vec<crate::PendingEntry>,
    },
    NodeAdmitted {
        node_id: [u8; 32],
    },
    /// Sorted by container, replica, name and node.
    Volumes {
        volumes: Vec<VolumeEntry>,
    },
    VolumeRemoved,
    /// The policy, the releases and the nodes (D19.8).
    OsUpdates {
        status: crate::OsUpdateStatus,
    },
    /// Oldest first (D19.10).
    SystemLogs {
        lines: Vec<String>,
    },
    /// The reset request was passed on (D19.10).
    ResetSent,
    /// Sorted by container and replica; empty without such a deployment.
    Rollout {
        replicas: Vec<RolloutEntry>,
    },
    Backup {
        backup: crate::BackupJson,
    },
}

/// A replica of a deployment, and how far it is with what the deployment
/// says now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutEntry {
    pub replica: ContainerEntry,
    pub progress: RolloutProgress,
}

/// How far a replica is with the current version. Grows at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RolloutProgress {
    /// Nothing runs yet, or still what the deployment said before.
    Waiting,
    /// It runs the current version, but does not work yet.
    Started,
    Ready,
    /// It did what it had to do, and does not start again.
    Finished,
}

/// The data of a volume on a node, as `orchester volumes list` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeEntry {
    pub container: ContainerPath,
    pub replica: u32,
    pub name: String,
    pub node: [u8; 32],
    pub node_name: Option<String>,
    /// Whether a live deployment uses it.
    pub in_use: bool,
    /// How the copy on this node is, for a replicated volume.
    pub copy: Option<VolumeCopy>,
}

/// A copy of a replicated volume. Grows at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeCopy {
    /// The container uses this one, and changes go from here to the others.
    Serving,
    /// It has everything that was flushed to disk.
    InSync,
    /// It is being brought up to date, or its node is away.
    Behind { percent: Option<u8> },
}

/// Where a node stands in an upgrade (D12.3). Grows at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpgradeState {
    Running,
    Downloading,
    Restarting,
    Failed { reason: String },
}

impl std::fmt::Display for UpgradeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running => f.write_str("running"),
            Self::Downloading => f.write_str("downloading"),
            Self::Restarting => f.write_str("restarting"),
            Self::Failed { reason } => write!(f, "failed: {reason}"),
        }
    }
}

/// A member's version report, as `cluster upgrade --status` shows it
/// (D12.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionEntry {
    pub node_id: [u8; 32],
    pub version: String,
    pub target: String,
    pub state: UpgradeState,
}

/// The upgrade the cluster state publishes, as `cluster upgrade --status`
/// shows it (D12.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeEntry {
    pub version: String,
    /// The targets it has a binary for.
    pub targets: Vec<String>,
    pub rollback: bool,
    /// What the retained upgrades published before it, oldest first, so
    /// `--rollback` can name the previous version and its binaries.
    pub earlier: Vec<crate::PublishedUpgrade>,
}

/// A secret as `secrets list` shows it (D10.3): never its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretEntry {
    pub path: SecretPath,
    pub generation: u32,
    /// The hash of the operation that last set it.
    pub version: [u8; 32],
}

/// One replica of a live deployment as `orchester ps` shows it (D8.6): its
/// placement joined with the report of the node it is placed on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerEntry {
    pub container: ContainerPath,
    pub replica: u32,
    /// `None`: unplaced, and `message` says why.
    pub node: Option<[u8; 32]>,
    pub node_name: Option<String>,
    /// `None` while the node has not reported the replica.
    pub status: Option<ContainerStatus>,
    pub message: Option<String>,
    /// Its overlay address, as its node reports it (D6.4).
    pub address: Option<std::net::Ipv4Addr>,
    /// The IPv6 counterpart of `address` (D6.9).
    pub address_v6: Option<std::net::Ipv6Addr>,
}
