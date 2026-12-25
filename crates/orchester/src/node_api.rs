//! The typed calls commands make on a node, however it is reached (D0.2).

use daemon::client::IrohClient;
use daemon::control;
use daemon::removal::AnyRemoval;
use state::{OpHash, SignedOperation};
use std::path::PathBuf;
use types::{
    ContainerEntry, ContainerPath, ControlRequest, ControlResponse, DeploymentInfo,
    NodeRegistryEntry, NodeStatusEntry, ObjectKey, OperationStatus, Pin, SpacePath,
};

use crate::connection::Connection;

/// A node that answers control requests.
pub(crate) trait NodeApi {
    async fn nodes(&self) -> anyhow::Result<Vec<NodeRegistryEntry>>;
    /// The members with names and liveness (D9.3).
    async fn node_status(&self) -> anyhow::Result<Vec<NodeStatusEntry>>;
    async fn submit_operation(&self, operation: &SignedOperation) -> anyhow::Result<OpHash>;
    async fn operation_status(&self, hash: OpHash) -> anyhow::Result<OperationStatus>;
    async fn object_version(&self, object: ObjectKey) -> anyhow::Result<(u64, bool)>;
    /// Sorted by root.
    async fn deployments(&self) -> anyhow::Result<Vec<DeploymentInfo>>;
    async fn remove_node(&self, removal: &AnyRemoval) -> anyhow::Result<iroh::PublicKey>;
    /// Where the replicas in `space` run (D8.6), sorted.
    async fn containers(&self, space: Option<SpacePath>) -> anyhow::Result<Vec<ContainerEntry>>;
    /// How far the replicas of the deployment `root` are, sorted.
    async fn rollout(&self, root: SpacePath) -> anyhow::Result<Vec<types::RolloutEntry>>;
    /// The operator's pin of a container and the one in `compose.rhai`
    /// (D8.7).
    async fn pin(&self, container: ContainerPath) -> anyhow::Result<(Option<Pin>, Option<Pin>)>;
    /// The path the node's overlay traffic takes to each peer (D6.7).
    async fn net_paths(&self) -> anyhow::Result<types::NetPaths>;
    /// The newest generation of the secrets key and its recipient (D10.3).
    async fn secrets_key(&self) -> anyhow::Result<(u32, Option<String>)>;
    /// The secrets in `scope` and below, names only (D10.3).
    async fn secrets(&self, scope: Option<SpacePath>) -> anyhow::Result<Vec<types::SecretEntry>>;
    /// What a backup of the cluster holds, as JSON.
    async fn backup(&self) -> anyhow::Result<types::BackupJson>;
    /// The upgrade the cluster state publishes (D12.2).
    async fn upgrade(&self) -> anyhow::Result<Option<types::UpgradeEntry>>;
    /// Each member's version report (D12.4).
    async fn upgrade_status(&self) -> anyhow::Result<Vec<types::VersionEntry>>;
    /// How orchester-os updates itself (D19.8).
    async fn os_updates(&self) -> anyhow::Result<types::OsUpdateStatus>;
    /// The applied cluster config (D14.3).
    async fn cluster_config(&self) -> anyhow::Result<Option<types::ClusterConfig>>;
    /// Wakes a member (D14.5).
    async fn wake_node(&self, node: [u8; 32]) -> anyhow::Result<()>;
    /// The last lines of the node's own journal (D19.10).
    async fn system_logs(&self, unit: Option<String>, lines: u32) -> anyhow::Result<Vec<String>>;
    /// Hands the node a reset request (D19.10).
    async fn reset_node(&self, statement: Vec<u8>) -> anyhow::Result<()>;
    /// Hands the node a sleep request (D14.5).
    async fn sleep_node(&self, statement: Vec<u8>) -> anyhow::Result<()>;
    /// The members' power reports (D14.5).
    async fn power_states(&self) -> anyhow::Result<Vec<types::PowerReport>>;
    /// The machines that wait for approval (D19.4).
    async fn pending_nodes(&self) -> anyhow::Result<Vec<types::PendingEntry>>;
    /// Makes the node a join token is for a member (D19.4).
    async fn admit_node(&self, token: String) -> anyhow::Result<()>;
}

/// The daemon on this machine, through its control socket.
pub(crate) struct ControlSocket(pub(crate) PathBuf);

/// What carries one control request to a node and its answer back.
pub(crate) trait Ask {
    async fn request(&self, request: &ControlRequest) -> anyhow::Result<ControlResponse>;
}

impl Ask for ControlSocket {
    async fn request(&self, request: &ControlRequest) -> anyhow::Result<ControlResponse> {
        control::request(&self.0, request).await
    }
}

impl Ask for IrohClient {
    async fn request(&self, request: &ControlRequest) -> anyhow::Result<ControlResponse> {
        IrohClient::request(self, request).await
    }
}

impl Ask for Connection {
    async fn request(&self, request: &ControlRequest) -> anyhow::Result<ControlResponse> {
        self.ask(request).await
    }
}

fn unexpected<T>(response: ControlResponse) -> anyhow::Result<T> {
    match response {
        ControlResponse::Error { message } => Err(anyhow::anyhow!(message)),
        response => anyhow::bail!("Unexpected answer from the node: {response:?}"),
    }
}

impl<T: Ask> NodeApi for T {
    async fn nodes(&self) -> anyhow::Result<Vec<NodeRegistryEntry>> {
        match self.request(&ControlRequest::Nodes).await? {
            ControlResponse::Nodes { nodes } => Ok(nodes),
            response => unexpected(response),
        }
    }

    async fn node_status(&self) -> anyhow::Result<Vec<NodeStatusEntry>> {
        match self.request(&ControlRequest::NodeStatus).await? {
            ControlResponse::NodeStatus { nodes } => Ok(nodes),
            response => unexpected(response),
        }
    }

    async fn submit_operation(&self, operation: &SignedOperation) -> anyhow::Result<OpHash> {
        let request = ControlRequest::SubmitOperation {
            operation: operation.to_bytes(),
        };
        match self.request(&request).await? {
            ControlResponse::OperationSubmitted { hash } => Ok(OpHash(hash)),
            response => unexpected(response),
        }
    }

    async fn operation_status(&self, hash: OpHash) -> anyhow::Result<OperationStatus> {
        match self
            .request(&ControlRequest::OperationStatus { hash: hash.0 })
            .await?
        {
            ControlResponse::OperationStatus { status } => Ok(status),
            response => unexpected(response),
        }
    }

    async fn object_version(&self, object: ObjectKey) -> anyhow::Result<(u64, bool)> {
        match self
            .request(&ControlRequest::ObjectVersion { object })
            .await?
        {
            ControlResponse::ObjectVersion { seq, live } => Ok((seq, live)),
            response => unexpected(response),
        }
    }

    async fn deployments(&self) -> anyhow::Result<Vec<DeploymentInfo>> {
        match self.request(&ControlRequest::Deployments).await? {
            ControlResponse::Deployments { mut deployments } => {
                deployments.sort_by(|a, b| a.root.cmp(&b.root));
                Ok(deployments)
            }
            response => unexpected(response),
        }
    }

    async fn remove_node(&self, removal: &AnyRemoval) -> anyhow::Result<iroh::PublicKey> {
        let request = ControlRequest::RemoveNode {
            removal: removal.to_bytes()?,
        };
        match self.request(&request).await? {
            ControlResponse::NodeRemoved { node_id } => Ok(iroh::PublicKey::from_bytes(&node_id)?),
            response => unexpected(response),
        }
    }

    async fn containers(&self, space: Option<SpacePath>) -> anyhow::Result<Vec<ContainerEntry>> {
        match self.request(&ControlRequest::Containers { space }).await? {
            ControlResponse::Containers { mut containers } => {
                containers
                    .sort_by(|a, b| (&a.container, a.replica).cmp(&(&b.container, b.replica)));
                Ok(containers)
            }
            response => unexpected(response),
        }
    }

    async fn rollout(&self, root: SpacePath) -> anyhow::Result<Vec<types::RolloutEntry>> {
        match self.request(&ControlRequest::Rollout { root }).await? {
            ControlResponse::Rollout { replicas } => Ok(replicas),
            response => unexpected(response),
        }
    }

    async fn pin(&self, container: ContainerPath) -> anyhow::Result<(Option<Pin>, Option<Pin>)> {
        match self.request(&ControlRequest::Pin { container }).await? {
            ControlResponse::Pin { operator, compose } => Ok((operator, compose)),
            response => unexpected(response),
        }
    }

    async fn net_paths(&self) -> anyhow::Result<types::NetPaths> {
        match self.request(&ControlRequest::NetPaths).await? {
            ControlResponse::NetPaths { paths, relayed } => Ok((paths, relayed)),
            response => unexpected(response),
        }
    }

    async fn secrets_key(&self) -> anyhow::Result<(u32, Option<String>)> {
        match self.request(&ControlRequest::SecretsKey).await? {
            ControlResponse::SecretsKey {
                generation,
                recipient,
            } => Ok((generation, recipient)),
            response => unexpected(response),
        }
    }

    async fn secrets(&self, scope: Option<SpacePath>) -> anyhow::Result<Vec<types::SecretEntry>> {
        match self.request(&ControlRequest::Secrets { scope }).await? {
            ControlResponse::Secrets { secrets } => Ok(secrets),
            response => unexpected(response),
        }
    }

    async fn backup(&self) -> anyhow::Result<types::BackupJson> {
        match self.request(&ControlRequest::Backup).await? {
            ControlResponse::Backup { backup } => Ok(backup),
            response => unexpected(response),
        }
    }

    async fn upgrade(&self) -> anyhow::Result<Option<types::UpgradeEntry>> {
        match self.request(&ControlRequest::Upgrade).await? {
            ControlResponse::Upgrade { upgrade } => Ok(upgrade),
            response => unexpected(response),
        }
    }

    async fn os_updates(&self) -> anyhow::Result<types::OsUpdateStatus> {
        match self.request(&ControlRequest::OsUpdates).await? {
            ControlResponse::OsUpdates { status } => Ok(status),
            response => unexpected(response),
        }
    }

    async fn upgrade_status(&self) -> anyhow::Result<Vec<types::VersionEntry>> {
        match self.request(&ControlRequest::UpgradeStatus).await? {
            ControlResponse::UpgradeStatus { nodes } => Ok(nodes),
            response => unexpected(response),
        }
    }

    async fn cluster_config(&self) -> anyhow::Result<Option<types::ClusterConfig>> {
        match self.request(&ControlRequest::ClusterConfig).await? {
            ControlResponse::ClusterConfig { config } => Ok(config),
            response => unexpected(response),
        }
    }

    async fn wake_node(&self, node: [u8; 32]) -> anyhow::Result<()> {
        match self.request(&ControlRequest::WakeNode { node }).await? {
            ControlResponse::WakeSent => Ok(()),
            response => unexpected(response),
        }
    }

    async fn system_logs(&self, unit: Option<String>, lines: u32) -> anyhow::Result<Vec<String>> {
        match self
            .request(&ControlRequest::SystemLogs { unit, lines })
            .await?
        {
            ControlResponse::SystemLogs { lines } => Ok(lines),
            response => unexpected(response),
        }
    }

    async fn reset_node(&self, statement: Vec<u8>) -> anyhow::Result<()> {
        match self
            .request(&ControlRequest::ResetNode { statement })
            .await?
        {
            ControlResponse::ResetSent => Ok(()),
            response => unexpected(response),
        }
    }

    async fn sleep_node(&self, statement: Vec<u8>) -> anyhow::Result<()> {
        match self
            .request(&ControlRequest::SleepNode { statement })
            .await?
        {
            ControlResponse::SleepSent => Ok(()),
            response => unexpected(response),
        }
    }

    async fn pending_nodes(&self) -> anyhow::Result<Vec<types::PendingEntry>> {
        match self.request(&ControlRequest::PendingNodes).await? {
            ControlResponse::PendingNodes { nodes } => Ok(nodes),
            response => unexpected(response),
        }
    }

    async fn admit_node(&self, token: String) -> anyhow::Result<()> {
        match self.request(&ControlRequest::AdmitNode { token }).await? {
            ControlResponse::NodeAdmitted { .. } => Ok(()),
            response => unexpected(response),
        }
    }

    async fn power_states(&self) -> anyhow::Result<Vec<types::PowerReport>> {
        match self.request(&ControlRequest::PowerStates).await? {
            ControlResponse::PowerStates { reports } => Ok(reports),
            response => unexpected(response),
        }
    }
}
