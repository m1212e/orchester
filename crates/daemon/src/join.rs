//! Joining a node to a cluster: the signed join token and the protocol a
//! new node uses to present it to a node of the cluster.

use anyhow::Context;
use db::Db;
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointAddr};
use iroh_docs::DocTicket;
use orchester_config::AppConfig;
use serde::{Deserialize, Serialize};
use ssh_key::PublicKey;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::cluster_id::ClusterId;
use crate::limit::ConnectionLimit;
use crate::node_identity;
use crate::node_registry::NodeRegistry;
use crate::signed::{Claims, Signed};

/// ALPN of the join protocol.
pub const ALPN: &[u8] = b"orchester/join/0";

const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a node waits on a joining node. The join protocol is open to
/// everyone, so nobody may keep a connection busy.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest a join token may stay valid. Nodes refuse a token that is
/// valid for longer, so a token cannot linger for months.
pub const MAX_TOKEN_VALIDITY: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How far the clock of the admin's machine may be ahead of a node's.
const CLOCK_SKEW: Duration = Duration::from_secs(5 * 60);

/// What the root key vouches for when it signs a join token: that one node
/// may be a member of the cluster.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinClaims {
    /// Only nodes of this cluster accept the token, even if the root key is
    /// used for other clusters as well.
    pub cluster_id: ClusterId,
    /// Only this node can use the token, so a leaked token is worthless.
    pub node_id: [u8; 32],
    /// Seconds since the Unix epoch after which the token no longer lets a
    /// node join. A node that joined in time stays a member.
    pub expires_at: u64,
}

impl Claims for JoinClaims {
    const NAMESPACE: &'static str = "orchester-join";
}

impl JoinClaims {
    pub fn new(cluster_id: ClusterId, node_id: iroh::PublicKey, valid_for: Duration) -> Self {
        Self {
            cluster_id,
            node_id: *node_id.as_bytes(),
            expires_at: unix_now().saturating_add(valid_for.as_secs()),
        }
    }
}

/// A join token: lets one node join the cluster until it expires. Once the
/// node joined, the token in the node registry is what makes it a member.
pub type JoinToken = Signed<JoinClaims>;

impl JoinToken {
    /// Checks that `root_key` signed this token for the given cluster and
    /// node. It does not matter whether it expired: that only limits when a
    /// node can join.
    pub fn verify_member(
        &self,
        root_key: &PublicKey,
        cluster_id: ClusterId,
        node_id: iroh::PublicKey,
    ) -> anyhow::Result<JoinClaims> {
        let claims = self
            .verify(root_key)
            .context("The join token is not valid")?;
        if claims.cluster_id != cluster_id {
            anyhow::bail!("The join token is for another cluster");
        }
        if claims.node_id != *node_id.as_bytes() {
            let other = iroh::PublicKey::from_bytes(&claims.node_id)
                .map_or_else(|_| "an invalid node id".to_owned(), |id| id.to_string());
            anyhow::bail!("The join token is for node {other}, not for node {node_id}");
        }
        Ok(claims)
    }

    /// Checks that the token lets the given node join the cluster now: it
    /// has not expired and is valid for at most `MAX_TOKEN_VALIDITY`.
    pub fn verify_join(
        &self,
        root_key: &PublicKey,
        cluster_id: ClusterId,
        node_id: iroh::PublicKey,
    ) -> anyhow::Result<JoinClaims> {
        let claims = self.verify_member(root_key, cluster_id, node_id)?;
        if unix_now() > claims.expires_at {
            anyhow::bail!("The join token has expired");
        }
        let latest = unix_now()
            .saturating_add(MAX_TOKEN_VALIDITY.as_secs())
            .saturating_add(CLOCK_SKEW.as_secs());
        if claims.expires_at > latest {
            anyhow::bail!("The join token is valid for longer than 7 days");
        }
        Ok(claims)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct JoinRequest {
    token: JoinToken,
}

/// The answer to a join request. The new node takes the root key and the
/// cluster id from its token, not from the node that answers.
#[derive(Debug, Serialize, Deserialize)]
enum JoinResponse {
    Accepted { registry_ticket: String },
    Rejected { reason: String },
}

/// Accepts join requests on a node of the cluster.
#[derive(Debug, Clone)]
pub(crate) struct JoinProtocol {
    pub(crate) registry: NodeRegistry,
    /// Caps the join requests served at once: the protocol is open to
    /// everyone.
    pub(crate) limit: ConnectionLimit,
}

impl JoinProtocol {
    async fn serve(&self, connection: &Connection) -> anyhow::Result<()> {
        let (mut send, request) = tokio::time::timeout(REQUEST_TIMEOUT, async {
            let (send, mut recv) = connection.accept_bi().await?;
            let request: JoinRequest =
                postcard::from_bytes(&recv.read_to_end(MAX_MESSAGE_BYTES).await?)?;
            anyhow::Ok((send, request))
        })
        .await
        .context("Timed out waiting for the join request")??;

        let node_id = connection.remote_id();
        let response = match self.accept(node_id, &request.token).await {
            Ok(response) => {
                tracing::info!(%node_id, "node joined the cluster");
                response
            }
            Err(e) => {
                tracing::warn!(%node_id, error = %e, "refused join request");
                JoinResponse::Rejected {
                    reason: e.to_string(),
                }
            }
        };

        send.write_all(&postcard::to_stdvec(&response)?).await?;
        send.finish()?;
        // Wait for the new node to read the response before the connection
        // goes away, but not forever.
        let _ = tokio::time::timeout(REQUEST_TIMEOUT, connection.closed()).await;
        Ok(())
    }

    async fn accept(
        &self,
        node_id: iroh::PublicKey,
        token: &JoinToken,
    ) -> anyhow::Result<JoinResponse> {
        self.registry.admit(node_id, token).await?;
        Ok(JoinResponse::Accepted {
            registry_ticket: self.registry.share().await?.to_string(),
        })
    }
}

impl ProtocolHandler for JoinProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let Some(_permit) = self.limit.try_enter() else {
            connection.close(2u32.into(), b"busy");
            return Ok(());
        };
        if let Err(e) = self.serve(&connection).await {
            tracing::warn!(peer = %connection.remote_id(), error = %e, "join request failed");
        }
        Ok(())
    }
}

/// Joins this machine to the cluster through the first peer that accepts
/// the token.
pub async fn join_cluster(
    db: &Db,
    config: &AppConfig,
    token: &JoinToken,
    peers: &[EndpointAddr],
) -> anyhow::Result<()> {
    if db.cluster_id().get()?.is_some() {
        anyhow::bail!("This node is already part of a cluster.");
    }

    // The node joins with the identity it keeps afterwards, so the cluster
    // knows it by that id.
    let secret_key = node_identity::load_or_create(db)?;
    let node_id = secret_key.public();

    // The admin vouches for the token, not for the nodes it is presented
    // to: the key that signed it is the root key and the cluster it names
    // is the cluster to join. Check it before trusting any node with it.
    let root_key = token.signer()?;
    anyhow::ensure!(
        matches!(
            root_key.algorithm(),
            ssh_key::Algorithm::Ed25519 | ssh_key::Algorithm::SkEd25519
        ),
        "The join token is not valid: the root key is not an Ed25519 key"
    );
    let cluster_id = token
        .verify(&root_key)
        .context("The join token is not valid")?
        .cluster_id;
    token.verify_join(&root_key, cluster_id, node_id)?;

    let endpoint = crate::endpoint_builder(config)
        .secret_key(secret_key)
        .bind()
        .await?;
    let mut ticket = None;
    for peer in peers {
        match request_join(&endpoint, peer.clone(), token)
            .await
            .and_then(|ticket| ticket_for_peer(ticket, peer.id))
        {
            Ok(result) => {
                ticket = Some(result);
                break;
            }
            Err(e) => {
                tracing::warn!(peer = %peer.id, error = %e, "could not join through the node")
            }
        }
    }
    endpoint.close().await;
    let ticket =
        ticket.ok_or_else(|| anyhow::anyhow!("None of the given nodes let this node join."))?;

    db.enter_cluster(&root_key, cluster_id.as_bytes(), Some(&ticket.to_string()))
}

/// Presents a join token to a node of the cluster and returns the ticket of
/// the cluster's node registry. Fails if the node cannot be reached in time
/// or refuses the token.
pub async fn request_join(
    endpoint: &Endpoint,
    peer: EndpointAddr,
    token: &JoinToken,
) -> anyhow::Result<DocTicket> {
    let connection = tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(peer, ALPN))
        .await
        .context("Timed out connecting")??;

    let (mut send, mut recv) = connection.open_bi().await?;
    let request = JoinRequest {
        token: token.clone(),
    };
    send.write_all(&postcard::to_stdvec(&request)?).await?;
    send.finish()?;
    let response = tokio::time::timeout(REQUEST_TIMEOUT, recv.read_to_end(MAX_MESSAGE_BYTES))
        .await
        .context("Timed out waiting for the answer")??;
    let response: JoinResponse = postcard::from_bytes(&response)?;
    connection.close(0u32.into(), b"done");

    match response {
        JoinResponse::Accepted { registry_ticket } => Ok(registry_ticket.parse()?),
        JoinResponse::Rejected { reason } => {
            anyhow::bail!("The node refused to let us join: {reason}")
        }
    }
}

/// The registry ticket as the joining node stores it: naming only the peer
/// that let it join, which it trusts until the first sync and then checks
/// (see `NodeRegistry::finish_first_sync`). The other nodes in the ticket
/// are only the peer's word.
fn ticket_for_peer(mut ticket: DocTicket, peer: iroh::PublicKey) -> anyhow::Result<DocTicket> {
    ticket.nodes.retain(|node| node.id == peer);
    anyhow::ensure!(
        !ticket.nodes.is_empty(),
        "The node did not list itself in the registry ticket"
    );
    Ok(ticket)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the system clock is after 1970")
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signed::tests::root_key;
    use iroh::SecretKey;
    use ssh_key::PrivateKey;

    const CLUSTER: ClusterId = ClusterId::from_bytes([3; 16]);

    fn node(byte: u8) -> iroh::PublicKey {
        SecretKey::from_bytes(&[byte; 32]).public()
    }

    fn token(key: &PrivateKey, claims: &JoinClaims) -> JoinToken {
        JoinToken::sign(key, claims)
    }

    fn claims() -> JoinClaims {
        JoinClaims::new(CLUSTER, node(1), Duration::from_secs(60))
    }

    fn rejection(token: &JoinToken, key: &PrivateKey, cluster_id: ClusterId) -> String {
        token
            .verify_join(key.public_key(), cluster_id, node(1))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn verify_join_accepts_a_token_signed_by_the_root_key() {
        let key = root_key();
        // One `claims()` value: a second call can land in the next second and
        // carry another `expires_at`.
        let claims = claims();
        let token = token(&key, &claims);

        assert_eq!(
            token
                .verify_join(key.public_key(), CLUSTER, node(1))
                .unwrap(),
            claims
        );
    }

    #[test]
    fn verify_join_rejects_another_key() {
        let token = token(&root_key(), &claims());

        assert!(rejection(&token, &root_key(), CLUSTER).contains("not valid"));
    }

    #[test]
    fn verify_join_rejects_another_cluster() {
        let key = root_key();
        let token = token(&key, &claims());

        let other = ClusterId::from_bytes([4; 16]);
        assert!(rejection(&token, &key, other).contains("another cluster"));
    }

    #[test]
    fn verify_join_rejects_another_node() {
        let key = root_key();
        let token = token(&key, &claims());

        let error = token
            .verify_join(key.public_key(), CLUSTER, node(2))
            .unwrap_err();
        assert!(error.to_string().contains("not for node"));
    }

    #[test]
    fn an_expired_token_lets_no_node_join_but_keeps_its_node_a_member() {
        let key = root_key();
        let claims = JoinClaims {
            expires_at: unix_now() - 1,
            ..claims()
        };
        let token = token(&key, &claims);

        assert!(rejection(&token, &key, CLUSTER).contains("expired"));
        assert!(
            token
                .verify_member(key.public_key(), CLUSTER, node(1))
                .is_ok()
        );
    }

    #[test]
    fn verify_join_rejects_a_token_valid_for_too_long() {
        let key = root_key();
        let token = token(
            &key,
            &JoinClaims::new(CLUSTER, node(1), Duration::from_secs(8 * 24 * 60 * 60)),
        );

        assert!(rejection(&token, &key, CLUSTER).contains("longer than 7 days"));
    }

    #[test]
    fn verify_member_ignores_the_validity() {
        let key = root_key();
        let token = token(
            &key,
            &JoinClaims::new(CLUSTER, node(1), Duration::from_secs(8 * 24 * 60 * 60)),
        );

        assert!(
            token
                .verify_member(key.public_key(), CLUSTER, node(1))
                .is_ok()
        );
    }

    #[test]
    fn the_stored_ticket_names_only_the_answering_peer() {
        use iroh_docs::{Capability, NamespaceId};

        let ticket = |nodes| DocTicket::new(Capability::Read(NamespaceId::from(&[7; 32])), nodes);
        let both = ticket(vec![EndpointAddr::new(node(1)), EndpointAddr::new(node(2))]);

        let stored = ticket_for_peer(both, node(2)).unwrap();
        assert_eq!(stored.nodes, [EndpointAddr::new(node(2))]);

        let without = ticket(vec![EndpointAddr::new(node(1))]);
        let error = ticket_for_peer(without, node(2)).unwrap_err();
        assert!(error.to_string().contains("did not list itself"), "{error}");
    }

    #[test]
    fn a_huge_validity_does_not_overflow() {
        let claims = JoinClaims::new(CLUSTER, node(1), Duration::MAX);

        assert_eq!(claims.expires_at, u64::MAX);
    }
}
