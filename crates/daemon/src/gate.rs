use iroh::PublicKey;
use iroh::endpoint::{AfterHandshakeOutcome, Connection, EndpointHooks, WeakConnectionHandle};
use std::collections::HashMap;
use std::fmt::Debug;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};

const NOT_A_MEMBER: &[u8] = b"not a member of the cluster";

/// Tells whether a node belongs to the cluster.
pub(crate) trait Members: Debug + Send + Sync + 'static {
    fn is_member(&self, node_id: PublicKey) -> impl Future<Output = anyhow::Result<bool>> + Send;
}

/// Keeps the node's connections to members of the cluster: connections in
/// both directions to and from other nodes are closed right after the TLS
/// handshake, in which the peer proved it holds the private key of its node
/// id. Install it on the endpoint with [`iroh::endpoint::Builder::hooks`].
#[derive(Debug, Clone)]
pub(crate) struct MembershipGate<M> {
    inner: Arc<Inner<M>>,
}

#[derive(Debug)]
struct Inner<M> {
    /// Set once the node knows the cluster. Until then only the open
    /// protocols are allowed.
    members: OnceLock<M>,
    /// Protocols anyone may use, such as joining.
    open_alpns: Vec<&'static [u8]>,
    /// The connections let through, so they can be closed when their node
    /// is removed from the cluster.
    connections: Mutex<HashMap<PublicKey, Vec<WeakConnectionHandle>>>,
    refused: tokio::sync::broadcast::Sender<PublicKey>,
}

impl<M: Members> MembershipGate<M> {
    pub(crate) fn new(open_alpns: &[&'static [u8]]) -> Self {
        Self {
            inner: Arc::new(Inner {
                members: OnceLock::new(),
                open_alpns: open_alpns.to_vec(),
                connections: Mutex::new(HashMap::new()),
                refused: tokio::sync::broadcast::channel(16).0,
            }),
        }
    }

    pub(crate) fn set_members(&self, members: M) {
        if self.inner.members.set(members).is_err() {
            tracing::warn!("cluster members were set twice; keeping the first");
        }
    }

    /// Closes the open connections to a node that left the cluster.
    pub(crate) fn disconnect(&self, node_id: PublicKey) {
        let handles = self
            .inner
            .connections
            .lock()
            .expect("connections lock is not poisoned")
            .remove(&node_id)
            .unwrap_or_default();

        for connection in handles.iter().filter_map(WeakConnectionHandle::upgrade) {
            connection.close(1u32.into(), NOT_A_MEMBER);
        }
    }

    async fn allows(&self, connection: &Connection) -> bool {
        if self.inner.open_alpns.contains(&connection.alpn()) {
            return true;
        }

        let node_id = connection.remote_id();
        let Some(members) = self.inner.members.get() else {
            return false;
        };
        match members.is_member(node_id).await {
            Ok(member) => member,
            Err(e) => {
                tracing::warn!(%node_id, error = %e, "could not check cluster membership");
                false
            }
        }
    }

    fn track(&self, connection: &Connection) {
        let mut connections = self
            .inner
            .connections
            .lock()
            .expect("connections lock is not poisoned");
        // Every node is remembered only as long as it is connected.
        connections.retain(|_, handles| {
            handles.retain(|handle| handle.upgrade().is_some());
            !handles.is_empty()
        });
        let handles = connections.entry(connection.remote_id()).or_default();
        handles.push(connection.weak_handle());
    }

    /// The nodes whose connections are refused, as they come.
    pub(crate) fn refused(&self) -> tokio::sync::broadcast::Receiver<PublicKey> {
        self.inner.refused.subscribe()
    }
}

impl<M: Members> EndpointHooks for MembershipGate<M> {
    async fn after_handshake<'a>(&'a self, connection: &'a Connection) -> AfterHandshakeOutcome {
        // Tracked before the check: a removal that arrives in between then
        // closes this connection too.
        self.track(connection);
        if self.allows(connection).await {
            AfterHandshakeOutcome::Accept
        } else {
            let _ = self.inner.refused.send(connection.remote_id());
            tracing::debug!(
                node_id = %connection.remote_id(),
                alpn = %String::from_utf8_lossy(connection.alpn()),
                "refused connection with a node outside the cluster"
            );
            AfterHandshakeOutcome::Reject {
                error_code: 1u32.into(),
                reason: NOT_A_MEMBER.to_vec(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::endpoint::presets;
    use iroh::protocol::{AcceptError, ProtocolHandler, Router};
    use iroh::{Endpoint, RelayMode};
    use std::collections::HashSet;
    use std::time::Duration;

    const GATED: &[u8] = b"orchester/test/gated";
    const OPEN: &[u8] = b"orchester/test/open";

    #[derive(Debug, Default)]
    struct Fixed(Mutex<HashSet<PublicKey>>);

    impl Fixed {
        fn of(ids: &[PublicKey]) -> Self {
            Self(Mutex::new(ids.iter().copied().collect()))
        }
    }

    impl Members for Arc<Fixed> {
        async fn is_member(&self, node_id: PublicKey) -> anyhow::Result<bool> {
            Ok(self.0.lock().unwrap().contains(&node_id))
        }
    }

    /// Answers every stream with "hello" and keeps the connection open.
    #[derive(Debug)]
    struct Hello;

    impl ProtocolHandler for Hello {
        async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
            while let Ok((mut send, _recv)) = connection.accept_bi().await {
                send.write_all(b"hello")
                    .await
                    .map_err(AcceptError::from_err)?;
                send.finish()?;
            }
            Ok(())
        }
    }

    async fn endpoint(gate: Option<MembershipGate<Arc<Fixed>>>) -> Endpoint {
        let mut builder = Endpoint::builder(presets::N0).relay_mode(RelayMode::Disabled);
        if let Some(gate) = gate {
            builder = builder.hooks(gate);
        }
        builder.bind().await.expect("endpoint should bind")
    }

    /// A node with the gate, serving `Hello` on both test protocols.
    async fn gated_node(members: &Arc<Fixed>) -> (Router, MembershipGate<Arc<Fixed>>) {
        let gate = MembershipGate::new(&[OPEN]);
        gate.set_members(members.clone());
        let router = Router::builder(endpoint(Some(gate.clone())).await)
            .accept(GATED, Hello)
            .accept(OPEN, Hello)
            .spawn();
        (router, gate)
    }

    async fn ask(connection: &Connection) -> anyhow::Result<Vec<u8>> {
        let (mut send, mut recv) = connection.open_bi().await?;
        send.write_all(b"hi").await?;
        send.finish()?;
        Ok(recv.read_to_end(64).await?)
    }

    async fn connect_and_ask(
        client: &Endpoint,
        server: &Router,
        alpn: &[u8],
    ) -> anyhow::Result<Vec<u8>> {
        let connection = client.connect(server.endpoint().addr(), alpn).await?;
        ask(&connection).await
    }

    fn timeout<F: Future>(future: F) -> tokio::time::Timeout<F> {
        tokio::time::timeout(Duration::from_secs(5), future)
    }

    #[tokio::test]
    async fn lets_members_through() {
        let client = endpoint(None).await;
        let (router, _gate) = gated_node(&Arc::new(Fixed::of(&[client.id()]))).await;

        let answer = timeout(connect_and_ask(&client, &router, GATED))
            .await
            .unwrap();

        assert_eq!(answer.unwrap(), b"hello");
    }

    #[tokio::test]
    async fn refuses_other_nodes() {
        let stranger = endpoint(None).await;
        let (router, _gate) = gated_node(&Arc::new(Fixed::default())).await;

        let answer = timeout(connect_and_ask(&stranger, &router, GATED))
            .await
            .unwrap();

        assert!(answer.is_err());
    }

    #[tokio::test]
    async fn open_protocols_are_open_to_everyone() {
        let stranger = endpoint(None).await;
        let (router, _gate) = gated_node(&Arc::new(Fixed::default())).await;

        let answer = timeout(connect_and_ask(&stranger, &router, OPEN))
            .await
            .unwrap();

        assert_eq!(answer.unwrap(), b"hello");
    }

    #[tokio::test]
    async fn refuses_everything_gated_until_members_are_known() {
        let client = endpoint(None).await;
        let gate: MembershipGate<Arc<Fixed>> = MembershipGate::new(&[OPEN]);
        let router = Router::builder(endpoint(Some(gate)).await)
            .accept(GATED, Hello)
            .spawn();

        let answer = timeout(connect_and_ask(&client, &router, GATED))
            .await
            .unwrap();

        assert!(answer.is_err());
    }

    #[tokio::test]
    async fn does_not_connect_out_to_other_nodes() {
        let members = Arc::new(Fixed::default());
        let (gated, _gate) = gated_node(&members).await;
        let stranger = Router::builder(endpoint(None).await)
            .accept(GATED, Hello)
            .spawn();

        let answer = timeout(connect_and_ask(gated.endpoint(), &stranger, GATED))
            .await
            .unwrap();

        assert!(answer.is_err());
    }

    #[tokio::test]
    async fn disconnect_closes_open_connections() {
        let client = endpoint(None).await;
        let members = Arc::new(Fixed::of(&[client.id()]));
        let (router, gate) = gated_node(&members).await;
        let connection = client
            .connect(router.endpoint().addr(), GATED)
            .await
            .unwrap();
        assert_eq!(timeout(ask(&connection)).await.unwrap().unwrap(), b"hello");

        members.0.lock().unwrap().clear();
        gate.disconnect(client.id());

        timeout(connection.closed()).await.unwrap();
        assert!(timeout(ask(&connection)).await.unwrap().is_err());
    }
}
