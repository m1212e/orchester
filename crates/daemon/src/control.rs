use anyhow::Context;
use iroh::PublicKey;
use std::fs::Permissions;
use std::future::Future;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;
use types::{ControlRequest, ControlResponse, NodeRegistryEntry};

use crate::cluster_id::ClusterId;
use crate::node_info::NodeInfo;
use crate::node_registry::NodeRegistry;
use crate::removal::NodeRemoval;

/// Requests are small; anything larger is not from our CLI.
const MAX_REQUEST_BYTES: u64 = 16 * 1024;
/// How long a client may take to send its request. Our CLI sends it at
/// once; a client that stays silent must not hold a task forever.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The changes to the cluster the control socket can make.
pub(crate) trait Cluster: Clone + Send + Sync + 'static {
    /// Checks that the root key signed the removal for this cluster and
    /// returns the node it removes.
    fn verify_removal(&self, removal: &NodeRemoval) -> anyhow::Result<PublicKey>;
    /// Returns false if the node is not a member.
    fn remove_node(
        &self,
        removal: &NodeRemoval,
    ) -> impl Future<Output = anyhow::Result<bool>> + Send;
    /// The members of the cluster.
    fn nodes(&self) -> impl Future<Output = anyhow::Result<Vec<NodeRegistryEntry>>> + Send;
}

impl Cluster for NodeRegistry {
    fn verify_removal(&self, removal: &NodeRemoval) -> anyhow::Result<PublicKey> {
        NodeRegistry::verify_removal(self, removal)
    }

    async fn remove_node(&self, removal: &NodeRemoval) -> anyhow::Result<bool> {
        self.remove(removal).await
    }

    async fn nodes(&self) -> anyhow::Result<Vec<NodeRegistryEntry>> {
        self.list_nodes().await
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
            .take(MAX_REQUEST_BYTES)
            .read_to_end(&mut bytes),
    )
    .await
    .map_err(|_| anyhow::anyhow!("control request timed out"))??;

    let response = match postcard::from_bytes(&bytes)? {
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
                Err(e) => ControlResponse::Error {
                    message: e.to_string(),
                },
            }
        }
        ControlRequest::Nodes => match cluster.nodes().await {
            Ok(nodes) => ControlResponse::Nodes { nodes },
            Err(e) => ControlResponse::Error {
                message: e.to_string(),
            },
        },
    };

    stream.write_all(&postcard::to_stdvec(&response)?).await?;
    Ok(())
}

async fn remove_node_of(
    info: &NodeInfo,
    cluster: &impl Cluster,
    removal: &[u8],
) -> anyhow::Result<PublicKey> {
    let removal = NodeRemoval::from_bytes(removal)?;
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
    let request_ = ControlRequest::RemoveNode {
        removal: removal.to_bytes()?,
    };
    match request(path, &request_).await? {
        ControlResponse::NodeRemoved { node_id } => Ok(PublicKey::from_bytes(&node_id)?),
        response => unexpected(response),
    }
}

/// Asks the daemon listening on `path` for the members of the cluster.
pub async fn nodes(path: &Path) -> anyhow::Result<Vec<NodeRegistryEntry>> {
    match request(path, &ControlRequest::Nodes).await? {
        ControlResponse::Nodes { nodes } => Ok(nodes),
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
async fn request(path: &Path, request: &ControlRequest) -> anyhow::Result<ControlResponse> {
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
mod tests {
    use super::{Cluster, ControlServer, node_info, nodes, remove_node, request};
    use crate::cluster_id::ClusterId;
    use crate::node_info::NodeInfo;
    use crate::removal::{NodeRemoval, RemovalClaims};
    use crate::signed::tests::root_key;
    use iroh::{PublicKey, SecretKey};
    use ssh_key::PrivateKey;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, LazyLock, Mutex};
    use types::{ControlRequest, ControlResponse, NodeRegistryEntry};

    const CLUSTER: ClusterId = ClusterId::from_bytes([3; 16]);
    static ROOT_KEY: LazyLock<PrivateKey> = LazyLock::new(root_key);

    /// A cluster that knows one other node and records removals.
    #[derive(Debug, Clone, Default)]
    struct FakeCluster(Arc<Mutex<Vec<PublicKey>>>);

    impl Cluster for FakeCluster {
        fn verify_removal(&self, removal: &NodeRemoval) -> anyhow::Result<PublicKey> {
            removal.verify_for(ROOT_KEY.public_key(), CLUSTER)
        }

        async fn remove_node(&self, removal: &NodeRemoval) -> anyhow::Result<bool> {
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
