//! Removing a node from the cluster, which only the root key can do, and
//! telling the removed node, which the cluster no longer talks to.

use anyhow::Context;
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointAddr};
use serde::{Deserialize, Serialize};
use ssh_key::PublicKey;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

use crate::cluster_id::ClusterId;
use crate::limit::ConnectionLimit;
use crate::node_registry::NodeRegistry;
use crate::signed::{Claims, Endorsable, Endorsed, Signed};
use std::collections::BTreeSet;

/// ALPN of the protocol that tells a node it was removed. It is open to
/// everyone, since the cluster refuses the removed node everything else.
pub const ALPN: &[u8] = b"orchester/removal/0";

const MAX_REMOVAL_BYTES: usize = 16 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);

/// What the root key vouches for when it signs a removal: that a node is out
/// of the cluster for good.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemovalClaims {
    pub cluster_id: ClusterId,
    pub node_id: [u8; 32],
}

impl Claims for RemovalClaims {
    const NAMESPACE: &'static str = "orchester-remove-node";
}

impl RemovalClaims {
    pub fn new(cluster_id: ClusterId, node_id: iroh::PublicKey) -> Self {
        Self {
            cluster_id,
            node_id: *node_id.as_bytes(),
        }
    }
}

/// A node's removal from the cluster, signed by the root key.
pub type NodeRemoval = Signed<RemovalClaims>;

/// What a delegated key with the `remove-node` right signs to remove a node
/// (D4.8). Root removals keep [`RemovalClaims`], so stored ones keep their
/// layout; this one adds the time its token is judged by.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemovalClaimsV2 {
    pub cluster_id: ClusterId,
    pub node_id: [u8; 32],
    /// Seconds since the Unix epoch.
    pub signed_at: u64,
}

impl Claims for RemovalClaimsV2 {
    const NAMESPACE: &'static str = "orchester-remove-node";
}

impl Endorsable for RemovalClaimsV2 {
    fn time(&self) -> u64 {
        self.signed_at
    }
}

impl RemovalClaimsV2 {
    pub fn new(cluster_id: ClusterId, node_id: iroh::PublicKey) -> Self {
        Self {
            cluster_id,
            node_id: *node_id.as_bytes(),
            signed_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        }
    }
}

/// A removal signed by a delegated key with its token.
pub type EndorsedRemoval = Endorsed<RemovalClaimsV2>;

/// A removal by the root key or by a delegated key.
#[derive(Debug, Clone, PartialEq)]
pub enum AnyRemoval {
    Root(NodeRemoval),
    Endorsed(EndorsedRemoval),
}

impl AnyRemoval {
    /// What the CLI sends and a removed node is told. An endorsed removal
    /// starts with a `Signed` and carries more, while a root removal's bytes
    /// end after it, so trying the endorsed layout first tells them apart.
    pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        match self {
            Self::Root(removal) => removal.to_bytes(),
            Self::Endorsed(removal) => removal.to_bytes(),
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        if let Ok(endorsed) = EndorsedRemoval::from_bytes(bytes)
            && endorsed.to_bytes()?.len() == bytes.len()
        {
            return Ok(Self::Endorsed(endorsed));
        }
        Ok(Self::Root(NodeRemoval::from_bytes(bytes)?))
    }

    pub fn encode(&self) -> anyhow::Result<String> {
        Ok(data_encoding::BASE64URL_NOPAD.encode(&self.to_bytes()?))
    }

    pub fn decode(text: &str) -> anyhow::Result<Self> {
        let bytes = data_encoding::BASE64URL_NOPAD
            .decode(text.trim().as_bytes())
            .context("Not a valid signed statement")?;
        Self::from_bytes(&bytes)
    }

    /// Checks the removal for the given cluster with `roots` and returns the
    /// node it removes. An endorsed removal needs `remove-node` and none of
    /// its token's ids in `revoked`.
    pub fn verify_for(
        &self,
        roots: &[PublicKey],
        revoked: &BTreeSet<Vec<u8>>,
        cluster_id: ClusterId,
    ) -> anyhow::Result<iroh::PublicKey> {
        let (removal_cluster, node_id) = match self {
            Self::Root(removal) => {
                let mut result = None;
                for root in roots {
                    result = Some(removal.verify_for(root, cluster_id));
                    if result.as_ref().is_some_and(Result::is_ok) {
                        break;
                    }
                }
                return result
                    .unwrap_or_else(|| Err(anyhow::anyhow!("The node removal is not valid")));
            }
            Self::Endorsed(removal) => {
                let claims = removal
                    .verify(roots, "remove-node", revoked)
                    .context("The node removal is not valid")?;
                (claims.cluster_id, claims.node_id)
            }
        };
        if removal_cluster != cluster_id {
            anyhow::bail!("The node removal is for another cluster");
        }
        iroh::PublicKey::from_bytes(&node_id).context("The node removal names no valid node")
    }
}

impl NodeRemoval {
    /// Checks that `root_key` signed this removal for the given cluster and
    /// returns the node it removes.
    pub fn verify_for(
        &self,
        root_key: &PublicKey,
        cluster_id: ClusterId,
    ) -> anyhow::Result<iroh::PublicKey> {
        let claims = self
            .verify(root_key)
            .context("The node removal is not valid")?;
        if claims.cluster_id != cluster_id {
            anyhow::bail!("The node removal is for another cluster");
        }
        iroh::PublicKey::from_bytes(&claims.node_id).context("The node removal names no valid node")
    }
}

/// Receives the removal of this node from another node. Only a removal of
/// this node signed by the root key counts, so nobody else can make it stop.
#[derive(Debug, Clone)]
pub(crate) struct RemovalNotices {
    pub(crate) root_key: PublicKey,
    pub(crate) cluster_id: ClusterId,
    pub(crate) own_id: iroh::PublicKey,
    /// Notified once this node was removed.
    pub(crate) removed: Arc<Notify>,
    /// Where the node records its own removal before it stops, so it
    /// refuses to start again: the cluster no longer syncs with a removed
    /// node, so the removal may never reach its registry otherwise. `None`
    /// only where the protocol is tested on its own.
    pub(crate) registry: Option<NodeRegistry>,
    /// Caps the notices served at once: the protocol is open to everyone.
    pub(crate) limit: ConnectionLimit,
}

impl RemovalNotices {
    async fn receive(&self, connection: &Connection) -> anyhow::Result<AnyRemoval> {
        let mut recv = connection.accept_uni().await?;
        let removal = AnyRemoval::from_bytes(&recv.read_to_end(MAX_REMOVAL_BYTES).await?)?;
        // The registry knows the root keys after rotations: a removal
        // signed by a retired root key, or endorsed by any token they
        // minted, still counts.
        let removed = match &self.registry {
            Some(registry) => registry.verify_any_stored_removal(&removal)?,
            None => removal.verify_for(
                std::slice::from_ref(&self.root_key),
                &BTreeSet::new(),
                self.cluster_id,
            )?,
        };
        anyhow::ensure!(removed == self.own_id, "the removal is for another node");
        Ok(removal)
    }
}

impl ProtocolHandler for RemovalNotices {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let Some(_permit) = self.limit.try_enter() else {
            connection.close(2u32.into(), b"busy");
            return Ok(());
        };
        match tokio::time::timeout(TIMEOUT, self.receive(&connection)).await {
            Ok(Ok(removal)) => {
                tracing::warn!(from = %connection.remote_id(), "told that this node was removed");
                if let Some(registry) = &self.registry
                    && let Err(e) = registry.remove_any(&removal).await
                {
                    tracing::warn!(error = %e, "could not record the removal of this node");
                }
                self.removed.notify_one();
            }
            Ok(Err(e)) => {
                tracing::debug!(from = %connection.remote_id(), error = %e, "ignoring removal notice")
            }
            Err(_) => tracing::debug!(from = %connection.remote_id(), "removal notice timed out"),
        }
        Ok(())
    }
}

/// Tells a removed node that it was removed.
pub(crate) async fn notify(
    endpoint: &Endpoint,
    node: EndpointAddr,
    removal: &AnyRemoval,
) -> anyhow::Result<()> {
    tokio::time::timeout(TIMEOUT, async {
        let connection = endpoint.connect(node, ALPN).await?;
        let mut send = connection.open_uni().await?;
        send.write_all(&removal.to_bytes()?).await?;
        send.finish()?;
        // The node closes the connection once it has read the removal.
        connection.closed().await;
        anyhow::Ok(())
    })
    .await
    .context("Timed out telling the node")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signed::tests::root_key;
    use iroh::SecretKey;
    use iroh::endpoint::presets;
    use iroh::protocol::Router;
    use ssh_key::PrivateKey;

    const CLUSTER: ClusterId = ClusterId::from_bytes([3; 16]);

    fn node() -> iroh::PublicKey {
        SecretKey::from_bytes(&[1; 32]).public()
    }

    #[test]
    fn verify_for_returns_the_removed_node() {
        let key = root_key();
        let removal = NodeRemoval::sign(&key, &RemovalClaims::new(CLUSTER, node()));

        assert_eq!(
            removal.verify_for(key.public_key(), CLUSTER).unwrap(),
            node()
        );
    }

    #[test]
    fn verify_for_rejects_another_key_or_cluster() {
        let key = root_key();
        let removal = NodeRemoval::sign(&key, &RemovalClaims::new(CLUSTER, node()));

        assert!(
            removal
                .verify_for(root_key().public_key(), CLUSTER)
                .is_err()
        );
        let other = ClusterId::from_bytes([4; 16]);
        assert!(removal.verify_for(key.public_key(), other).is_err());
    }

    async fn endpoint() -> Endpoint {
        Endpoint::builder(presets::N0)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap()
    }

    /// Sends a removal to a node listening for notices, and tells whether
    /// it took it as its own removal.
    async fn deliver(key: &PrivateKey, removal_of: Option<iroh::PublicKey>) -> bool {
        let receiving = endpoint().await;
        let removed = Arc::new(Notify::new());
        let notices = RemovalNotices {
            root_key: key.public_key().clone(),
            cluster_id: CLUSTER,
            own_id: receiving.id(),
            removed: removed.clone(),
            registry: None,
            limit: ConnectionLimit::new(1),
        };
        let router = Router::builder(receiving).accept(ALPN, notices).spawn();

        let node_id = removal_of.unwrap_or(router.endpoint().id());
        let removal = NodeRemoval::sign(key, &RemovalClaims::new(CLUSTER, node_id));
        notify(
            &endpoint().await,
            router.endpoint().addr(),
            &AnyRemoval::Root(removal),
        )
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_millis(500), removed.notified())
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn a_node_takes_its_own_removal() {
        let key = root_key();
        assert!(deliver(&key, None).await);
    }

    #[tokio::test]
    async fn a_node_ignores_the_removal_of_another_node() {
        let key = root_key();
        assert!(!deliver(&key, Some(node())).await);
    }

    #[tokio::test]
    async fn a_node_ignores_a_removal_not_signed_by_its_root_key() {
        let receiving_key = root_key();
        let receiving = endpoint().await;
        let removed = Arc::new(Notify::new());
        let notices = RemovalNotices {
            root_key: receiving_key.public_key().clone(),
            cluster_id: CLUSTER,
            own_id: receiving.id(),
            removed: removed.clone(),
            registry: None,
            limit: ConnectionLimit::new(1),
        };
        let router = Router::builder(receiving).accept(ALPN, notices).spawn();

        let forged = NodeRemoval::sign(
            &root_key(),
            &RemovalClaims::new(CLUSTER, router.endpoint().id()),
        );
        notify(
            &endpoint().await,
            router.endpoint().addr(),
            &AnyRemoval::Root(forged),
        )
        .await
        .unwrap();

        let notified = tokio::time::timeout(Duration::from_millis(500), removed.notified()).await;
        assert!(notified.is_err());
    }
}
