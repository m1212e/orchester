use anyhow::Context;
use iroh::PublicKey;
use state::{OpHash, Outcome, SignedOperation};
use std::collections::BTreeMap;
use std::fs::Permissions;
use std::future::Future;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;
use types::{
    ContainerEntry, ContainerPath, ControlRequest, ControlResponse, DeploymentInfo, KeyEntry,
    NodeRegistryEntry, NodeStatusEntry, ObjectKey, OperationStatus, Pin, SessionKind, SpacePath,
};

use crate::cluster_id::ClusterId;
use crate::node::Node;
use crate::node_info::NodeInfo;
use crate::removal::{AnyRemoval, NodeRemoval};
use crate::rotation::RootRotation;

/// A deploy carries every container spec, so requests may be large; anything
/// larger than an operation may be is not from our CLI.
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
/// How long a client may take to send its request. Our CLI sends it at
/// once; a client that stays silent must not hold a task forever.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a request waits for a starting node to read its state.
const READY_WITHIN: Duration = Duration::from_secs(30);

/// The changes to the cluster the control socket can make.
pub(crate) trait Cluster: Clone + Send + Sync + 'static {
    /// Checks that the root key signed the removal for this cluster and
    /// returns the node it removes.
    fn verify_removal(&self, removal: &AnyRemoval) -> anyhow::Result<PublicKey>;
    /// Returns false if the node is not a member.
    fn remove_node(
        &self,
        removal: &AnyRemoval,
    ) -> impl Future<Output = anyhow::Result<bool>> + Send;
    /// Waits until the node read its cluster state after a start.
    fn ready(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
    /// The members of the cluster.
    fn nodes(&self) -> impl Future<Output = anyhow::Result<Vec<NodeRegistryEntry>>> + Send;
    /// The members with their names and liveness as this node sees it
    /// (D9.3).
    fn node_status(&self) -> impl Future<Output = anyhow::Result<Vec<NodeStatusEntry>>> + Send;
    /// Checks the operation's signature and stores it in the state document.
    fn submit_operation(
        &self,
        operation: &SignedOperation,
    ) -> impl Future<Output = anyhow::Result<OpHash>> + Send;
    /// What became of an operation, as far as this node knows.
    fn operation_status(&self, hash: OpHash) -> OperationStatus;
    /// The current `seq` of an object, and whether it is live.
    fn object_version(&self, object: &ObjectKey) -> (u64, bool);
    /// The live deployments, sorted by root.
    fn deployments(&self) -> Vec<DeploymentInfo>;
    /// The delegated keys, sorted by name.
    fn keys(&self) -> Vec<KeyEntry>;
    /// The applied operations signed with the token of the key `name`.
    fn kept_operations(&self, name: &str) -> anyhow::Result<Vec<OpHash>>;
    /// Stores a root rotation signed by the current root key and follows
    /// it; returns its sequence.
    fn rotate_root(
        &self,
        rotation: &RootRotation,
    ) -> impl Future<Output = anyhow::Result<u64>> + Send;
    /// The applied operations the current root key signed without a token.
    fn root_signed_operations(&self) -> Vec<OpHash>;
    /// The sequence of the last root rotation followed; 0 without one.
    fn root_sequence(&self) -> u64;
    /// Where the replicas of the live deployments in `space` run (D8.6),
    /// sorted by container path and replica.
    fn containers(
        &self,
        space: Option<&SpacePath>,
    ) -> impl Future<Output = anyhow::Result<Vec<ContainerEntry>>> + Send;
    /// How far the replicas of the deployment `root` are with what it says
    /// now.
    fn rollout(
        &self,
        root: &SpacePath,
    ) -> impl Future<Output = anyhow::Result<Vec<types::RolloutEntry>>> + Send;
    /// The operator's pin of a container and the one in its `compose.rhai`
    /// (D8.7).
    fn pin(&self, container: &ContainerPath) -> (Option<Pin>, Option<Pin>);
    /// The last `lines` lines of a replica this node runs (D8.9); an error
    /// naming the node it runs on otherwise.
    fn logs(
        &self,
        container: &ContainerPath,
        replica: u32,
        lines: u32,
    ) -> impl Future<Output = anyhow::Result<Vec<String>>> + Send;
    /// Opens a session with a replica this node runs.
    fn open_session(
        &self,
        request: &types::SessionRequest,
    ) -> impl Future<Output = anyhow::Result<UnixStream>> + Send {
        async move { anyhow::bail!("{} does not run here", request.container) }
    }
    /// The volumes that hold data in `space` and below, or everywhere.
    fn volumes(
        &self,
        space: Option<&SpacePath>,
    ) -> impl Future<Output = anyhow::Result<Vec<types::VolumeEntry>>> + Send;
    /// Deletes the data of a volume on this node.
    fn remove_volume(
        &self,
        container: &ContainerPath,
        replica: u32,
        name: &str,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// The path this node's overlay traffic takes to each peer (D6.7).
    fn net_paths(&self) -> anyhow::Result<types::NetPaths>;
    /// The newest generation of the secrets key and its recipient; `(0,
    /// None)` while there is none (D10.3).
    fn secrets_key(&self) -> (u32, Option<String>);
    /// The secrets in `scope` and below, or all of them, sorted by path;
    /// never their values (D10.3).
    fn secrets(&self, scope: Option<&SpacePath>) -> Vec<types::SecretEntry>;
    /// What a backup of the cluster holds, with the values of the secrets.
    fn backup(&self) -> anyhow::Result<types::ClusterBackup>;
    /// Imports `path`, a file in the data directory's `incoming/` folder,
    /// into the blob store, tags it and removes the file (D12.2).
    fn add_blob(&self, path: &str) -> impl Future<Output = anyhow::Result<([u8; 32], u64)>> + Send;
    /// The upgrade the cluster state publishes (D12.2).
    fn upgrade(&self) -> Option<types::UpgradeEntry>;
    /// Each member's version report, by node id (D12.4).
    fn upgrade_status(
        &self,
    ) -> impl Future<Output = anyhow::Result<Vec<types::VersionEntry>>> + Send;
    /// How orchester-os updates itself (D19.8).
    fn os_updates(&self) -> impl Future<Output = anyhow::Result<types::OsUpdateStatus>> + Send;
    /// The last lines of the node's own journal (D19.10).
    fn system_logs(
        &self,
        unit: Option<String>,
        lines: u32,
    ) -> impl Future<Output = anyhow::Result<Vec<String>>> + Send;
    /// Passes an admin's reset request on (D19.10).
    fn reset_node(&self, statement: Vec<u8>) -> impl Future<Output = ()> + Send;
    /// The applied cluster config (D14.3).
    fn cluster_config(&self) -> Option<types::ClusterConfig>;
    /// Wakes a member (D14.5).
    fn wake_node(&self, node: [u8; 32]) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Passes a sleep request on to the members (D14.5).
    fn sleep_node(&self, statement: Vec<u8>) -> impl Future<Output = ()> + Send;
    /// The members' power reports (D14.5).
    fn power_states(&self) -> impl Future<Output = anyhow::Result<Vec<types::PowerReport>>> + Send;
    /// The machines that wait for approval (D19.3).
    fn pending_nodes(
        &self,
    ) -> impl Future<Output = anyhow::Result<Vec<types::PendingEntry>>> + Send;
    /// Makes the node of a join token a member (D19.3).
    fn admit_node(&self, token: &str) -> impl Future<Output = anyhow::Result<PublicKey>> + Send;
}

impl Node {
    /// The id of a replica that this node's runtime has. The error says
    /// where it is.
    async fn running_here(
        &self,
        container: &ContainerPath,
        replica: u32,
    ) -> anyhow::Result<types::ContainerId> {
        let id = types::ContainerId::of(&container.space, &container.name, replica);
        let runs_here = self
            .runtime
            .list_containers()
            .await
            .map_err(|e| anyhow::anyhow!("Could not list the containers: {e}"))?
            .iter()
            .any(|running| running.id == id);
        if !runs_here {
            let placed = match self.placements.get(container, replica).await? {
                Some(placement) => placement.node_id(),
                None => None,
            };
            let elsewhere = match placed {
                Some(node) => {
                    let name = self.registry.names().await?.remove(&node);
                    format!("it runs on {}", name.unwrap_or_else(|| node.to_string()))
                }
                None => "it is not placed on any node".to_owned(),
            };
            anyhow::bail!(
                "Replica {replica} of {container} does not run on this node; {elsewhere}"
            );
        }
        Ok(id)
    }
}

impl Cluster for Node {
    async fn ready(&self) {
        self.state.wait_opened(READY_WITHIN).await;
    }

    async fn wake_node(&self, node: [u8; 32]) -> anyhow::Result<()> {
        let target = PublicKey::from_bytes(&node)?;
        if !crate::health::member_ids(&self.registry)
            .await?
            .contains(&target)
        {
            anyhow::bail!("{target} is not a member of the cluster");
        }
        crate::power::wake::wake(self, target, "an admin asked for it").await;
        Ok(())
    }

    async fn sleep_node(&self, statement: Vec<u8>) {
        crate::power::wake::request_sleep(self, self.cluster_id, statement).await;
    }

    async fn power_states(&self) -> anyhow::Result<Vec<types::PowerReport>> {
        Ok(self.registry.power_reports().await?.into_values().collect())
    }

    async fn pending_nodes(&self) -> anyhow::Result<Vec<types::PendingEntry>> {
        crate::enroll::pending(&self.registry).await
    }

    async fn admit_node(&self, token: &str) -> anyhow::Result<PublicKey> {
        crate::enroll::admit(&self.registry, token).await
    }

    fn cluster_config(&self) -> Option<types::ClusterConfig> {
        self.state
            .snapshot()
            .cluster_config
            .as_ref()
            .map(|info| info.config.clone())
    }

    async fn add_blob(&self, path: &str) -> anyhow::Result<([u8; 32], u64)> {
        crate::upgrade::add_blob(&self.blobs, &self.incoming, Path::new(path)).await
    }

    fn upgrade(&self) -> Option<types::UpgradeEntry> {
        crate::upgrade::entry(&self.state.snapshot())
    }

    async fn upgrade_status(&self) -> anyhow::Result<Vec<types::VersionEntry>> {
        crate::upgrade::status(&self.registry).await
    }

    async fn os_updates(&self) -> anyhow::Result<types::OsUpdateStatus> {
        crate::os_update::status(&self.registry, &self.state.snapshot()).await
    }

    async fn system_logs(&self, unit: Option<String>, lines: u32) -> anyhow::Result<Vec<String>> {
        let request = helper::HelperRequest::SystemLogs { unit, lines };
        match helper::request(Path::new(helper::SOCKET), &request).await? {
            helper::HelperResponse::SystemLogs { lines } => Ok(lines),
            helper::HelperResponse::Error { message } => Err(anyhow::Error::msg(message)),
            other => anyhow::bail!("Unexpected answer of the helper: {other:?}"),
        }
    }

    async fn reset_node(&self, statement: Vec<u8>) {
        crate::reset::request(self, statement).await;
    }

    fn secrets_key(&self) -> (u32, Option<String>) {
        let snapshot = self.state.snapshot();
        match snapshot.secrets_keys.iter().next_back() {
            Some((generation, info)) => (*generation, Some(info.recipient.clone())),
            None => (0, None),
        }
    }

    fn secrets(&self, scope: Option<&SpacePath>) -> Vec<types::SecretEntry> {
        secret_entries(&self.state.snapshot(), scope)
    }

    fn backup(&self) -> anyhow::Result<types::ClusterBackup> {
        crate::backup::of(
            &self.state.snapshot(),
            &self.secrets,
            &self.registry.cluster_id(),
        )
    }

    fn net_paths(&self) -> anyhow::Result<types::NetPaths> {
        let own = self.registry.own_id()?;
        let paths = if self.tun.borrow().is_some() {
            let chosen = self.net_paths.lock().expect("paths lock").clone();
            self.subnets
                .borrow()
                .keys()
                .filter(|id| **id != own)
                .map(|id| {
                    (
                        *id.as_bytes(),
                        chosen.get(id).copied().unwrap_or(types::PeerPath::Iroh),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let relayed = self
            .net_relay
            .lock()
            .expect("relay lock")
            .iter()
            .filter(|(_, state)| state.relayed)
            .map(|(id, state)| (*id.as_bytes(), state.warning))
            .collect();
        Ok((paths, relayed))
    }

    fn verify_removal(&self, removal: &AnyRemoval) -> anyhow::Result<PublicKey> {
        self.registry.verify_new_removal(removal)
    }

    async fn remove_node(&self, removal: &AnyRemoval) -> anyhow::Result<bool> {
        self.registry.remove_any(removal).await
    }

    async fn nodes(&self) -> anyhow::Result<Vec<NodeRegistryEntry>> {
        self.registry.list_nodes().await
    }

    async fn node_status(&self) -> anyhow::Result<Vec<NodeStatusEntry>> {
        let nodes = self.registry.list_nodes().await?;
        let mut names = self.registry.names().await?;
        let snapshot = self.state.snapshot();
        let health = self.health.lock().expect("tracker lock is not poisoned");
        Ok(nodes
            .into_iter()
            .map(|entry| {
                let id = PublicKey::from_bytes(&entry.node_id).ok();
                NodeStatusEntry {
                    state: snapshot
                        .node_states
                        .get(&entry.node_id)
                        .map_or_else(Default::default, |info| info.state),
                    name: id.and_then(|id| names.remove(&id)),
                    liveness: id.map_or(types::Liveness::Suspect, |id| health.liveness(id)),
                    entry,
                }
            })
            .collect())
    }

    async fn submit_operation(&self, operation: &SignedOperation) -> anyhow::Result<OpHash> {
        // Not a rule of the state: two nodes could take conflicting
        // deployments at the same time. The nodes cope with that.
        let (_, content) = operation.verify()?;
        let snapshot = self.state.snapshot();
        let conflict = crate::net::ports::conflict(&snapshot, &content)
            .or_else(|| crate::ingress::conflict(&snapshot, &content));
        if let Some(conflict) = conflict {
            anyhow::bail!("{conflict}");
        }
        self.state.submit(operation).await
    }

    fn operation_status(&self, hash: OpHash) -> OperationStatus {
        match self.state.snapshot().outcomes.get(&hash) {
            None => OperationStatus::Unknown,
            Some(Outcome::Applied) => OperationStatus::Applied,
            Some(Outcome::Conflict { current }) => OperationStatus::Conflict {
                current: current.map(|hash| hash.0),
            },
            Some(Outcome::Invalid { reason }) => OperationStatus::Invalid {
                reason: reason.clone(),
            },
        }
    }

    fn object_version(&self, object: &ObjectKey) -> (u64, bool) {
        let snapshot = self.state.snapshot();
        let (seq, live) = match object {
            ObjectKey::Deployment(root) => {
                if let Some(deployment) = snapshot.deployments.get(root) {
                    (deployment.seq, true)
                } else if let Some(tombstone) = snapshot.deleted_deployments.get(root) {
                    (tombstone.seq, false)
                } else {
                    (0, false)
                }
            }
            ObjectKey::Key(name) => match snapshot.keys.get(name) {
                // An expired token is as dead as a revoked one, and so is one
                // a retired root key minted.
                Some(key) => (
                    key.seq,
                    !key.revoked
                        && key.expires_at.is_none_or(|at| at > crate::power::now_ms())
                        && self.state.signed_by_current_root(&key.version),
                ),
                None => (0, false),
            },
            ObjectKey::Pin(container) => match snapshot.pins.get(container) {
                Some(pin) => (pin.seq, pin.pin.is_some()),
                None => (0, false),
            },
            // Live while the node is not `Active`.
            ObjectKey::NodeState(node) => match snapshot.node_states.get(node) {
                Some(info) => (info.seq, info.state != types::NodeState::Active),
                None => (0, false),
            },
            // Live once a generation exists.
            ObjectKey::SecretsKey => match snapshot.secrets_keys.values().map(|k| k.seq).max() {
                Some(seq) => (seq, true),
                None => (0, false),
            },
            ObjectKey::Upgrade => match &snapshot.upgrade {
                Some(upgrade) => (upgrade.seq, true),
                None => (0, false),
            },
            ObjectKey::ClusterConfig => match &snapshot.cluster_config {
                Some(config) => (config.seq, true),
                None => (0, false),
            },
            ObjectKey::OsUpdates => match &snapshot.os_updates {
                Some(info) => (info.seq, info.policy.is_some()),
                None => (0, false),
            },
            ObjectKey::Secret(path) => {
                if let Some(secret) = snapshot.secrets.get(path) {
                    (secret.seq, true)
                } else if let Some(tombstone) = snapshot.deleted_secrets.get(path) {
                    (tombstone.seq, false)
                } else {
                    (0, false)
                }
            }
        };
        // A refused operation took its `seq` too.
        let last = snapshot.last_seq.get(object).copied().unwrap_or(0);
        (seq.max(last), live)
    }

    fn deployments(&self) -> Vec<DeploymentInfo> {
        self.state
            .snapshot()
            .deployments
            .iter()
            .map(|(root, deployment)| DeploymentInfo {
                root: root.clone(),
                version: deployment.version.0,
                containers: deployment.containers.clone(),
                restarts: deployment.restarts,
            })
            .collect()
    }

    fn keys(&self) -> Vec<KeyEntry> {
        self.state
            .snapshot()
            .keys
            .iter()
            .map(|(name, key)| KeyEntry {
                name: name.clone(),
                key: key.key.clone(),
                rights: key.rights.clone(),
                spaces: key.spaces.clone(),
                expires_at: key.expires_at,
                revoked: key.revoked,
                revocation_id: key.revocation_id.clone(),
            })
            .collect()
    }

    fn kept_operations(&self, name: &str) -> anyhow::Result<Vec<OpHash>> {
        self.state.kept_operations(name)
    }

    async fn rotate_root(&self, rotation: &RootRotation) -> anyhow::Result<u64> {
        let sequence = self.registry.add_rotation(rotation).await?;
        self.state.refold();
        Ok(sequence)
    }

    fn root_signed_operations(&self) -> Vec<OpHash> {
        self.state.root_signed_operations()
    }

    fn root_sequence(&self) -> u64 {
        self.registry.root_chain().sequence
    }

    async fn containers(&self, space: Option<&SpacePath>) -> anyhow::Result<Vec<ContainerEntry>> {
        let snapshot = self.state.snapshot();
        let placements = self.placements.all().await?;
        let reports = self.registry.container_reports().await?;
        let names = self.registry.names().await?;
        let members = crate::health::member_ids(&self.registry).await?;
        let homes = crate::volumes::Homes::read(&self.registry).await?;
        let unplaced_reason = |container: &types::Container, replica: u32| {
            let pin = crate::scheduler::owner::effective_pin(&snapshot, container);
            if let Some(Err(reason)) = pin
                .as_ref()
                .map(|pin| crate::scheduler::owner::resolve_pin(pin, &members, &names))
            {
                return reason;
            }
            match homes.all_of(&container.path(), replica, &container.spec, None) {
                Some(nodes) => {
                    let nodes: Vec<String> = nodes
                        .iter()
                        .map(|node| names.get(node).cloned().unwrap_or_else(|| node.to_string()))
                        .collect();
                    crate::containers::waiting_for_data(&nodes)
                }
                None => crate::containers::NOT_ENOUGH_NODES.to_owned(),
            }
        };
        let mut entries = crate::containers::entries(
            &snapshot,
            &placements,
            &reports,
            &names,
            space,
            &unplaced_reason,
            &|node| {
                self.health
                    .lock()
                    .expect("tracker lock is not poisoned")
                    .liveness(node)
            },
        );
        for entry in &mut entries {
            entry.address_v6 = entry
                .address
                .map(|address| crate::net::v6::mirror(self.v6_prefix, address));
        }
        Ok(entries)
    }

    async fn rollout(&self, root: &SpacePath) -> anyhow::Result<Vec<types::RolloutEntry>> {
        let snapshot = self.state.snapshot();
        let Some(deployment) = snapshot.deployments.get(root) else {
            return Ok(Vec::new());
        };
        let versions: BTreeMap<ContainerPath, crate::rollout::Version> = deployment
            .containers
            .iter()
            .map(|container| {
                let version = crate::rollout::Version {
                    spec_hash: crate::reconciler::spec_hash(&container.spec),
                    restarts: deployment.restarts,
                };
                (container.path(), version)
            })
            .collect();
        let reports = self.registry.reports().await?;
        let mut replicas = Vec::new();
        for replica in self.containers(Some(root)).await? {
            // A deployment of a space below this one is not part of it.
            let Some(version) = versions.get(&replica.container) else {
                continue;
            };
            let node = replica
                .node
                .and_then(|node| PublicKey::from_bytes(&node).ok());
            let progress = crate::rollout::progress_of(
                &replica.container,
                replica.replica,
                node,
                *version,
                &reports,
            );
            replicas.push(types::RolloutEntry { replica, progress });
        }
        Ok(replicas)
    }

    async fn volumes(&self, space: Option<&SpacePath>) -> anyhow::Result<Vec<types::VolumeEntry>> {
        let mut entries = crate::volumes::entries(
            &self.state.snapshot(),
            &self.registry.reports().await?,
            &self.registry.reports().await?,
            &self.registry.names().await?,
        );
        entries.retain(|entry| {
            space.is_none_or(|space| crate::containers::within(&entry.container.space, space))
        });
        Ok(entries)
    }

    async fn remove_volume(
        &self,
        container: &ContainerPath,
        replica: u32,
        name: &str,
    ) -> anyhow::Result<()> {
        crate::volumes::remove(self, container, replica, name).await
    }

    async fn logs(
        &self,
        container: &ContainerPath,
        replica: u32,
        lines: u32,
    ) -> anyhow::Result<Vec<String>> {
        use n0_future::StreamExt;

        let id = self.running_here(container, replica).await?;
        let mut stream = self
            .runtime
            .stream_logs(&id)
            .await
            .map_err(|e| anyhow::anyhow!("Could not read the logs: {e}"))?;
        let keep = lines as usize;
        let mut tail = std::collections::VecDeque::with_capacity(keep.min(1024));
        while let Some(line) = stream.next().await {
            let line = line.map_err(|e| anyhow::anyhow!("Could not read the logs: {e}"))?;
            tail.push_back(line);
            if tail.len() > keep {
                tail.pop_front();
            }
        }
        Ok(tail.into())
    }

    async fn open_session(&self, request: &types::SessionRequest) -> anyhow::Result<UnixStream> {
        let id = match &request.kind {
            SessionKind::Logs { .. } | SessionKind::Exec { .. } => {
                self.running_here(&request.container, request.replica)
                    .await?
            }
            // The data may be here without its container.
            SessionKind::SaveVolume { .. } | SessionKind::RestoreVolume { .. } => {
                let path = &request.container;
                types::ContainerId::of(&path.space, &path.name, request.replica)
            }
        };
        let session = self
            .runtime
            .open_session(&id, &request.kind)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        session.set_nonblocking(true)?;
        Ok(UnixStream::from_std(session)?)
    }

    fn pin(&self, container: &ContainerPath) -> (Option<Pin>, Option<Pin>) {
        let snapshot = self.state.snapshot();
        let operator = snapshot
            .pins
            .get(container)
            .and_then(|info| info.pin.clone());
        let compose = snapshot
            .deployments
            .values()
            .flat_map(|deployment| &deployment.containers)
            .find(|c| c.path() == *container)
            .and_then(|c| c.spec.pin.clone());
        (operator, compose)
    }
}

/// The daemon's control socket: lets the CLI on the same machine ask the
/// running daemon, which holds the database exclusively. Each connection
/// carries one request and one response, both postcard-encoded.
///
/// Dropping it stops serving and removes the socket file.
pub struct ControlServer {
    path: PathBuf,
    task: JoinHandle<()>,
}

impl ControlServer {
    pub(crate) fn start(
        path: &Path,
        info: NodeInfo,
        cluster: impl Cluster,
    ) -> anyhow::Result<Self> {
        // A leftover socket from a daemon that did not shut down cleanly.
        // Only one daemon can hold the data dir's database, so it is not
        // in use.
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }

        let listener = UnixListener::bind(path)
            .with_context(|| format!("Failed to listen on {}", path.display()))?;
        // Only the user running the daemon may talk to it.
        std::fs::set_permissions(path, Permissions::from_mode(0o600))?;

        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let info = info.clone();
                        let cluster = cluster.clone();
                        tokio::spawn(async move {
                            if let Err(e) = serve(stream, &info, &cluster).await {
                                tracing::warn!(error = %e, "control request failed");
                            }
                        });
                    }
                    Err(e) => tracing::warn!(error = %e, "control socket accept failed"),
                }
            }
        });

        Ok(Self {
            path: path.to_owned(),
            task,
        })
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn serve(
    mut stream: UnixStream,
    info: &NodeInfo,
    cluster: &impl Cluster,
) -> anyhow::Result<()> {
    let mut bytes = Vec::new();
    tokio::time::timeout(
        REQUEST_TIMEOUT,
        (&mut stream)
            .take(MAX_REQUEST_BYTES + 1)
            .read_to_end(&mut bytes),
    )
    .await
    .map_err(|_| anyhow::anyhow!("control request timed out"))??;
    if bytes.len() as u64 > MAX_REQUEST_BYTES {
        anyhow::bail!("control request larger than 1 MiB");
    }

    let response = respond(postcard::from_bytes(&bytes)?, info, cluster).await;
    stream.write_all(&postcard::to_stdvec(&response)?).await?;
    Ok(())
}

/// Answers one request, from the control socket or over iroh (D0.1).
pub(crate) async fn respond(
    request: ControlRequest,
    info: &NodeInfo,
    cluster: &impl Cluster,
) -> ControlResponse {
    // These need only the registry, and must work during the first sync.
    if !matches!(
        request,
        ControlRequest::NodeInfo
            | ControlRequest::RemoveNode { .. }
            | ControlRequest::Nodes
            | ControlRequest::NodeStatus
    ) {
        cluster.ready().await;
    }
    match request {
        ControlRequest::NodeInfo => ControlResponse::NodeInfo {
            node_id: *info.node_id.as_bytes(),
            iroh_port: info.iroh_port,
            cluster_id: info.cluster_id.map(|id| *id.as_bytes()),
        },
        ControlRequest::RemoveNode { removal } => {
            match remove_node_of(info, cluster, &removal).await {
                Ok(node_id) => ControlResponse::NodeRemoved {
                    node_id: *node_id.as_bytes(),
                },
                // With its causes: "… not valid: It was not signed by the
                // cluster's root key".
                Err(e) => ControlResponse::Error {
                    message: format!("{e:#}"),
                },
            }
        }
        ControlRequest::Nodes => match cluster.nodes().await {
            Ok(nodes) => ControlResponse::Nodes { nodes },
            Err(e) => ControlResponse::Error {
                message: e.to_string(),
            },
        },
        ControlRequest::SubmitOperation { operation } => {
            let submitted = match SignedOperation::from_bytes(&operation) {
                Ok(operation) => cluster.submit_operation(&operation).await,
                Err(e) => Err(e),
            };
            match submitted {
                Ok(hash) => ControlResponse::OperationSubmitted { hash: hash.0 },
                Err(e) => ControlResponse::Error {
                    message: format!("{e:#}"),
                },
            }
        }
        ControlRequest::OperationStatus { hash } => ControlResponse::OperationStatus {
            status: cluster.operation_status(OpHash(hash)),
        },
        ControlRequest::ObjectVersion { object } => {
            let (seq, live) = cluster.object_version(&object);
            ControlResponse::ObjectVersion { seq, live }
        }
        ControlRequest::Deployments => ControlResponse::Deployments {
            deployments: cluster.deployments(),
        },
        ControlRequest::Keys => ControlResponse::Keys {
            keys: cluster.keys(),
        },
        ControlRequest::KeptOperations { name } => match cluster.kept_operations(&name) {
            Ok(hashes) => ControlResponse::KeptOperations {
                hashes: hashes.into_iter().map(|hash| hash.0).collect(),
            },
            Err(e) => ControlResponse::Error {
                message: e.to_string(),
            },
        },
        ControlRequest::RotateRoot { rotation } => {
            let rotated = match RootRotation::from_bytes(&rotation) {
                Ok(rotation) => cluster.rotate_root(&rotation).await,
                Err(e) => Err(e),
            };
            match rotated {
                Ok(sequence) => ControlResponse::RootRotated { sequence },
                Err(e) => ControlResponse::Error {
                    message: format!("{e:#}"),
                },
            }
        }
        ControlRequest::RootSignedOperations => ControlResponse::KeptOperations {
            hashes: cluster
                .root_signed_operations()
                .into_iter()
                .map(|hash| hash.0)
                .collect(),
        },
        ControlRequest::RootSequence => ControlResponse::RootSequence {
            last: cluster.root_sequence(),
        },
        ControlRequest::NodeStatus => match cluster.node_status().await {
            Ok(nodes) => ControlResponse::NodeStatus { nodes },
            Err(e) => ControlResponse::Error {
                message: e.to_string(),
            },
        },
        ControlRequest::Logs {
            container,
            replica,
            lines,
        } => match cluster.logs(&container, replica, lines).await {
            Ok(lines) => ControlResponse::Logs { lines },
            Err(e) => ControlResponse::Error {
                message: format!("{e:#}"),
            },
        },
        ControlRequest::Pin { container } => {
            let (operator, compose) = cluster.pin(&container);
            ControlResponse::Pin { operator, compose }
        }
        ControlRequest::Rollout { root } => match cluster.rollout(&root).await {
            Ok(replicas) => ControlResponse::Rollout { replicas },
            Err(e) => ControlResponse::Error {
                message: e.to_string(),
            },
        },
        ControlRequest::Containers { space } => match cluster.containers(space.as_ref()).await {
            Ok(containers) => ControlResponse::Containers { containers },
            Err(e) => ControlResponse::Error {
                message: e.to_string(),
            },
        },
        ControlRequest::NetPaths => match cluster.net_paths() {
            Ok((paths, relayed)) => ControlResponse::NetPaths { paths, relayed },
            Err(e) => ControlResponse::Error {
                message: e.to_string(),
            },
        },
        ControlRequest::SecretsKey => {
            let (generation, recipient) = cluster.secrets_key();
            ControlResponse::SecretsKey {
                generation,
                recipient,
            }
        }
        ControlRequest::Secrets { scope } => ControlResponse::Secrets {
            secrets: cluster.secrets(scope.as_ref()),
        },
        ControlRequest::Backup => {
            let json = cluster
                .backup()
                .and_then(|backup| Ok(serde_json::to_string_pretty(&backup)?));
            match json {
                Ok(json) => ControlResponse::Backup {
                    backup: types::BackupJson(json),
                },
                Err(e) => ControlResponse::Error {
                    message: format!("{e:#}"),
                },
            }
        }
        ControlRequest::AddBlob { path } => match cluster.add_blob(&path).await {
            Ok((hash, size)) => ControlResponse::BlobAdded { hash, size },
            Err(e) => ControlResponse::Error {
                message: format!("{e:#}"),
            },
        },
        ControlRequest::Upgrade => ControlResponse::Upgrade {
            upgrade: cluster.upgrade(),
        },
        ControlRequest::UpgradeStatus => match cluster.upgrade_status().await {
            Ok(nodes) => ControlResponse::UpgradeStatus { nodes },
            Err(e) => ControlResponse::Error {
                message: format!("{e:#}"),
            },
        },
        ControlRequest::OsUpdates => match cluster.os_updates().await {
            Ok(status) => ControlResponse::OsUpdates { status },
            Err(e) => ControlResponse::Error {
                message: format!("{e:#}"),
            },
        },
        ControlRequest::SystemLogs { unit, lines } => {
            match cluster.system_logs(unit, lines).await {
                Ok(lines) => ControlResponse::SystemLogs { lines },
                Err(e) => ControlResponse::Error {
                    message: format!("{e:#}"),
                },
            }
        }
        ControlRequest::ResetNode { statement } => {
            cluster.reset_node(statement).await;
            ControlResponse::ResetSent
        }
        ControlRequest::ClusterConfig => ControlResponse::ClusterConfig {
            config: cluster.cluster_config(),
        },
        ControlRequest::WakeNode { node } => match cluster.wake_node(node).await {
            Ok(()) => ControlResponse::WakeSent,
            Err(e) => ControlResponse::Error {
                message: format!("{e:#}"),
            },
        },
        ControlRequest::SleepNode { statement } => {
            cluster.sleep_node(statement).await;
            ControlResponse::SleepSent
        }
        ControlRequest::PowerStates => match cluster.power_states().await {
            Ok(reports) => ControlResponse::PowerStates { reports },
            Err(e) => ControlResponse::Error {
                message: format!("{e:#}"),
            },
        },
        ControlRequest::PendingNodes => match cluster.pending_nodes().await {
            Ok(nodes) => ControlResponse::PendingNodes { nodes },
            Err(e) => ControlResponse::Error {
                message: format!("{e:#}"),
            },
        },
        ControlRequest::AdmitNode { token } => match cluster.admit_node(&token).await {
            Ok(node_id) => ControlResponse::NodeAdmitted {
                node_id: *node_id.as_bytes(),
            },
            Err(e) => ControlResponse::Error {
                message: format!("{e:#}"),
            },
        },
        ControlRequest::Volumes { space } => match cluster.volumes(space.as_ref()).await {
            Ok(volumes) => ControlResponse::Volumes { volumes },
            Err(e) => ControlResponse::Error {
                message: format!("{e:#}"),
            },
        },
        ControlRequest::RemoveVolume {
            container,
            replica,
            name,
        } => match cluster.remove_volume(&container, replica, &name).await {
            Ok(()) => ControlResponse::VolumeRemoved,
            Err(e) => ControlResponse::Error {
                message: format!("{e:#}"),
            },
        },
    }
}

/// The secrets of `snapshot` in `scope` and the spaces below it (every
/// secret for `None`; cluster-wide ones only then), sorted by path.
fn secret_entries(
    snapshot: &state::Snapshot,
    scope: Option<&SpacePath>,
) -> Vec<types::SecretEntry> {
    snapshot
        .secrets
        .iter()
        .filter(|(path, _)| match (scope, &path.scope) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(scope), Some(space)) => {
                space == scope
                    || space
                        .as_str()
                        .strip_prefix(scope.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        })
        .map(|(path, info)| types::SecretEntry {
            path: path.clone(),
            generation: info.generation,
            version: info.version.0,
        })
        .collect()
}

async fn remove_node_of(
    info: &NodeInfo,
    cluster: &impl Cluster,
    removal: &[u8],
) -> anyhow::Result<PublicKey> {
    let removal = AnyRemoval::from_bytes(removal)?;
    let node_id = cluster.verify_removal(&removal)?;
    // The node would shut down before its removal reached the others.
    if node_id == info.node_id {
        anyhow::bail!("A node cannot remove itself. Run this on another node of the cluster.");
    }
    if !cluster.remove_node(&removal).await? {
        anyhow::bail!("Node {node_id} is not a member of the cluster.");
    }
    tracing::info!(%node_id, "removing node from the cluster");
    Ok(node_id)
}

/// Asks the daemon listening on `path` for its node's id and iroh port.
pub async fn node_info(path: &Path) -> anyhow::Result<NodeInfo> {
    match request(path, &ControlRequest::NodeInfo).await? {
        ControlResponse::NodeInfo {
            node_id,
            iroh_port,
            cluster_id,
        } => Ok(NodeInfo {
            node_id: PublicKey::from_bytes(&node_id)?,
            iroh_port,
            cluster_id: cluster_id.map(ClusterId::from_bytes),
        }),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` to remove another node from the
/// cluster, and returns the node it removed.
pub async fn remove_node(path: &Path, removal: &NodeRemoval) -> anyhow::Result<PublicKey> {
    remove_node_any(path, &AnyRemoval::Root(removal.clone())).await
}

/// Like [`remove_node`], for a removal by the root key or a delegated key.
pub async fn remove_node_any(path: &Path, removal: &AnyRemoval) -> anyhow::Result<PublicKey> {
    let request_ = ControlRequest::RemoveNode {
        removal: removal.to_bytes()?,
    };
    match request(path, &request_).await? {
        ControlResponse::NodeRemoved { node_id } => Ok(PublicKey::from_bytes(&node_id)?),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the members of the cluster.
/// The members with names and liveness, from the daemon listening on
/// `path` (D9.3).
pub async fn node_status(path: &Path) -> anyhow::Result<Vec<NodeStatusEntry>> {
    match request(path, &ControlRequest::NodeStatus).await? {
        ControlResponse::NodeStatus { nodes } => Ok(nodes),
        response => unexpected(response),
    }
}

pub async fn nodes(path: &Path) -> anyhow::Result<Vec<NodeRegistryEntry>> {
    match request(path, &ControlRequest::Nodes).await? {
        ControlResponse::Nodes { nodes } => Ok(nodes),
        response => unexpected(response),
    }
}

/// Hands a signed operation to the daemon listening on `path`, which stores
/// it in the state document. Returns its hash.
pub async fn submit_operation(path: &Path, operation: &SignedOperation) -> anyhow::Result<OpHash> {
    let request_ = ControlRequest::SubmitOperation {
        operation: operation.to_bytes(),
    };
    match request(path, &request_).await? {
        ControlResponse::OperationSubmitted { hash } => Ok(OpHash(hash)),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` what became of an operation.
pub async fn operation_status(path: &Path, hash: OpHash) -> anyhow::Result<OperationStatus> {
    match request(path, &ControlRequest::OperationStatus { hash: hash.0 }).await? {
        ControlResponse::OperationStatus { status } => Ok(status),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for an object's `seq` and whether it
/// is live.
pub async fn object_version(path: &Path, object: ObjectKey) -> anyhow::Result<(u64, bool)> {
    match request(path, &ControlRequest::ObjectVersion { object }).await? {
        ControlResponse::ObjectVersion { seq, live } => Ok((seq, live)),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the live deployments, sorted by
/// root.
pub async fn deployments(path: &Path) -> anyhow::Result<Vec<DeploymentInfo>> {
    match request(path, &ControlRequest::Deployments).await? {
        ControlResponse::Deployments { mut deployments } => {
            deployments.sort_by(|a, b| a.root.cmp(&b.root));
            Ok(deployments)
        }
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` where the replicas in `space` run
/// (D8.6).
pub async fn containers(
    path: &Path,
    space: Option<SpacePath>,
) -> anyhow::Result<Vec<ContainerEntry>> {
    match request(path, &ControlRequest::Containers { space }).await? {
        ControlResponse::Containers { containers } => Ok(containers),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the newest generation of the
/// secrets key and its recipient (D10.3).
pub async fn secrets_key(path: &Path) -> anyhow::Result<(u32, Option<String>)> {
    match request(path, &ControlRequest::SecretsKey).await? {
        ControlResponse::SecretsKey {
            generation,
            recipient,
        } => Ok((generation, recipient)),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the secrets in `scope`, names
/// only (D10.3).
pub async fn secrets(
    path: &Path,
    scope: Option<SpacePath>,
) -> anyhow::Result<Vec<types::SecretEntry>> {
    match request(path, &ControlRequest::Secrets { scope }).await? {
        ControlResponse::Secrets { secrets } => Ok(secrets),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` to import `file`, which must lie
/// in its `incoming/` folder, into its blob store (D12.2).
pub async fn add_blob(path: &Path, file: &Path) -> anyhow::Result<([u8; 32], u64)> {
    let add = ControlRequest::AddBlob {
        path: file.display().to_string(),
    };
    match request(path, &add).await? {
        ControlResponse::BlobAdded { hash, size } => Ok((hash, size)),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for each member's version report
/// (D12.4).
pub async fn upgrade_status(path: &Path) -> anyhow::Result<Vec<types::VersionEntry>> {
    match request(path, &ControlRequest::UpgradeStatus).await? {
        ControlResponse::UpgradeStatus { nodes } => Ok(nodes),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` how orchester-os updates itself
/// (D19.8).
pub async fn os_updates(path: &Path) -> anyhow::Result<types::OsUpdateStatus> {
    match request(path, &ControlRequest::OsUpdates).await? {
        ControlResponse::OsUpdates { status } => Ok(status),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for its machine's journal (D19.10).
pub async fn system_logs(
    path: &Path,
    unit: Option<String>,
    lines: u32,
) -> anyhow::Result<Vec<String>> {
    match request(path, &ControlRequest::SystemLogs { unit, lines }).await? {
        ControlResponse::SystemLogs { lines } => Ok(lines),
        response => unexpected(response),
    }
}

/// Hands the daemon listening on `path` an admin's reset request (D19.10).
pub async fn reset_node(path: &Path, statement: Vec<u8>) -> anyhow::Result<()> {
    match request(path, &ControlRequest::ResetNode { statement }).await? {
        ControlResponse::ResetSent => Ok(()),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` to wake `node` (D14.5).
pub async fn wake_node(path: &Path, node: [u8; 32]) -> anyhow::Result<()> {
    match request(path, &ControlRequest::WakeNode { node }).await? {
        ControlResponse::WakeSent => Ok(()),
        response => unexpected(response),
    }
}

/// Hands the daemon listening on `path` a sleep request (D14.5).
pub async fn sleep_node(path: &Path, statement: Vec<u8>) -> anyhow::Result<()> {
    match request(path, &ControlRequest::SleepNode { statement }).await? {
        ControlResponse::SleepSent => Ok(()),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the members' power reports
/// (D14.5).
pub async fn power_states(path: &Path) -> anyhow::Result<Vec<types::PowerReport>> {
    match request(path, &ControlRequest::PowerStates).await? {
        ControlResponse::PowerStates { reports } => Ok(reports),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the machines that wait for
/// approval (D19.3).
pub async fn pending_nodes(path: &Path) -> anyhow::Result<Vec<types::PendingEntry>> {
    match request(path, &ControlRequest::PendingNodes).await? {
        ControlResponse::PendingNodes { nodes } => Ok(nodes),
        response => unexpected(response),
    }
}

/// Hands the daemon listening on `path` a join token for a waiting machine
/// (D19.3).
pub async fn admit_node(path: &Path, token: String) -> anyhow::Result<PublicKey> {
    match request(path, &ControlRequest::AdmitNode { token }).await? {
        ControlResponse::NodeAdmitted { node_id } => Ok(PublicKey::from_bytes(&node_id)?),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the applied cluster config
/// (D14.3).
pub async fn cluster_config(path: &Path) -> anyhow::Result<Option<types::ClusterConfig>> {
    match request(path, &ControlRequest::ClusterConfig).await? {
        ControlResponse::ClusterConfig { config } => Ok(config),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the published upgrade (D12.2).
pub async fn upgrade(path: &Path) -> anyhow::Result<Option<types::UpgradeEntry>> {
    match request(path, &ControlRequest::Upgrade).await? {
        ControlResponse::Upgrade { upgrade } => Ok(upgrade),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` which path its overlay traffic
/// takes to each peer (D6.7).
pub async fn net_paths(path: &Path) -> anyhow::Result<types::NetPaths> {
    match request(path, &ControlRequest::NetPaths).await? {
        ControlResponse::NetPaths { paths, relayed } => Ok((paths, relayed)),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the last `lines` lines of a
/// replica it runs (D8.9).
pub async fn logs(
    path: &Path,
    container: ContainerPath,
    replica: u32,
    lines: u32,
) -> anyhow::Result<Vec<String>> {
    let request_ = ControlRequest::Logs {
        container,
        replica,
        lines,
    };
    match request(path, &request_).await? {
        ControlResponse::Logs { lines } => Ok(lines),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` which volumes hold data.
pub async fn volumes(
    path: &Path,
    space: Option<SpacePath>,
) -> anyhow::Result<Vec<types::VolumeEntry>> {
    match request(path, &ControlRequest::Volumes { space }).await? {
        ControlResponse::Volumes { volumes } => Ok(volumes),
        response => unexpected(response),
    }
}

/// Has the daemon listening on `path` delete the data of a volume it holds.
pub async fn remove_volume(
    path: &Path,
    container: ContainerPath,
    replica: u32,
    name: String,
) -> anyhow::Result<()> {
    let request_ = ControlRequest::RemoveVolume {
        container,
        replica,
        name,
    };
    match request(path, &request_).await? {
        ControlResponse::VolumeRemoved => Ok(()),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` how a container is pinned: the
/// operator's pin and the one in `compose.rhai` (D8.7).
pub async fn pin(
    path: &Path,
    container: ContainerPath,
) -> anyhow::Result<(Option<Pin>, Option<Pin>)> {
    match request(path, &ControlRequest::Pin { container }).await? {
        ControlResponse::Pin { operator, compose } => Ok((operator, compose)),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the delegated keys, sorted by
/// name.
pub async fn keys(path: &Path) -> anyhow::Result<Vec<KeyEntry>> {
    match request(path, &ControlRequest::Keys).await? {
        ControlResponse::Keys { mut keys } => {
            keys.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(keys)
        }
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the applied operations signed
/// with the token of the delegated key `name`.
pub async fn kept_operations(path: &Path, name: &str) -> anyhow::Result<Vec<OpHash>> {
    let request_ = ControlRequest::KeptOperations {
        name: name.to_owned(),
    };
    match request(path, &request_).await? {
        ControlResponse::KeptOperations { hashes } => Ok(hashes.into_iter().map(OpHash).collect()),
        response => unexpected(response),
    }
}

/// Hands a root rotation to the daemon listening on `path`, which stores it
/// if the current root key signed it; returns its sequence.
pub async fn rotate_root(path: &Path, rotation: &RootRotation) -> anyhow::Result<u64> {
    let request_ = ControlRequest::RotateRoot {
        rotation: rotation.to_bytes()?,
    };
    match request(path, &request_).await? {
        ControlResponse::RootRotated { sequence } => Ok(sequence),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the applied operations the
/// current root key signed.
pub async fn root_signed_operations(path: &Path) -> anyhow::Result<Vec<OpHash>> {
    match request(path, &ControlRequest::RootSignedOperations).await? {
        ControlResponse::KeptOperations { hashes } => Ok(hashes.into_iter().map(OpHash).collect()),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the sequence of the last root
/// rotation it follows.
pub async fn root_sequence(path: &Path) -> anyhow::Result<u64> {
    match request(path, &ControlRequest::RootSequence).await? {
        ControlResponse::RootSequence { last } => Ok(last),
        response => unexpected(response),
    }
}

fn unexpected<T>(response: ControlResponse) -> anyhow::Result<T> {
    match response {
        ControlResponse::Error { message } => Err(anyhow::anyhow!(message)),
        response => anyhow::bail!("Unexpected answer from the daemon: {response:?}"),
    }
}

/// Sends a request to the daemon listening on `path`.
pub async fn request(path: &Path, request: &ControlRequest) -> anyhow::Result<ControlResponse> {
    let mut stream = UnixStream::connect(path).await.map_err(|e| match e.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused => anyhow::anyhow!(
            "The orchester daemon is not running on this machine. Start it with `orchester daemon`."
        ),
        _ => anyhow::Error::new(e).context("Could not connect to the orchester daemon"),
    })?;
    stream.write_all(&postcard::to_stdvec(request)?).await?;
    // Closing our side tells the daemon the request is complete.
    stream.shutdown().await?;

    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    Ok(postcard::from_bytes(&bytes)?)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        Cluster, ControlServer, MAX_REQUEST_BYTES, deployments, node_info, nodes, object_version,
        operation_status, remove_node, request, submit_operation,
    };
    use crate::cluster_id::ClusterId;
    use crate::node_info::NodeInfo;
    use crate::removal::{AnyRemoval, NodeRemoval, RemovalClaims};
    use crate::signed::tests::root_key;
    use iroh::{PublicKey, SecretKey};
    use ssh_key::PrivateKey;
    use state::{Hlc, OpHash, Operation, SignedOperation, sign_with};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, LazyLock, Mutex};
    use types::{
        ControlRequest, ControlResponse, DeploymentInfo, KeyEntry, NodeRegistryEntry, ObjectKey,
        OperationStatus,
    };

    pub(crate) const CLUSTER: ClusterId = ClusterId::from_bytes([3; 16]);
    pub(crate) static ROOT_KEY: LazyLock<PrivateKey> = LazyLock::new(root_key);

    /// A cluster that knows one other node and records removals and
    /// submitted operations.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct FakeCluster(Arc<Mutex<Vec<PublicKey>>>, Arc<Mutex<Vec<Vec<u8>>>>);

    impl Cluster for FakeCluster {
        fn verify_removal(&self, removal: &AnyRemoval) -> anyhow::Result<PublicKey> {
            removal.verify_for(
                &[ROOT_KEY.public_key().clone()],
                &Default::default(),
                CLUSTER,
            )
        }

        async fn remove_node(&self, removal: &AnyRemoval) -> anyhow::Result<bool> {
            let node_id = self.verify_removal(removal)?;
            if node_id != other_node() {
                return Ok(false);
            }
            self.0.lock().unwrap().push(node_id);
            Ok(true)
        }

        async fn nodes(&self) -> anyhow::Result<Vec<NodeRegistryEntry>> {
            Ok(vec![NodeRegistryEntry {
                node_id: *other_node().as_bytes(),
                capabilities: vec!["containerd".to_owned()],
                addrs: vec!["10.0.0.1:11204".parse().unwrap()],
            }])
        }

        async fn node_status(&self) -> anyhow::Result<Vec<types::NodeStatusEntry>> {
            Ok(self
                .nodes()
                .await?
                .into_iter()
                .map(|entry| types::NodeStatusEntry {
                    entry,
                    name: Some("other".to_owned()),
                    liveness: types::Liveness::Alive,
                    state: types::NodeState::Active,
                })
                .collect())
        }

        async fn submit_operation(&self, operation: &SignedOperation) -> anyhow::Result<OpHash> {
            self.1.lock().unwrap().push(operation.to_bytes());
            Ok(operation.hash())
        }

        fn operation_status(&self, hash: OpHash) -> OperationStatus {
            let known = self
                .1
                .lock()
                .unwrap()
                .iter()
                .any(|bytes| SignedOperation::from_bytes(bytes).unwrap().hash() == hash);
            if known {
                OperationStatus::Applied
            } else {
                OperationStatus::Unknown
            }
        }

        fn object_version(&self, object: &ObjectKey) -> (u64, bool) {
            match object {
                ObjectKey::Deployment(root) if root.as_str() == "my-app" => (3, true),
                ObjectKey::Deployment(_)
                | ObjectKey::Key(_)
                | ObjectKey::Pin(_)
                | ObjectKey::NodeState(_)
                | ObjectKey::SecretsKey
                | ObjectKey::Secret(_)
                | ObjectKey::Upgrade
                | ObjectKey::ClusterConfig
                | ObjectKey::OsUpdates => (0, false),
            }
        }

        fn deployments(&self) -> Vec<DeploymentInfo> {
            ["zeta", "alpha"]
                .into_iter()
                .map(|root| DeploymentInfo {
                    root: root.parse().unwrap(),
                    version: [1; 32],
                    containers: Vec::new(),
                    restarts: 0,
                })
                .collect()
        }

        fn keys(&self) -> Vec<KeyEntry> {
            Vec::new()
        }

        fn kept_operations(&self, _name: &str) -> anyhow::Result<Vec<OpHash>> {
            Ok(Vec::new())
        }

        async fn rotate_root(
            &self,
            _rotation: &crate::rotation::RootRotation,
        ) -> anyhow::Result<u64> {
            anyhow::bail!("not in this test")
        }

        fn root_signed_operations(&self) -> Vec<OpHash> {
            Vec::new()
        }

        fn root_sequence(&self) -> u64 {
            0
        }

        async fn containers(
            &self,
            _space: Option<&types::SpacePath>,
        ) -> anyhow::Result<Vec<types::ContainerEntry>> {
            Ok(Vec::new())
        }

        async fn rollout(
            &self,
            _root: &types::SpacePath,
        ) -> anyhow::Result<Vec<types::RolloutEntry>> {
            Ok(Vec::new())
        }

        fn pin(
            &self,
            _container: &types::ContainerPath,
        ) -> (Option<types::Pin>, Option<types::Pin>) {
            (None, None)
        }

        async fn logs(
            &self,
            _container: &types::ContainerPath,
            _replica: u32,
            _lines: u32,
        ) -> anyhow::Result<Vec<String>> {
            anyhow::bail!("not in this test")
        }

        async fn volumes(
            &self,
            _space: Option<&types::SpacePath>,
        ) -> anyhow::Result<Vec<types::VolumeEntry>> {
            Ok(Vec::new())
        }

        async fn remove_volume(
            &self,
            _container: &types::ContainerPath,
            _replica: u32,
            _name: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not in this test")
        }

        fn net_paths(&self) -> anyhow::Result<types::NetPaths> {
            Ok((Vec::new(), Vec::new()))
        }

        fn secrets_key(&self) -> (u32, Option<String>) {
            (0, None)
        }

        fn secrets(&self, _scope: Option<&types::SpacePath>) -> Vec<types::SecretEntry> {
            Vec::new()
        }

        fn backup(&self) -> anyhow::Result<types::ClusterBackup> {
            anyhow::bail!("not in this test")
        }

        async fn add_blob(&self, _path: &str) -> anyhow::Result<([u8; 32], u64)> {
            anyhow::bail!("no blob store")
        }

        fn upgrade(&self) -> Option<types::UpgradeEntry> {
            None
        }

        async fn upgrade_status(&self) -> anyhow::Result<Vec<types::VersionEntry>> {
            Ok(Vec::new())
        }

        async fn os_updates(&self) -> anyhow::Result<types::OsUpdateStatus> {
            anyhow::bail!("no registry")
        }

        async fn system_logs(
            &self,
            _unit: Option<String>,
            _lines: u32,
        ) -> anyhow::Result<Vec<String>> {
            anyhow::bail!("no helper")
        }

        async fn reset_node(&self, _statement: Vec<u8>) {}

        fn cluster_config(&self) -> Option<types::ClusterConfig> {
            None
        }

        async fn wake_node(&self, _node: [u8; 32]) -> anyhow::Result<()> {
            Ok(())
        }

        async fn sleep_node(&self, _statement: Vec<u8>) {}

        async fn power_states(&self) -> anyhow::Result<Vec<types::PowerReport>> {
            Ok(Vec::new())
        }

        async fn pending_nodes(&self) -> anyhow::Result<Vec<types::PendingEntry>> {
            Ok(Vec::new())
        }

        async fn admit_node(&self, _token: &str) -> anyhow::Result<PublicKey> {
            anyhow::bail!("not a real cluster")
        }
    }

    impl crate::client::SessionAuthority for FakeCluster {
        fn root_chain(&self) -> crate::rotation::RootChain {
            crate::rotation::RootChain {
                current: ROOT_KEY.public_key().clone(),
                retired: Vec::new(),
                sequence: 0,
                followed: Vec::new(),
            }
        }

        fn revoked(&self) -> std::collections::BTreeSet<Vec<u8>> {
            Default::default()
        }
    }

    fn operation(padding: usize) -> SignedOperation {
        let deploy = Operation::Redeploy {
            root: "my-app".parse().unwrap(),
            seq: 4,
        };
        sign_with(&ROOT_KEY, &deploy, vec![0; padding], Hlc::default())
    }

    fn removal_of(key: &PrivateKey, node_id: PublicKey) -> NodeRemoval {
        NodeRemoval::sign(key, &RemovalClaims::new(CLUSTER, node_id))
    }

    fn other_node() -> PublicKey {
        SecretKey::from_bytes(&[8; 32]).public()
    }

    fn test_info() -> NodeInfo {
        NodeInfo {
            node_id: SecretKey::from_bytes(&[7; 32]).public(),
            iroh_port: 11204,
            cluster_id: Some(CLUSTER),
        }
    }

    #[tokio::test]
    async fn answers_node_info_requests() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let info = test_info();
        let _server = ControlServer::start(&path, info.clone(), FakeCluster::default()).unwrap();

        let response = request(&path, &ControlRequest::NodeInfo).await.unwrap();

        assert_eq!(
            response,
            ControlResponse::NodeInfo {
                node_id: *info.node_id.as_bytes(),
                iroh_port: info.iroh_port,
                cluster_id: Some([3; 16]),
            }
        );
    }

    #[tokio::test]
    async fn node_info_returns_what_the_daemon_serves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let info = test_info();
        let _server = ControlServer::start(&path, info.clone(), FakeCluster::default()).unwrap();

        assert_eq!(node_info(&path).await.unwrap(), info);
    }

    #[tokio::test]
    async fn socket_is_only_accessible_by_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let _server = ControlServer::start(&path, test_info(), FakeCluster::default()).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn replaces_a_leftover_socket_and_removes_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        std::fs::write(&path, b"").unwrap();

        let server = ControlServer::start(&path, test_info(), FakeCluster::default()).unwrap();
        request(&path, &ControlRequest::NodeInfo).await.unwrap();
        drop(server);

        assert!(!path.exists());
    }

    #[tokio::test]
    async fn lists_the_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let _server = ControlServer::start(&path, test_info(), FakeCluster::default()).unwrap();

        let listed = nodes(&path).await.unwrap();

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].node_id, *other_node().as_bytes());
        assert_eq!(listed[0].capabilities, ["containerd"]);
    }

    #[tokio::test]
    async fn removes_another_node() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let cluster = FakeCluster::default();
        let _server = ControlServer::start(&path, test_info(), cluster.clone()).unwrap();

        let removed = remove_node(&path, &removal_of(&ROOT_KEY, other_node()))
            .await
            .unwrap();

        assert_eq!(removed, other_node());
        assert_eq!(*cluster.0.lock().unwrap(), vec![other_node()]);
    }

    #[tokio::test]
    async fn refuses_to_remove_an_unknown_node_or_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let info = test_info();
        let _server = ControlServer::start(&path, info.clone(), FakeCluster::default()).unwrap();

        let unknown = SecretKey::from_bytes(&[9; 32]).public();
        let error = remove_node(&path, &removal_of(&ROOT_KEY, unknown))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not a member"));

        let error = remove_node(&path, &removal_of(&ROOT_KEY, info.node_id))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("cannot remove itself"));
    }

    #[tokio::test]
    async fn refuses_a_removal_not_signed_by_the_root_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let cluster = FakeCluster::default();
        let _server = ControlServer::start(&path, test_info(), cluster.clone()).unwrap();

        let forged = removal_of(&root_key(), other_node());
        assert!(remove_node(&path, &forged).await.is_err());
        assert!(cluster.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn submits_an_operation_and_reports_its_status() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let cluster = FakeCluster::default();
        let _server = ControlServer::start(&path, test_info(), cluster.clone()).unwrap();
        let operation = operation(0);

        let hash = submit_operation(&path, &operation).await.unwrap();

        assert_eq!(hash, operation.hash());
        assert_eq!(*cluster.1.lock().unwrap(), vec![operation.to_bytes()]);
        assert_eq!(
            operation_status(&path, hash).await.unwrap(),
            OperationStatus::Applied
        );
        assert_eq!(
            operation_status(&path, OpHash([9; 32])).await.unwrap(),
            OperationStatus::Unknown
        );
        let object = ObjectKey::Deployment("my-app".parse().unwrap());
        assert_eq!(object_version(&path, object).await.unwrap(), (3, true));
        let roots: Vec<_> = deployments(&path)
            .await
            .unwrap()
            .into_iter()
            .map(|deployment| deployment.root.to_string())
            .collect();
        assert_eq!(roots, ["alpha", "zeta"]);
    }

    #[tokio::test]
    async fn a_request_larger_than_the_limit_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let cluster = FakeCluster::default();
        let _server = ControlServer::start(&path, test_info(), cluster.clone()).unwrap();
        let encoded = |operation: &SignedOperation| {
            postcard::to_stdvec(&ControlRequest::SubmitOperation {
                operation: operation.to_bytes(),
            })
            .unwrap()
            .len()
        };
        // An operation whose request is exactly 1 MiB still goes through.
        let mut padding = MAX_REQUEST_BYTES as usize - encoded(&operation(0));
        while encoded(&operation(padding)) > MAX_REQUEST_BYTES as usize {
            padding -= 1;
        }
        let largest = operation(padding);
        assert_eq!(encoded(&largest), 1024 * 1024);
        submit_operation(&path, &largest).await.unwrap();

        let too_large = operation(padding + 1);
        assert_eq!(encoded(&too_large), 1024 * 1024 + 1);
        assert!(submit_operation(&path, &too_large).await.is_err());
        assert_eq!(cluster.1.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_silent_client_is_dropped() {
        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let _server = ControlServer::start(&path, test_info(), FakeCluster::default()).unwrap();

        // Connect, send nothing, and keep our side open.
        let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
        let mut buffer = [0; 1];
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            tokio::io::AsyncReadExt::read(&mut stream, &mut buffer),
        )
        .await;

        assert_eq!(
            read.expect("the server closes the connection within 6 s")
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn request_fails_without_a_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");

        let error = request(&path, &ControlRequest::NodeInfo).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "The orchester daemon is not running on this machine. Start it with `orchester daemon`."
        );
    }

    #[tokio::test]
    async fn request_fails_if_nothing_listens_on_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        // A socket file left behind by a daemon that did not clean up.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());

        let error = request(&path, &ControlRequest::NodeInfo).await.unwrap_err();

        assert!(error.to_string().contains("not running"));
    }
}
