//! Gossip between the members (§8, D2): six topics per cluster, and signed
//! envelopes so a receiver knows who wrote a message, not only which
//! neighbour passed it on.

pub(crate) mod envelope;
pub(crate) mod messages;

use iroh::{PublicKey, SecretKey};
use iroh_gossip::api::{Event, GossipReceiver, GossipSender};
use iroh_gossip::net::Gossip;
use iroh_gossip::proto::TopicId;
use n0_future::StreamExt;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

use crate::cluster_id::ClusterId;
use crate::gate::Members;
use crate::node_registry::NodeRegistry;
use envelope::GossipEnvelope;

/// The largest gossip frame a node takes: an envelope of at most 64 KiB and
/// iroh-gossip's own header.
pub(crate) const MAX_GOSSIP_FRAME: usize = envelope::MAX_MESSAGE_BYTES + 1024;
/// How long a node waits before asking a peer that is not its neighbour
/// to join again.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(10);
/// How many opened messages a slow subscriber may fall behind by.
const DELIVERY_BUFFER: usize = 256;

/// A message as subscribers get it: its sender, a member, and its payload.
pub(crate) type Delivered = (PublicKey, Arc<Vec<u8>>);

/// The gossip topics of a cluster (§8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Topic {
    Health,
    Placement,
    Topology,
    Dns,
    Scheduler,
    Ops,
}

impl Topic {
    /// Every topic, in the order of §8.
    pub(crate) const ALL: [Topic; 6] = [
        Topic::Health,
        Topic::Placement,
        Topic::Topology,
        Topic::Dns,
        Topic::Scheduler,
        Topic::Ops,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Topic::Health => "orchester/health",
            Topic::Placement => "orchester/placement",
            Topic::Topology => "orchester/topology",
            Topic::Dns => "orchester/dns",
            Topic::Scheduler => "orchester/scheduler",
            Topic::Ops => "orchester/ops",
        }
    }

    /// The topic's id in `cluster_id`: two clusters never share a topic.
    pub(crate) fn id(self, cluster_id: ClusterId) -> TopicId {
        let mut material = cluster_id.as_bytes().to_vec();
        material.extend_from_slice(self.name().as_bytes());
        TopicId::from_bytes(blake3::derive_key("orchester gossip topic v0", &material))
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// The node's subscriptions to every topic of its cluster (D2.3).
#[derive(Debug, Clone)]
pub(crate) struct Topics {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    key: SecretKey,
    senders: BTreeMap<Topic, GossipSender>,
    delivered: BTreeMap<Topic, broadcast::Sender<Delivered>>,
    /// When each peer was last asked to join, so a peer that is not a
    /// neighbour yet is asked again, but not more often than
    /// [`ASK_AGAIN_AFTER`].
    asked: Mutex<BTreeMap<PublicKey, Instant>>,
    /// The neighbours of each topic: the members with a connection to this
    /// node on it.
    neighbours: Arc<Mutex<BTreeMap<Topic, BTreeSet<PublicKey>>>>,
}

impl Topics {
    /// Subscribes to every topic, with the listed members as bootstrap.
    pub(crate) async fn join(
        gossip: &Gossip,
        cluster_id: ClusterId,
        key: SecretKey,
        registry: NodeRegistry,
    ) -> anyhow::Result<Self> {
        let own_id = key.public();
        let mut members = Vec::new();
        for report in registry.list_nodes().await? {
            if let Ok(id) = PublicKey::from_bytes(&report.node_id)
                && id != own_id
            {
                members.push(id);
            }
        }
        Self::join_with(gossip, cluster_id, key, registry, members).await
    }

    async fn join_with<M: Members + Clone>(
        gossip: &Gossip,
        cluster_id: ClusterId,
        key: SecretKey,
        members: M,
        bootstrap: Vec<PublicKey>,
    ) -> anyhow::Result<Self> {
        let mut senders = BTreeMap::new();
        let mut delivered = BTreeMap::new();
        let neighbours: Arc<Mutex<BTreeMap<Topic, BTreeSet<PublicKey>>>> = Arc::default();
        for topic in Topic::ALL {
            let (sender, receiver) = gossip
                .subscribe(topic.id(cluster_id), bootstrap.clone())
                .await?
                .split();
            let (deliver, _) = broadcast::channel(DELIVERY_BUFFER);
            tokio::spawn(receive(
                topic,
                receiver,
                key.public(),
                members.clone(),
                deliver.clone(),
                neighbours.clone(),
            ));
            senders.insert(topic, sender);
            delivered.insert(topic, deliver);
        }
        Ok(Self {
            inner: Arc::new(Inner {
                key,
                senders,
                delivered,
                asked: Mutex::new(
                    bootstrap
                        .into_iter()
                        .map(|id| (id, Instant::now()))
                        .collect(),
                ),
                neighbours,
            }),
        })
    }

    /// Seals `payload` with the node key and broadcasts it on `topic`.
    pub(crate) async fn broadcast(&self, topic: Topic, payload: Vec<u8>) -> anyhow::Result<()> {
        let bytes = GossipEnvelope::seal(&self.inner.key, topic, payload, now_ms()).to_bytes()?;
        self.inner.senders[&topic].broadcast(bytes.into()).await?;
        Ok(())
    }

    /// The opened messages of `topic` from other members.
    pub(crate) fn subscribe(&self, topic: Topic) -> broadcast::Receiver<Delivered> {
        self.inner.delivered[&topic].subscribe()
    }

    /// Connects every topic to the members that are not its neighbours,
    /// so a late joiner is connected, and one whose first dial failed (it
    /// was not reachable yet) is tried again.
    pub(crate) async fn join_peers(&self, members: Vec<PublicKey>) {
        let own_id = self.inner.key.public();
        let now = Instant::now();
        let due: BTreeSet<PublicKey> = {
            let mut asked = self.inner.asked.lock().expect("asked lock is not poisoned");
            members
                .into_iter()
                .filter(|id| *id != own_id)
                .filter(|id| {
                    let due = asked
                        .get(id)
                        .is_none_or(|last| now.duration_since(*last) >= ASK_AGAIN_AFTER);
                    if due {
                        asked.insert(*id, now);
                    }
                    due
                })
                .collect()
        };
        if due.is_empty() {
            return;
        }
        for (topic, sender) in &self.inner.senders {
            let missing: Vec<PublicKey> = {
                let neighbours = self
                    .inner
                    .neighbours
                    .lock()
                    .expect("neighbours lock is not poisoned");
                let empty = BTreeSet::new();
                let up = neighbours.get(topic).unwrap_or(&empty);
                due.iter().filter(|id| !up.contains(*id)).copied().collect()
            };
            if missing.is_empty() {
                continue;
            }
            if let Err(e) = sender.join_peers(missing).await {
                tracing::debug!(error = %e, "could not join peers on a gossip topic");
            }
        }
    }
}

/// Opens the messages of one topic and hands those of other members on.
async fn receive<M: Members>(
    topic: Topic,
    mut receiver: GossipReceiver,
    own_id: PublicKey,
    members: M,
    deliver: broadcast::Sender<Delivered>,
    neighbours: Arc<Mutex<BTreeMap<Topic, BTreeSet<PublicKey>>>>,
) {
    let neighbour = |peer: PublicKey, up: bool| {
        let mut neighbours = neighbours.lock().expect("neighbours lock is not poisoned");
        let set = neighbours.entry(topic).or_default();
        if up {
            set.insert(peer);
        } else {
            set.remove(&peer);
        }
    };
    while let Some(event) = receiver.next().await {
        let message = match event {
            Ok(Event::Received(message)) => message,
            Ok(Event::NeighborUp(peer)) => {
                tracing::info!(topic = topic.name(), %peer, "gossip neighbour up");
                neighbour(peer, true);
                continue;
            }
            Ok(Event::NeighborDown(peer)) => {
                tracing::debug!(topic = topic.name(), %peer, "gossip neighbour down");
                neighbour(peer, false);
                continue;
            }
            Ok(_) => continue,
            Err(e) => {
                tracing::debug!(topic = topic.name(), error = %e, "gossip receiver failed");
                continue;
            }
        };
        let opened = GossipEnvelope::from_bytes(&message.content)
            .and_then(|envelope| Ok((envelope.open(topic, now_ms())?, envelope.payload)));
        let (sender, payload) = match opened {
            Ok(opened) => opened,
            Err(e) => {
                tracing::debug!(topic = topic.name(), from = %message.delivered_from, error = %e, "dropping a gossip message");
                continue;
            }
        };
        if sender == own_id {
            continue;
        }
        match members.is_member(sender).await {
            Ok(true) => {
                // Nobody listening is fine.
                let _ = deliver.send((sender, Arc::new(payload)));
            }
            Ok(false) => {
                tracing::debug!(topic = topic.name(), %sender, "dropping a gossip message from a non-member")
            }
            Err(e) => tracing::debug!(%sender, error = %e, "could not check a gossip sender"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signed::tests::root_key;
    use crate::test_support::{TestNode, test_node_with_lookup};
    use iroh::address_lookup::MemoryLookup;
    use std::time::Duration;

    /// Two nodes of one cluster, each a member in the other's registry,
    /// that can dial each other by id.
    struct Pair {
        a: TestNode,
        b: TestNode,
        a_lookup: MemoryLookup,
        b_lookup: MemoryLookup,
        cluster_id: ClusterId,
        a_topics: Topics,
        b_topics: Topics,
    }

    async fn pair() -> Pair {
        let key = root_key();
        let a_lookup = MemoryLookup::new();
        let b_lookup = MemoryLookup::new();
        let a = test_node_with_lookup(Some(a_lookup.clone())).await;
        let b = test_node_with_lookup(Some(b_lookup.clone())).await;
        a_lookup.add_endpoint_info(b.endpoint.addr());
        b_lookup.add_endpoint_info(a.endpoint.addr());

        // A founds the cluster and admits B; B knows A as the founder.
        let cluster_id = a.found(&key);
        b.db.enter_cluster(key.public_key(), cluster_id.as_bytes(), None)
            .unwrap();
        let a_registry = a.registry().await;
        let b_registry = b.registry().await;
        let token = crate::join::JoinToken::sign(
            &key,
            &crate::join::JoinClaims::new(cluster_id, b.id(), Duration::from_secs(60)),
        );
        a_registry.admit(b.id(), &token).await.unwrap();
        a_registry
            .register_as(&a.docs, &b.key, Vec::new())
            .await
            .unwrap();
        b_registry
            .register_as(&b.docs, &a.key, Vec::new())
            .await
            .unwrap();

        let a_topics = Topics::join(&a.gossip, cluster_id, a.key.clone(), a_registry)
            .await
            .unwrap();
        let b_topics = Topics::join(&b.gossip, cluster_id, b.key.clone(), b_registry)
            .await
            .unwrap();
        Pair {
            a,
            b,
            a_lookup,
            b_lookup,
            cluster_id,
            a_topics,
            b_topics,
        }
    }

    /// Broadcasts `payload` on `topic` every 200 ms until `receiver` gets a
    /// message or `within` passed; returns what it got.
    async fn deliver(
        topics: &Topics,
        topic: Topic,
        payload: &[u8],
        receiver: &mut broadcast::Receiver<Delivered>,
        within: Duration,
    ) -> Option<Delivered> {
        tokio::time::timeout(within, async {
            loop {
                topics.broadcast(topic, payload.to_vec()).await.unwrap();
                if let Ok(Ok(message)) =
                    tokio::time::timeout(Duration::from_millis(200), receiver.recv()).await
                {
                    return message;
                }
            }
        })
        .await
        .ok()
    }

    #[tokio::test]
    async fn a_message_from_a_member_reaches_the_other_node() {
        let pair = pair().await;
        let mut received = pair.b_topics.subscribe(Topic::Health);

        let message = deliver(
            &pair.a_topics,
            Topic::Health,
            b"alive",
            &mut received,
            Duration::from_secs(10),
        )
        .await
        .expect("B gets A's message within 10 s");

        assert_eq!(message.0, pair.a.id());
        assert_eq!(*message.1, b"alive");
    }

    #[tokio::test]
    async fn a_message_from_a_non_member_is_dropped() {
        let pair = pair().await;
        let mut received = pair.b_topics.subscribe(Topic::Health);
        // Make sure the topic between A and B works at all.
        deliver(
            &pair.a_topics,
            Topic::Health,
            b"alive",
            &mut received,
            Duration::from_secs(10),
        )
        .await
        .expect("B gets A's message");

        // A stranger who knows the topic id and B's address joins directly.
        let lookup = MemoryLookup::new();
        let stranger = test_node_with_lookup(Some(lookup.clone())).await;
        lookup.add_endpoint_info(pair.b.endpoint.addr());
        pair.b_lookup.add_endpoint_info(stranger.endpoint.addr());
        let topic_id = Topic::Health.id(pair.cluster_id);
        let (sender, _receiver) = stranger
            .gossip
            .subscribe(topic_id, vec![pair.b.id()])
            .await
            .unwrap()
            .split();
        while received.try_recv().is_ok() {}

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let sealed =
                GossipEnvelope::seal(&stranger.key, Topic::Health, b"evil".to_vec(), now_ms());
            sender
                .broadcast(sealed.to_bytes().unwrap().into())
                .await
                .unwrap();
            if let Ok(Ok(message)) =
                tokio::time::timeout(Duration::from_millis(200), received.recv()).await
            {
                assert_ne!(
                    message.0,
                    stranger.id(),
                    "a stranger's message was delivered"
                );
            }
        }
        let _ = &pair.a_lookup;
    }

    #[tokio::test]
    async fn a_message_on_one_topic_is_not_delivered_on_another() {
        let pair = pair().await;
        let mut health = pair.b_topics.subscribe(Topic::Health);
        let mut ops = pair.b_topics.subscribe(Topic::Ops);

        deliver(
            &pair.a_topics,
            Topic::Ops,
            b"announce",
            &mut ops,
            Duration::from_secs(10),
        )
        .await
        .expect("B gets A's message on ops");

        assert!(health.try_recv().is_err());
    }
}
