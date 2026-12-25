//! The `orchester/client/0` protocol (D0.1): management over iroh, for
//! admins and CI runners without SSH access to any node.
//!
//! A client dials a node, presents a short-lived [`Session`] on the first
//! stream, signed by the root key or by a delegated key with its token, and
//! then sends one [`ControlRequest`] per stream. The session only
//! authenticates the transport: every change it carries is still a signed
//! statement the node checks on its own. What each request needs is
//! [`access`].

use anyhow::Context;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use serde::{Deserialize, Serialize};
use ssh_key::{PublicKey, SshSig};
use std::collections::BTreeSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use types::{ControlRequest, ControlResponse, SpacePath};

use crate::cluster_id::ClusterId;
use crate::control::{Cluster, respond};
use crate::limit::ConnectionLimit;
use crate::node_info::NodeInfo;
use crate::rotation::RootChain;

/// ALPN of the client protocol. Open to everyone: the session decides.
pub const ALPN: &[u8] = b"orchester/client/0";
/// The longest a session may be valid.
pub const MAX_SESSION: Duration = Duration::from_secs(60 * 60);
/// The `sshsig` namespace of sessions.
pub const SESSION_NAMESPACE: &str = "orchester-session";
/// How far the client's clock may be ahead of the node's.
const CLOCK_SKEW: Duration = Duration::from_secs(5 * 60);
/// A session is small; anything larger is not from our CLI.
const MAX_SESSION_BYTES: usize = 64 * 1024;
/// Requests may carry a deploy, as on the control socket.
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// The largest answer a client reads: lists of deployments, containers and
/// logs grow with the cluster.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
/// How long a client may take to present its session.
const SESSION_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a client may take to send a request once it opened its stream.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a running session's key is checked again.
const CHECK_SESSIONS: Duration = Duration::from_secs(30);
/// How many clients a node serves at once.
const MAX_CLIENTS: usize = 32;

/// What the signer of a session vouches for: that this client, for a short
/// while, speaks for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionClaims {
    pub cluster_id: ClusterId,
    /// The iroh node id of the client's (ephemeral) endpoint.
    pub client_id: [u8; 32],
    /// Seconds since the Unix epoch.
    pub expires_at: u64,
}

/// A session as the client presents it on its first stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    /// Postcard [`SessionClaims`].
    pub claims: Vec<u8>,
    /// The delegation token of the signing key; empty for the root key.
    pub token: Vec<u8>,
    /// PEM `sshsig` over `claims`, namespace [`SESSION_NAMESPACE`].
    pub signature: String,
}

/// Who holds a verified session.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionHolder {
    /// The key that signed the session.
    pub signer: PublicKey,
    /// Its delegation token; empty for the root key.
    pub token: Vec<u8>,
    /// Seconds since the Unix epoch.
    pub expires_at: u64,
}

impl SessionHolder {
    fn is_root(&self) -> bool {
        self.token.is_empty()
    }

    /// Whether the key may still speak for the cluster: its token may have
    /// been revoked, or the root key rotated, since the session opened.
    fn still_valid(
        &self,
        root: &PublicKey,
        revoked: &BTreeSet<Vec<u8>>,
        now: u64,
    ) -> Result<(), String> {
        let valid = if self.is_root() {
            self.signer.key_data() == root.key_data()
        } else {
            state::auth::check_session_token(&self.token, root, &self.signer, now)
                .is_ok_and(|ids| !ids.iter().any(|id| revoked.contains(id)))
        };
        if valid {
            Ok(())
        } else {
            Err("The key of this session is not valid any more".to_owned())
        }
    }
}

impl Session {
    /// A session from claims and a signature made over them (by the SSH
    /// agent or a key file).
    pub fn new(claims: &SessionClaims, token: Vec<u8>, signature: &SshSig) -> anyhow::Result<Self> {
        Ok(Self {
            claims: postcard::to_stdvec(claims)?,
            token,
            signature: signature.to_pem(ssh_key::LineEnding::LF)?,
        })
    }

    /// The bytes a session's signer signs.
    pub fn claim_bytes(claims: &SessionClaims) -> anyhow::Result<Vec<u8>> {
        Ok(postcard::to_stdvec(claims)?)
    }

    /// Signs a session with a private key at hand.
    #[cfg(any(test, feature = "test-util"))]
    pub fn sign(key: &ssh_key::PrivateKey, token: Vec<u8>, claims: &SessionClaims) -> Self {
        let bytes = Self::claim_bytes(claims).unwrap();
        let signature = SshSig::sign(
            key,
            SESSION_NAMESPACE,
            crate::signed::SIGNATURE_HASH,
            &bytes,
        )
        .unwrap();
        Self::new(claims, token, &signature).unwrap()
    }

    pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        Ok(postcard::to_stdvec(self)?)
    }

    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        postcard::from_bytes(bytes).context("Not a valid session")
    }

    /// Checks the session for a client with the node id `remote` at `now`
    /// (seconds since the Unix epoch) and returns its signer.
    pub fn verify(
        &self,
        chain: &RootChain,
        revoked: &BTreeSet<Vec<u8>>,
        cluster_id: ClusterId,
        remote: iroh::PublicKey,
        now: u64,
    ) -> anyhow::Result<PublicKey> {
        Ok(self
            .verify_holder(chain, revoked, cluster_id, remote, now)?
            .signer)
    }

    fn verify_holder(
        &self,
        chain: &RootChain,
        revoked: &BTreeSet<Vec<u8>>,
        cluster_id: ClusterId,
        remote: iroh::PublicKey,
        now: u64,
    ) -> anyhow::Result<SessionHolder> {
        const NOT_SIGNED: &str = "The session is not signed by the root key or a delegated key";
        let signature =
            SshSig::from_pem(&self.signature).map_err(|_| anyhow::anyhow!(NOT_SIGNED))?;
        let signer = PublicKey::from(signature.public_key().clone());
        signer
            .verify(SESSION_NAMESPACE, &self.claims, &signature)
            .map_err(|_| anyhow::anyhow!(NOT_SIGNED))?;
        if self.token.is_empty() {
            anyhow::ensure!(signer.key_data() == chain.current.key_data(), NOT_SIGNED);
        } else {
            let ids = state::auth::check_session_token(&self.token, &chain.current, &signer, now)
                .map_err(|_| anyhow::anyhow!(NOT_SIGNED))?;
            anyhow::ensure!(!ids.iter().any(|id| revoked.contains(id)), NOT_SIGNED);
        }
        // Only read once the signature checked out.
        let claims: SessionClaims =
            postcard::from_bytes(&self.claims).context("The session's claims are not valid")?;
        anyhow::ensure!(
            claims.cluster_id == cluster_id,
            "The session is for another cluster"
        );
        anyhow::ensure!(
            claims.client_id == *remote.as_bytes(),
            "The session is for another client"
        );
        anyhow::ensure!(now <= claims.expires_at, "The session has expired");
        anyhow::ensure!(
            claims.expires_at <= now + (MAX_SESSION + CLOCK_SKEW).as_secs(),
            "The session is valid for longer than an hour"
        );
        Ok(SessionHolder {
            signer,
            token: self.token.clone(),
            expires_at: claims.expires_at,
        })
    }
}

/// What a request needs over iroh (Part III, "Control requests over iroh").
#[derive(Debug, Clone, PartialEq)]
pub enum Access {
    /// Any valid session.
    AnySession,
    /// A delegated session's token must grant `right` for `space` (all
    /// spaces for `None`).
    Right {
        right: &'static str,
        space: Option<SpacePath>,
    },
    /// Only on the node's control socket.
    LocalOnly,
}

/// What `request` needs over iroh. No `_` arm: every new request must be
/// classified here.
pub fn access(request: &ControlRequest) -> Access {
    match request {
        // Read-only cluster metadata every member holds anyway.
        ControlRequest::NodeInfo
        | ControlRequest::Nodes
        | ControlRequest::OperationStatus { .. }
        | ControlRequest::ObjectVersion { .. }
        | ControlRequest::Deployments
        | ControlRequest::Keys
        | ControlRequest::KeptOperations { .. }
        | ControlRequest::RootSignedOperations
        | ControlRequest::RootSequence
        | ControlRequest::NodeStatus
        | ControlRequest::Containers { .. }
        | ControlRequest::Pin { .. }
        | ControlRequest::NetPaths
        | ControlRequest::SecretsKey
        // Names only, never values.
        | ControlRequest::Secrets { .. }
        | ControlRequest::Upgrade
        | ControlRequest::UpgradeStatus
        | ControlRequest::ClusterConfig
        | ControlRequest::PowerStates
        | ControlRequest::PendingNodes
        | ControlRequest::Volumes { .. }
        | ControlRequest::OsUpdates
        | ControlRequest::Rollout { .. } => Access::AnySession,
        // The journal says a lot about a machine; a wake costs power on
        // another one.
        ControlRequest::SystemLogs { .. } | ControlRequest::WakeNode { .. } => Access::Right {
            right: "nodes",
            space: None,
        },
        // Names a path on the node's disk; holds every secret.
        ControlRequest::AddBlob { .. } | ControlRequest::Backup => Access::LocalOnly,
        // Container output can hold secrets, and a volume deleted is gone.
        ControlRequest::Logs { container, .. }
        | ControlRequest::RemoveVolume { container, .. } => Access::Right {
            right: "deploy",
            space: Some(container.space.clone()),
        },
        // The payload carries its own signature, checked as over SSH.
        ControlRequest::RemoveNode { .. }
        | ControlRequest::SubmitOperation { .. }
        | ControlRequest::RotateRoot { .. }
        | ControlRequest::SleepNode { .. }
        | ControlRequest::ResetNode { .. }
        | ControlRequest::AdmitNode { .. } => Access::AnySession,
    }
}

/// Whether the session's holder may make a request that needs `access`, at
/// `now` (seconds since the Unix epoch). The error is the message the
/// client gets.
pub fn check_access(
    access: &Access,
    holder: &SessionHolder,
    root: &PublicKey,
    now: u64,
) -> Result<(), String> {
    match access {
        Access::LocalOnly => {
            Err("This request is only served on the node's control socket".to_owned())
        }
        Access::AnySession => Ok(()),
        Access::Right { .. } if holder.is_root() => Ok(()),
        Access::Right { right, space } => {
            let time = state::Hlc {
                wall_ms: now.saturating_mul(1000),
                logical: 0,
            };
            state::auth::token_allows(
                &holder.token,
                root,
                &holder.signer,
                right,
                space.as_ref(),
                time,
            )
            .map_err(|_| {
                let space = space
                    .as_ref()
                    .map_or_else(|| "all spaces".to_owned(), |space| space.to_string());
                format!("This request needs the right {right} for {space}")
            })
        }
    }
}

/// What the client protocol needs to check sessions on top of answering
/// requests.
pub(crate) trait SessionAuthority: Cluster {
    /// The root keys the node follows.
    fn root_chain(&self) -> RootChain;
    /// The revocation ids of the current snapshot.
    fn revoked(&self) -> BTreeSet<Vec<u8>>;
}

impl SessionAuthority for crate::node::Node {
    fn root_chain(&self) -> RootChain {
        self.registry.root_chain()
    }

    fn revoked(&self) -> BTreeSet<Vec<u8>> {
        self.registry.revoked()
    }
}

/// Serves `orchester/client/0`.
#[derive(Debug, Clone)]
pub(crate) struct ClientProtocol<C> {
    pub(crate) info: NodeInfo,
    pub(crate) cluster: C,
    pub(crate) limit: ConnectionLimit,
    /// Its streams are sessions with containers, not requests.
    pub(crate) sessions: bool,
}

impl<C> ClientProtocol<C> {
    pub(crate) fn new(info: NodeInfo, cluster: C) -> Self {
        Self {
            info,
            cluster,
            limit: ConnectionLimit::new(MAX_CLIENTS),
            sessions: false,
        }
    }

    /// Serves `orchester/session/0`.
    pub(crate) fn for_sessions(info: NodeInfo, cluster: C) -> Self {
        Self {
            sessions: true,
            ..Self::new(info, cluster)
        }
    }
}

/// Seconds since the Unix epoch.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

async fn write_response(send: &mut SendStream, response: &ControlResponse) -> anyhow::Result<()> {
    send.write_all(&postcard::to_stdvec(response)?).await?;
    send.finish()?;
    Ok(())
}

impl<C: SessionAuthority> ClientProtocol<C> {
    /// Reads and verifies the session on the first stream; answers it.
    async fn open_session(&self, connection: &Connection) -> anyhow::Result<SessionHolder> {
        let deadline = tokio::time::Instant::now() + SESSION_TIMEOUT;
        const LATE: &str = "the client did not present a session in time";
        let (mut send, mut recv) = tokio::time::timeout_at(deadline, connection.accept_bi())
            .await
            .map_err(|_| anyhow::anyhow!(LATE))??;
        let checked = async {
            let bytes = recv.read_to_end(MAX_SESSION_BYTES).await?;
            let session = Session::from_bytes(&bytes)?;
            let cluster_id = self
                .info
                .cluster_id
                .ok_or_else(|| anyhow::anyhow!("This node is not part of a cluster"))?;
            session.verify_holder(
                &self.cluster.root_chain(),
                &self.cluster.revoked(),
                cluster_id,
                connection.remote_id(),
                now_secs(),
            )
        };
        match tokio::time::timeout_at(deadline, checked).await {
            Ok(Ok(holder)) => {
                write_response(&mut send, &self.node_info()).await?;
                Ok(holder)
            }
            Ok(Err(e)) => {
                let message = format!("{e:#}");
                let _ = write_response(
                    &mut send,
                    &ControlResponse::Error {
                        message: message.clone(),
                    },
                )
                .await;
                Err(anyhow::anyhow!(message))
            }
            Err(_) => anyhow::bail!(LATE),
        }
    }

    fn node_info(&self) -> ControlResponse {
        ControlResponse::NodeInfo {
            node_id: *self.info.node_id.as_bytes(),
            iroh_port: self.info.iroh_port,
            cluster_id: self.info.cluster_id.map(|id| *id.as_bytes()),
        }
    }

    /// Answers one request on its own stream.
    async fn serve_request(
        &self,
        holder: &SessionHolder,
        mut send: SendStream,
        mut recv: RecvStream,
    ) -> anyhow::Result<()> {
        let bytes = tokio::time::timeout(REQUEST_TIMEOUT, recv.read_to_end(MAX_REQUEST_BYTES))
            .await
            .map_err(|_| anyhow::anyhow!("the request timed out"))??;
        let request: ControlRequest = postcard::from_bytes(&bytes)?;
        // The revoked keys are part of the state.
        self.cluster.ready().await;
        let root = self.cluster.root_chain().current;
        let now = now_secs();
        let allowed = holder
            .still_valid(&root, &self.cluster.revoked(), now)
            .and_then(|()| check_access(&access(&request), holder, &root, now));
        let response = match allowed {
            Ok(()) => respond(request, &self.info, &self.cluster).await,
            Err(message) => ControlResponse::Error { message },
        };
        write_response(&mut send, &response).await
    }

    /// Runs one session with a container on its own stream, as long as the
    /// client's key may.
    async fn serve_session(
        &self,
        holder: &SessionHolder,
        mut send: SendStream,
        mut recv: RecvStream,
    ) -> anyhow::Result<()> {
        let request = crate::sessions::receive_request(&mut recv).await?;
        self.cluster.ready().await;
        let root = self.cluster.root_chain().current;
        let now = now_secs();
        let allowed = (now <= holder.expires_at)
            .then_some(())
            .ok_or_else(|| "The session has expired".to_owned())
            .and_then(|()| self.check_holder(holder))
            .and_then(|()| check_access(&crate::sessions::access(&request), holder, &root, now));
        if let Err(message) = allowed {
            crate::sessions::refuse(&mut send, message).await?;
        } else {
            let revoked = async {
                loop {
                    tokio::time::sleep(CHECK_SESSIONS).await;
                    if let Err(message) = self.check_holder(holder) {
                        return message;
                    }
                }
            };
            let session = crate::sessions::run(&self.cluster, &request, &mut recv, &mut send);
            tokio::select! {
                ended = session => ended?,
                message = revoked => tracing::info!("ended a session: {message}"),
            }
        }
        send.finish()?;
        // Dropping the stream would discard what is still on its way.
        let _ = send.stopped().await;
        Ok(())
    }

    fn check_holder(&self, holder: &SessionHolder) -> Result<(), String> {
        let root = self.cluster.root_chain().current;
        holder.still_valid(&root, &self.cluster.revoked(), now_secs())
    }

    async fn serve(&self, connection: &Connection) {
        let holder = match self.open_session(connection).await {
            Ok(holder) => holder,
            Err(e) => {
                tracing::debug!(from = %connection.remote_id(), error = %e, "refused a client session");
                connection.close(3u32.into(), b"bad session");
                return;
            }
        };
        let left = Duration::from_secs(holder.expires_at.saturating_sub(now_secs()));
        let expiry = tokio::time::sleep(left);
        tokio::pin!(expiry);
        loop {
            tokio::select! {
                // A session with a container may go on; no other begins.
                _ = &mut expiry, if !self.sessions => {
                    connection.close(4u32.into(), b"session expired");
                    return;
                }
                stream = connection.accept_bi() => match stream {
                    Ok((send, recv)) => {
                        let this = self.clone();
                        let holder = holder.clone();
                        tokio::spawn(async move {
                            let served = match this.sessions {
                                true => this.serve_session(&holder, send, recv).await,
                                false => this.serve_request(&holder, send, recv).await,
                            };
                            if let Err(e) = served {
                                tracing::debug!(error = %e, "client request failed");
                            }
                        });
                    }
                    // The client closed the connection.
                    Err(_) => return,
                }
            }
        }
    }
}

impl<C: SessionAuthority + std::fmt::Debug> ProtocolHandler for ClientProtocol<C> {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let Some(_permit) = self.limit.try_enter() else {
            connection.close(2u32.into(), b"busy");
            return Ok(());
        };
        self.serve(&connection).await;
        Ok(())
    }
}

/// How long a client waits for a node to accept its connection and session.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a client waits for the answer to one request.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the CLI's sessions are valid.
pub const CLIENT_SESSION: Duration = Duration::from_secs(10 * 60);

/// A connection to a node over `orchester/client/0`, with a session
/// presented (D0.2). It lives in this crate, not in the CLI's, so that the
/// in-process tests of `testkit` can use it too.
#[derive(Debug)]
pub struct IrohClient {
    endpoint: iroh::Endpoint,
    connection: Connection,
    node: NodeInfo,
}

impl IrohClient {
    /// Binds an ephemeral endpoint (fresh node id, any port), dials `node`,
    /// and presents the session `sign` makes for the endpoint's id.
    pub async fn connect(
        config: &orchester_config::AppConfig,
        node: iroh::EndpointAddr,
        cluster_id: ClusterId,
        sign: impl FnOnce(&SessionClaims) -> anyhow::Result<Session>,
    ) -> anyhow::Result<Self> {
        Self::connect_to(ALPN, config, node, cluster_id, sign).await
    }

    /// [`connect`](Self::connect), for [`open_session`](Self::open_session)
    /// instead of requests.
    pub async fn connect_for_sessions(
        config: &orchester_config::AppConfig,
        node: iroh::EndpointAddr,
        cluster_id: ClusterId,
        sign: impl FnOnce(&SessionClaims) -> anyhow::Result<Session>,
    ) -> anyhow::Result<Self> {
        Self::connect_to(crate::sessions::ALPN, config, node, cluster_id, sign).await
    }

    async fn connect_to(
        alpn: &[u8],
        config: &orchester_config::AppConfig,
        node: iroh::EndpointAddr,
        cluster_id: ClusterId,
        sign: impl FnOnce(&SessionClaims) -> anyhow::Result<Session>,
    ) -> anyhow::Result<Self> {
        let (endpoint, connection) = dial(alpn, config, node).await?;
        match Self::open(&endpoint, &connection, cluster_id, sign).await {
            Ok(node) => Ok(Self {
                endpoint,
                connection,
                node,
            }),
            Err(e) => {
                endpoint.close().await;
                Err(e)
            }
        }
    }

    async fn open(
        endpoint: &iroh::Endpoint,
        connection: &Connection,
        cluster_id: ClusterId,
        sign: impl FnOnce(&SessionClaims) -> anyhow::Result<Session>,
    ) -> anyhow::Result<NodeInfo> {
        let session = sign(&SessionClaims {
            cluster_id,
            client_id: *endpoint.id().as_bytes(),
            expires_at: now_secs() + CLIENT_SESSION.as_secs(),
        })?;
        let answer =
            tokio::time::timeout(CONNECT_TIMEOUT, exchange(connection, &session.to_bytes()?))
                .await
                .context("Timed out presenting the session")??;
        match answer {
            ControlResponse::NodeInfo {
                node_id,
                iroh_port,
                cluster_id,
            } => Ok(NodeInfo {
                node_id: iroh::PublicKey::from_bytes(&node_id)?,
                iroh_port,
                cluster_id: cluster_id.map(ClusterId::from_bytes),
            }),
            ControlResponse::Error { message } => {
                Err(anyhow::anyhow!(message).context("The node refused the session"))
            }
            answer => anyhow::bail!("Unexpected answer from the node: {answer:?}"),
        }
    }

    /// The node this client is connected to, as it described itself.
    pub fn node(&self) -> &NodeInfo {
        &self.node
    }

    /// Sends one request on its own stream and returns the answer.
    pub async fn request(&self, request: &ControlRequest) -> anyhow::Result<ControlResponse> {
        tokio::time::timeout(
            ANSWER_TIMEOUT,
            exchange(&self.connection, &postcard::to_stdvec(request)?),
        )
        .await
        .context("Timed out waiting for the node's answer")?
    }

    /// Opens a session with a container on its own stream.
    pub async fn open_session(
        &self,
        request: &types::SessionRequest,
    ) -> anyhow::Result<(SendStream, RecvStream)> {
        let (mut send, recv) = self.connection.open_bi().await?;
        volume::wire::send(&mut send, request).await?;
        Ok((send, recv))
    }

    /// Closes the connection and the endpoint.
    pub async fn close(self) {
        self.connection.close(0u32.into(), b"bye");
        self.endpoint.close().await;
    }
}

/// Connects to `node` from a fresh endpoint. iroh asks all its addresses at
/// once and takes the first answer. A private address of the node may belong
/// to another node where the client is; if that one answers, the addresses are
/// tried one by one.
async fn dial(
    alpn: &[u8],
    config: &orchester_config::AppConfig,
    node: iroh::EndpointAddr,
) -> anyhow::Result<(iroh::Endpoint, Connection)> {
    let error = match dial_once(alpn, config, node.clone()).await {
        Ok(connected) => return Ok(connected),
        Err(e) => e,
    };
    // Without any answer they were all tried already.
    if node.addrs.len() > 1 && !error.is::<tokio::time::error::Elapsed>() {
        for address in node.addrs {
            let node = iroh::EndpointAddr::from_parts(node.id, [address]);
            if let Ok(connected) = dial_once(alpn, config, node).await {
                return Ok(connected);
            }
        }
    }
    Err(error)
}

/// A fresh endpoint each time: an endpoint remembers a node's addresses.
async fn dial_once(
    alpn: &[u8],
    config: &orchester_config::AppConfig,
    node: iroh::EndpointAddr,
) -> anyhow::Result<(iroh::Endpoint, Connection)> {
    let endpoint = crate::endpoint_builder(config)
        .secret_key(iroh::SecretKey::generate())
        .bind()
        .await?;
    let connected = tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(node, alpn)).await;
    let error = match connected {
        Ok(Ok(connection)) => return Ok((endpoint, connection)),
        Ok(Err(e)) => anyhow::Error::new(e).context("Could not connect to the node"),
        Err(e) => anyhow::Error::new(e).context("Timed out connecting to the node"),
    };
    endpoint.close().await;
    Err(error)
}

/// Sends `bytes` on a new bi stream and reads the answer.
async fn exchange(connection: &Connection, bytes: &[u8]) -> anyhow::Result<ControlResponse> {
    let (mut send, mut recv) = connection.open_bi().await?;
    send.write_all(bytes).await?;
    send.finish()?;
    Ok(postcard::from_bytes(
        &recv.read_to_end(MAX_RESPONSE_BYTES).await?,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::tests::{CLUSTER, FakeCluster, ROOT_KEY};
    use crate::signed::tests::{delegated, root_key};
    use iroh::endpoint::presets;
    use iroh::protocol::Router;
    use iroh::{Endpoint, SecretKey};

    const NOW: u64 = 2_000_000_000;

    fn client() -> iroh::PublicKey {
        SecretKey::from_bytes(&[5; 32]).public()
    }

    fn chain() -> RootChain {
        RootChain {
            current: ROOT_KEY.public_key().clone(),
            retired: Vec::new(),
            sequence: 0,
            followed: Vec::new(),
        }
    }

    fn claims(expires_at: u64) -> SessionClaims {
        SessionClaims {
            cluster_id: CLUSTER,
            client_id: *client().as_bytes(),
            expires_at,
        }
    }

    fn verify(session: &Session) -> anyhow::Result<PublicKey> {
        session.verify(&chain(), &BTreeSet::new(), CLUSTER, client(), NOW)
    }

    #[test]
    fn a_session_of_the_root_key_verifies() {
        let session = Session::sign(&ROOT_KEY, Vec::new(), &claims(NOW + 600));

        let signer = verify(&session).unwrap();

        assert_eq!(signer.key_data(), ROOT_KEY.public_key().key_data());
        // Another key without a token does not.
        let stranger = Session::sign(&root_key(), Vec::new(), &claims(NOW + 600));
        assert_eq!(
            verify(&stranger).unwrap_err().to_string(),
            "The session is not signed by the root key or a delegated key"
        );
        // Nor a session for another cluster.
        let mut other = claims(NOW + 600);
        other.cluster_id = ClusterId::from_bytes([9; 16]);
        let other = Session::sign(&ROOT_KEY, Vec::new(), &other);
        assert_eq!(
            verify(&other).unwrap_err().to_string(),
            "The session is for another cluster"
        );
    }

    #[test]
    fn a_session_of_a_delegated_key_verifies_with_its_token() {
        let (key, token) = delegated(&ROOT_KEY, "right(\"deploy\");\nspace_prefix(\"ci\");");
        let session = Session::sign(&key, token.clone(), &claims(NOW + 600));

        let signer = verify(&session).unwrap();
        assert_eq!(signer.key_data(), key.public_key().key_data());

        // Revoked, held by another key, or minted by another root: refused.
        let ids =
            state::auth::check_session_token(&token, ROOT_KEY.public_key(), &signer, NOW).unwrap();
        let revoked = ids.into_iter().collect();
        assert!(
            session
                .verify(&chain(), &revoked, CLUSTER, client(), NOW)
                .is_err()
        );
        let thief = Session::sign(&root_key(), token, &claims(NOW + 600));
        assert!(verify(&thief).is_err());
        let (key, foreign) = delegated(&root_key(), "right(\"deploy\");");
        assert!(verify(&Session::sign(&key, foreign, &claims(NOW + 600))).is_err());
        // An expired token does not open a session.
        let (key, expired) = delegated(
            &ROOT_KEY,
            "right(\"deploy\");\ncheck if time($t), $t <= 2001-01-01T00:00:00Z;",
        );
        assert!(verify(&Session::sign(&key, expired, &claims(NOW + 600))).is_err());
    }

    #[test]
    fn a_session_for_another_client_id_is_refused() {
        let session = Session::sign(&ROOT_KEY, Vec::new(), &claims(NOW + 600));
        let other = SecretKey::from_bytes(&[6; 32]).public();

        let error = session
            .verify(&chain(), &BTreeSet::new(), CLUSTER, other, NOW)
            .unwrap_err();

        assert_eq!(error.to_string(), "The session is for another client");
    }

    #[test]
    fn an_expired_or_too_long_session_is_refused() {
        let expired = Session::sign(&ROOT_KEY, Vec::new(), &claims(NOW - 1));
        assert_eq!(
            verify(&expired).unwrap_err().to_string(),
            "The session has expired"
        );

        let longest = NOW + 3600 + 300;
        assert!(verify(&Session::sign(&ROOT_KEY, Vec::new(), &claims(longest))).is_ok());
        let too_long = Session::sign(&ROOT_KEY, Vec::new(), &claims(longest + 1));
        assert_eq!(
            verify(&too_long).unwrap_err().to_string(),
            "The session is valid for longer than an hour"
        );
    }

    #[test]
    fn access_follows_the_table() {
        assert_eq!(access(&ControlRequest::Deployments), Access::AnySession);
        assert_eq!(
            access(&ControlRequest::SubmitOperation {
                operation: Vec::new()
            }),
            Access::AnySession
        );
        // Secret names and generations, never values (D10.3).
        assert_eq!(access(&ControlRequest::SecretsKey), Access::AnySession);
        assert_eq!(access(&ControlRequest::Upgrade), Access::AnySession);
        assert_eq!(access(&ControlRequest::UpgradeStatus), Access::AnySession);
        assert_eq!(access(&ControlRequest::ClusterConfig), Access::AnySession);
        assert_eq!(access(&ControlRequest::PowerStates), Access::AnySession);
        assert_eq!(
            access(&ControlRequest::SleepNode { statement: vec![] }),
            Access::AnySession
        );
        assert_eq!(
            access(&ControlRequest::ResetNode { statement: vec![] }),
            Access::AnySession
        );
        assert_eq!(
            access(&ControlRequest::WakeNode { node: [0; 32] }),
            Access::Right {
                right: "nodes",
                space: None
            }
        );
        assert_eq!(
            access(&ControlRequest::AddBlob {
                path: "/tmp/x".to_owned()
            }),
            Access::LocalOnly
        );
        assert_eq!(
            access(&ControlRequest::Secrets { scope: None }),
            Access::AnySession
        );

        let space: SpacePath = "my-app".parse().unwrap();
        let needs_deploy = Access::Right {
            right: "deploy",
            space: Some(space.clone()),
        };
        assert_eq!(
            access(&ControlRequest::Logs {
                container: types::ContainerPath::new(space.clone(), "web"),
                replica: 0,
                lines: 100,
            }),
            needs_deploy
        );
        let root = ROOT_KEY.public_key();
        let (key, token) = delegated(&ROOT_KEY, "right(\"pin\");\nall_spaces(true);");
        let holder = SessionHolder {
            signer: key.public_key().clone(),
            token,
            expires_at: NOW + 600,
        };
        assert_eq!(
            check_access(&needs_deploy, &holder, root, NOW).unwrap_err(),
            "This request needs the right deploy for my-app"
        );
        // A token that grants it passes, and so does the root key.
        let (key, token) = delegated(&ROOT_KEY, "right(\"deploy\");\nspace_prefix(\"my-app\");");
        let granted = SessionHolder {
            signer: key.public_key().clone(),
            token,
            expires_at: NOW + 600,
        };
        assert!(check_access(&needs_deploy, &granted, root, NOW).is_ok());
        let root_holder = SessionHolder {
            signer: root.clone(),
            token: Vec::new(),
            expires_at: NOW + 600,
        };
        assert!(check_access(&needs_deploy, &root_holder, root, NOW).is_ok());
        assert_eq!(
            check_access(&Access::LocalOnly, &root_holder, root, NOW).unwrap_err(),
            "This request is only served on the node's control socket"
        );
        // All spaces needed, one granted.
        let all = Access::Right {
            right: "deploy",
            space: None,
        };
        assert_eq!(
            check_access(&all, &granted, root, NOW).unwrap_err(),
            "This request needs the right deploy for all spaces"
        );
    }

    #[test]
    fn system_logs_need_the_nodes_right() {
        let needed = access(&ControlRequest::SystemLogs {
            unit: None,
            lines: 200,
        });
        let holder = |code: &str| {
            let (key, token) = delegated(&ROOT_KEY, code);
            SessionHolder {
                signer: key.public_key().clone(),
                token,
                expires_at: NOW + 600,
            }
        };
        let check = |code: &str| check_access(&needed, &holder(code), ROOT_KEY.public_key(), NOW);

        assert!(check("right(\"nodes\");\nall_spaces(true);").is_ok());
        assert_eq!(
            check("right(\"deploy\");\nall_spaces(true);").unwrap_err(),
            "This request needs the right nodes for all spaces"
        );
        assert!(check("right(\"nodes\");\nspace_prefix(\"ci\");").is_err());
    }

    async fn endpoint() -> Endpoint {
        Endpoint::builder(presets::N0)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap()
    }

    async fn serving_node() -> Router {
        let endpoint = endpoint().await;
        let info = NodeInfo {
            node_id: endpoint.id(),
            iroh_port: 0,
            cluster_id: Some(CLUSTER),
        };
        Router::builder(endpoint)
            .accept(ALPN, ClientProtocol::new(info, FakeCluster::default()))
            .spawn()
    }

    #[tokio::test]
    async fn a_stranger_without_a_session_gets_nothing() {
        let node = serving_node().await;
        let stranger = endpoint().await;
        let connection = stranger
            .connect(node.endpoint().addr(), ALPN)
            .await
            .unwrap();

        let answer = exchange(&connection, b"garbage").await;
        assert!(
            matches!(answer, Ok(ControlResponse::Error { .. }) | Err(_)),
            "{answer:?}"
        );
        let request = postcard::to_stdvec(&ControlRequest::Nodes).unwrap();
        let nodes = tokio::time::timeout(Duration::from_secs(5), exchange(&connection, &request))
            .await
            .expect("the node does not keep the connection open");
        assert!(nodes.is_err(), "{nodes:?}");
        let closed = connection.closed().await;
        assert!(closed.to_string().contains("bad session"), "{closed}");
    }

    #[tokio::test]
    async fn a_client_with_a_session_is_served() {
        let node = serving_node().await;
        let client = endpoint().await;
        let connection = client.connect(node.endpoint().addr(), ALPN).await.unwrap();
        let session = Session::sign(
            &ROOT_KEY,
            Vec::new(),
            &SessionClaims {
                cluster_id: CLUSTER,
                client_id: *client.id().as_bytes(),
                expires_at: now_secs() + 600,
            },
        );

        let opened = exchange(&connection, &session.to_bytes().unwrap())
            .await
            .unwrap();
        assert!(
            matches!(opened, ControlResponse::NodeInfo { .. }),
            "{opened:?}"
        );
        let request = postcard::to_stdvec(&ControlRequest::Nodes).unwrap();
        let nodes = exchange(&connection, &request).await.unwrap();
        assert!(matches!(nodes, ControlResponse::Nodes { ref nodes } if nodes.len() == 1));
    }

    #[tokio::test]
    async fn a_client_finds_its_node_though_another_has_the_same_address() {
        let nodes = [serving_node().await, serving_node().await];
        let addresses = nodes.each_ref().map(|node| {
            let port = node.endpoint().bound_sockets()[0].port();
            iroh::TransportAddr::Ip(([127, 0, 0, 1], port).into())
        });

        // One of the two answers later than the other.
        for node in nodes.iter().cycle().take(10) {
            let id = node.endpoint().id();
            let client = IrohClient::connect(
                &orchester_config::AppConfig::default(),
                iroh::EndpointAddr::from_parts(id, addresses.clone()),
                CLUSTER,
                |claims| Ok(Session::sign(&ROOT_KEY, Vec::new(), claims)),
            )
            .await
            .unwrap();
            assert_eq!(client.node().node_id, id);
            client.close().await;
        }
    }
}
