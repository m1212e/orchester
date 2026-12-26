//! Ends one-sided gossip links. iroh-gossip ignores a peer that joins a
//! topic while it still counts as a neighbour, which it does until its last
//! connection is found dead. So a node that restarts faster than that, or
//! whose connection ended on one side only, would hear the others but not
//! be heard, and be taken for dead for good. A node without a link to a
//! member therefore has that member forget the old one before it joins.
//!
//! It also dials the member itself. After a connection that failed before
//! the peer became a neighbour, iroh-gossip never dials that peer again, or
//! goes on sending into the closed connection. That happens to both ends
//! when a node joins, as it refuses the members it does not know yet. Only
//! a new connection from outside gets gossip out of that state.

use iroh::endpoint::{AfterHandshakeOutcome, Connection, EndpointHooks, WeakConnectionHandle};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, PublicKey};
use iroh_gossip::net::Gossip;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::Topic;

/// Asked by a node that has no link to this one: a link that this node
/// still sees is dead.
pub(crate) const ALPN: &[u8] = b"orchester/gossip-apart/1";
/// How long the other node may take.
const ANSWER: Duration = Duration::from_secs(3);
/// How long dialing a peer may take.
const DIAL: Duration = Duration::from_secs(5);
/// How long gossip may take to notice that the connections are closed.
const NOTICED: Duration = Duration::from_secs(1);

/// The node's gossip connections and the neighbours they make. Install it
/// on the endpoint with [`iroh::endpoint::Builder::hooks`].
#[derive(Debug, Clone, Default)]
pub(crate) struct Links {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    connections: Mutex<BTreeMap<PublicKey, Vec<WeakConnectionHandle>>>,
    /// The neighbours of each topic: the members with a connection to this
    /// node on it.
    neighbours: Mutex<BTreeMap<Topic, BTreeSet<PublicKey>>>,
    /// The peers whose old links are being ended.
    ending: Mutex<BTreeSet<PublicKey>>,
}

impl Links {
    pub(super) fn set_neighbour(&self, topic: Topic, peer: PublicKey, up: bool) {
        let mut neighbours = self.neighbours();
        let set = neighbours.entry(topic).or_default();
        if up {
            set.insert(peer);
        } else {
            set.remove(&peer);
        }
    }

    pub(super) fn is_neighbour(&self, topic: Topic, peer: &PublicKey) -> bool {
        self.neighbours()
            .get(&topic)
            .is_some_and(|set| set.contains(peer))
    }

    /// Whether the peer is a neighbour on any topic.
    fn is_linked(&self, peer: &PublicKey) -> bool {
        self.neighbours().values().any(|set| set.contains(peer))
    }

    fn neighbours(&self) -> std::sync::MutexGuard<'_, BTreeMap<Topic, BTreeSet<PublicKey>>> {
        self.inner
            .neighbours
            .lock()
            .expect("neighbours lock is not poisoned")
    }

    /// Has each of the peers that this node has no link to forget the one
    /// they may still see. A peer that does not answer is left as it is.
    pub(super) async fn part(&self, endpoint: &Endpoint, peers: &[PublicKey]) {
        let apart = peers.iter().filter(|peer| !self.is_linked(peer));
        n0_future::join_all(apart.map(|peer| async move {
            let asked = tokio::time::timeout(ANSWER, self.ask(endpoint, *peer)).await;
            if let Ok(Err(e)) = asked {
                tracing::debug!(%peer, error = %e, "could not end an old gossip link");
            }
        }))
        .await;
    }

    /// Gives gossip a new connection to each of the peers that this node has
    /// no link to.
    pub(super) async fn connect(&self, endpoint: &Endpoint, gossip: &Gossip, peers: &[PublicKey]) {
        let apart = peers.iter().filter(|peer| !self.is_linked(peer));
        n0_future::join_all(apart.map(|peer| async move {
            let dial = endpoint.connect(*peer, iroh_gossip::ALPN);
            match tokio::time::timeout(DIAL, dial).await {
                Ok(Ok(connection)) => {
                    if let Err(e) = gossip.handle_connection(connection).await {
                        tracing::debug!(%peer, error = %e, "gossip did not take a connection");
                    }
                }
                Ok(Err(e)) => tracing::debug!(%peer, error = %e, "could not dial a peer"),
                Err(_) => tracing::debug!(%peer, "a peer did not answer in time"),
            }
        }))
        .await;
    }

    async fn ask(&self, endpoint: &Endpoint, peer: PublicKey) -> anyhow::Result<()> {
        // The other end closes the connection once it is done.
        endpoint.connect(peer, ALPN).await?.closed().await;
        Ok(())
    }

    /// Whether the peer went down because its old link was ended here. It
    /// is alive then, and this node must join it: gossip on the other end
    /// goes on sending into the closed connection until it gets a new one.
    pub(super) fn is_ending(&self, peer: &PublicKey) -> bool {
        self.ending().contains(peer)
    }

    fn ending(&self) -> std::sync::MutexGuard<'_, BTreeSet<PublicKey>> {
        self.inner
            .ending
            .lock()
            .expect("ending lock is not poisoned")
    }

    /// Closes the gossip connections with `peer` and waits until it is no
    /// neighbour any more.
    async fn forget(&self, peer: PublicKey) {
        self.ending().insert(peer);
        let connections = self
            .inner
            .connections
            .lock()
            .expect("connections lock is not poisoned")
            .remove(&peer)
            .unwrap_or_default();
        for connection in connections.iter().filter_map(WeakConnectionHandle::upgrade) {
            connection.close(0u32.into(), b"an old link");
        }
        let parted = async {
            while self.is_linked(&peer) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        if tokio::time::timeout(NOTICED, parted).await.is_err() {
            tracing::debug!(%peer, "gossip still sees an old link");
        }
        self.ending().remove(&peer);
    }
}

impl EndpointHooks for Links {
    async fn after_handshake<'a>(&'a self, connection: &'a Connection) -> AfterHandshakeOutcome {
        if connection.alpn() == iroh_gossip::ALPN {
            let mut connections = self
                .inner
                .connections
                .lock()
                .expect("connections lock is not poisoned");
            connections.retain(|_, handles| {
                handles.retain(|handle| handle.upgrade().is_some());
                !handles.is_empty()
            });
            connections
                .entry(connection.remote_id())
                .or_default()
                .push(connection.weak_handle());
        }
        AfterHandshakeOutcome::Accept
    }
}

/// Serves [`ALPN`]: only members get here.
impl ProtocolHandler for Links {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer = connection.remote_id();
        if self.is_linked(&peer) {
            self.forget(peer).await;
        }
        connection.close(0u32.into(), b"done");
        Ok(())
    }
}
