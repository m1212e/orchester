//! Gossip between the members (§8, D2): six topics per cluster, and signed
//! envelopes so a receiver knows who wrote a message, not only which
//! neighbour passed it on.

pub(crate) mod envelope;
pub(crate) mod links;
pub(crate) mod messages;

use iroh::{Endpoint, PublicKey, SecretKey};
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
use links::Links;

/// The largest gossip frame a node takes: an envelope of at most 64 KiB and
/// iroh-gossip's own header.
pub(crate) const MAX_GOSSIP_FRAME: usize = envelope::MAX_MESSAGE_BYTES + 1024;
/// How long a node waits before asking a peer that is not its neighbour
/// to join again.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(10);
/// How long a starting node waits for the members to forget the links they
/// had with it.
const FIRST_PARTING: Duration = Duration::from_secs(1);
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
    endpoint: Endpoint,
    gossip: Gossip,
    links: Links,
}

impl Topics {
    /// Subscribes to every topic, with the listed members as bootstrap.
    pub(crate) async fn join(
        gossip: &Gossip,
        endpoint: &Endpoint,
        links: &Links,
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
        Self::join_with(gossip, endpoint, links, cluster_id, key, registry, members).await
    }

    async fn join_with<M: Members + Clone>(
        gossip: &Gossip,
        endpoint: &Endpoint,
        links: &Links,
        cluster_id: ClusterId,
        key: SecretKey,
        members: M,
        bootstrap: Vec<PublicKey>,
    ) -> anyhow::Result<Self> {
        let mut senders = BTreeMap::new();
        let mut delivered = BTreeMap::new();
        let parted = links.part(endpoint, &bootstrap);
        let _ = tokio::time::timeout(FIRST_PARTING, parted).await;
        for topic in Topic::ALL {
            let (sender, receiver) = gossip
                .subscribe(topic.id(cluster_id), bootstrap.clone())
                .await?
                .split();
            let (deliver, _) = broadcast::channel(DELIVERY_BUFFER);
            tokio::spawn(receive(
                topic,
                sender.clone(),
                receiver,
                key.public(),
                members.clone(),
                deliver.clone(),
                links.clone(),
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
                endpoint: endpoint.clone(),
                gossip: gossip.clone(),
                links: links.clone(),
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
        let due = Vec::from_iter(due);
        let Inner {
            endpoint,
            gossip,
            links,
            ..
        } = &*self.inner;
        links.part(endpoint, &due).await;
        links.connect(endpoint, gossip, &due).await;
        for (topic, sender) in &self.inner.senders {
            let missing: Vec<PublicKey> = due
                .iter()
                .filter(|id| !self.inner.links.is_neighbour(*topic, id))
                .copied()
                .collect();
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
    gossip: GossipSender,
    mut receiver: GossipReceiver,
    own_id: PublicKey,
    members: M,
    deliver: broadcast::Sender<Delivered>,
    links: Links,
) {
    while let Some(event) = receiver.next().await {
        let message = match event {
            Ok(Event::Received(message)) => message,
            Ok(Event::NeighborUp(peer)) => {
                tracing::info!(topic = topic.name(), %peer, "gossip neighbour up");
                links.set_neighbour(topic, peer, true);
                continue;
            }
            Ok(Event::NeighborDown(peer)) => {
                tracing::debug!(topic = topic.name(), %peer, "gossip neighbour down");
                let ended_here = links.is_ending(&peer);
                links.set_neighbour(topic, peer, false);
                if ended_here && let Err(e) = gossip.join_peers(vec![peer]).await {
                    tracing::debug!(topic = topic.name(), %peer, error = %e, "could not join a peer again");
                }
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
    use crate::test_support::{TestNode, test_node_again, test_node_with_lookup};
    use iroh::address_lookup::MemoryLookup;
    use std::time::Duration;

    /// Two nodes of one cluster, each a member in the other's registry,
    /// that can dial each other by id.
    struct Pair {
        root: ssh_key::PrivateKey,
        a: TestNode,
        b: TestNode,
        a_lookup: MemoryLookup,
        b_lookup: MemoryLookup,
        cluster_id: ClusterId,
        a_topics: Topics,
        b_topics: Topics,
    }

    async fn topics(node: &TestNode, cluster_id: ClusterId, registry: NodeRegistry) -> Topics {
        Topics::join(
            &node.gossip,
            &node.endpoint,
            &node.links,
            cluster_id,
            node.key.clone(),
            registry,
        )
        .await
        .unwrap()
    }

    async fn pair() -> Pair {
        pair_with(tokio::runtime::Handle::current(), true).await
    }

    /// The pair, with everything of A on `of_a`. Unless `reachable`, they do
    /// not know each other's addresses yet.
    async fn pair_with(of_a: tokio::runtime::Handle, reachable: bool) -> Pair {
        let key = root_key();
        let a_lookup = MemoryLookup::new();
        let b_lookup = MemoryLookup::new();
        let a = of_a
            .spawn(test_node_with_lookup(Some(a_lookup.clone())))
            .await
            .unwrap();
        let b = test_node_with_lookup(Some(b_lookup.clone())).await;
        if reachable {
            a_lookup.add_endpoint_info(b.endpoint.addr());
            b_lookup.add_endpoint_info(a.endpoint.addr());
        }

        // A founds the cluster and admits B; B knows A as the founder.
        let cluster_id = a.found(&key);
        b.db.enter_cluster(key.public_key(), cluster_id.as_bytes(), None)
            .unwrap();
        let (a, a_registry) = of_a
            .spawn(async move {
                let registry = a.registry().await;
                (a, registry)
            })
            .await
            .unwrap();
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

        let (a, a_topics) = of_a
            .spawn(async move {
                let topics = topics(&a, cluster_id, a_registry).await;
                (a, topics)
            })
            .await
            .unwrap();
        let b_topics = topics(&b, cluster_id, b_registry).await;
        Pair {
            root: key,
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

    #[tokio::test]
    async fn a_node_that_restarted_quickly_is_heard_again() {
        let first = tokio::runtime::Runtime::new().unwrap();
        let pair = pair_with(first.handle().clone(), true).await;
        let mut received = pair.b_topics.subscribe(Topic::Health);
        let soon = Duration::from_secs(10);
        deliver(&pair.a_topics, Topic::Health, b"1", &mut received, soon)
            .await
            .expect("B hears A");

        // As in a crash, nothing closes its connections.
        first.shutdown_background();
        let lookup = MemoryLookup::new();
        lookup.add_endpoint_info(pair.b.endpoint.addr());
        let again = test_node_again(&pair.a.key, lookup).await;
        pair.b_lookup.set_endpoint_info(again.endpoint.addr());
        again
            .db
            .enter_cluster(pair.root.public_key(), pair.cluster_id.as_bytes(), None)
            .unwrap();
        let registry = again.registry().await;
        let token = crate::join::JoinToken::sign(
            &pair.root,
            &crate::join::JoinClaims::new(pair.cluster_id, pair.b.id(), Duration::from_secs(60)),
        );
        registry.admit(pair.b.id(), &token).await.unwrap();
        registry
            .register_as(&again.docs, &pair.b.key, Vec::new())
            .await
            .unwrap();
        while received.try_recv().is_ok() {}
        let topics = topics(&again, pair.cluster_id, registry).await;

        let heard = deliver(&topics, Topic::Health, b"2", &mut received, soon).await;
        assert_eq!(*heard.expect("B hears A again").1, b"2");
    }

    #[tokio::test]
    async fn nodes_whose_first_dials_failed_are_linked_later() {
        let pair = pair_with(tokio::runtime::Handle::current(), false).await;
        let mut received = pair.b_topics.subscribe(Topic::Health);
        let moment = Duration::from_secs(1);
        let early = deliver(&pair.a_topics, Topic::Health, b"1", &mut received, moment).await;
        assert!(early.is_none());

        pair.a_lookup.add_endpoint_info(pair.b.endpoint.addr());
        pair.b_lookup.add_endpoint_info(pair.a.endpoint.addr());
        for (topics, peer) in [(&pair.a_topics, &pair.b), (&pair.b_topics, &pair.a)] {
            topics.inner.asked.lock().unwrap().clear();
            topics.join_peers(vec![peer.id()]).await;
        }

        let soon = Duration::from_secs(5);
        deliver(&pair.a_topics, Topic::Health, b"2", &mut received, soon)
            .await
            .expect("B hears A");
    }

    #[tokio::test]
    async fn a_link_that_only_one_node_sees_ends() {
        let pair = pair().await;
        let mut received = pair.a_topics.subscribe(Topic::Health);
        let soon = Duration::from_secs(10);
        deliver(&pair.b_topics, Topic::Health, b"1", &mut received, soon)
            .await
            .expect("A hears B");
        let (a, b) = (pair.a.id(), pair.b.id());

        // Both see it, so nothing happens.
        pair.b.links.part(&pair.b.endpoint, &[a]).await;
        assert!(pair.a.links.is_neighbour(Topic::Health, &b));

        for topic in Topic::ALL {
            pair.b.links.set_neighbour(topic, a, false);
        }
        pair.b.links.part(&pair.b.endpoint, &[a]).await;
        let linked_again = async {
            while !(pair.a.links.is_neighbour(Topic::Health, &b)
                && pair.b.links.is_neighbour(Topic::Health, &a))
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(soon, linked_again)
            .await
            .expect("both see a new link");
        while received.try_recv().is_ok() {}
        deliver(&pair.b_topics, Topic::Health, b"2", &mut received, soon)
            .await
            .expect("A hears B again");
    }
}
