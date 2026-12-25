//! Members are dialable by node id (D2.1): the endpoint learns the direct
//! addresses every member reported in the node registry, so gossip, which
//! bootstraps by node id, and everything else can dial a member without
//! n0's address lookup. It only learns an address once the member answered
//! there (`who`).

use iroh::address_lookup::MemoryLookup;
use iroh::{EndpointAddr, PublicKey, TransportAddr};
use n0_future::{BufferedStreamExt, StreamExt};
use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use crate::node_registry::NodeRegistry;
use crate::who::Asker;

/// How often the addresses are read again without a new report, and the
/// members that are no gossip neighbours yet are asked again.
const REFRESH_INTERVAL: Duration = Duration::from_secs(15);
/// How long it counts who answered at an address.
const TRUSTED: Duration = Duration::from_secs(60);
/// How long an address that did not answer is left alone.
const SILENT: Duration = Duration::from_secs(10);
/// How many addresses are asked at the same time.
const AT_ONCE: usize = 64;

/// Who is at the addresses the members reported.
#[derive(Debug)]
pub(crate) struct AddressBook {
    lookup: MemoryLookup,
    registry: NodeRegistry,
    own_id: PublicKey,
    asker: Asker,
    answers: HashMap<SocketAddr, (Option<PublicKey>, Instant)>,
}

impl AddressBook {
    pub(crate) fn new(
        lookup: MemoryLookup,
        registry: NodeRegistry,
        own_id: PublicKey,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            lookup,
            registry,
            own_id,
            asker: Asker::new()?,
            answers: HashMap::new(),
        })
    }

    /// Asks at the addresses of all members who is there, and puts where
    /// each member answered, and the member relays, into the lookup,
    /// replacing what it held for them. `found` gets each member that has
    /// a new address. Returns the members.
    pub(crate) async fn refresh(
        &mut self,
        found: impl Fn(PublicKey),
    ) -> anyhow::Result<Vec<PublicKey>> {
        // A member behind NAT is reached through the member relays (D2.5);
        // iroh tries each, and the member's home relay answers.
        let relays: Vec<TransportAddr> = self
            .registry
            .relay_reports()
            .await?
            .into_iter()
            .filter_map(|report| report.url.parse().ok())
            .map(TransportAddr::Relay)
            .collect();
        let mut members = Vec::new();
        let mut addrs = BTreeSet::new();
        for report in self.registry.list_nodes().await? {
            // Where this node was may be another one now.
            addrs.extend(report.addrs);
            match PublicKey::from_bytes(&report.node_id) {
                Ok(node_id) if node_id != self.own_id => members.push(node_id),
                _ => {}
            }
        }
        self.answers.retain(|addr, _| addrs.contains(addr));
        for member in &members {
            self.publish(*member, &relays);
        }

        let now = Instant::now();
        addrs.retain(|addr| match self.answers.get(addr) {
            Some((Some(_), at)) => now.duration_since(*at) >= TRUSTED,
            Some((None, at)) => now.duration_since(*at) >= SILENT,
            None => true,
        });
        let asker = self.asker.clone();
        let mut asked = n0_future::stream::iter(addrs)
            .map(|addr| {
                let asker = asker.clone();
                async move { (addr, asker.who_is_at(addr).await) }
            })
            .buffered_unordered(AT_ONCE);
        while let Some((addr, holder)) = asked.next().await {
            let before = self.answers.insert(addr, (holder, Instant::now()));
            let before = before.and_then(|(holder, _)| holder);
            if before == holder {
                continue;
            }
            for member in [before, holder].into_iter().flatten() {
                if members.contains(&member) && !self.publish(member, &relays) {
                    // Another node may take the address any time.
                    self.lookup.remove_endpoint_info(member);
                }
            }
            if let Some(member) = holder.filter(|holder| members.contains(holder)) {
                found(member);
            }
        }
        Ok(members)
    }

    /// Gives the endpoint what is known of a member. Without anything it
    /// keeps what a ticket said.
    fn publish(&self, member: PublicKey, relays: &[TransportAddr]) -> bool {
        let direct = self
            .answers
            .iter()
            .filter(|(_, (holder, _))| *holder == Some(member))
            .map(|(addr, _)| TransportAddr::Ip(*addr));
        let addr = EndpointAddr::from_parts(member, direct.chain(relays.iter().cloned()));
        let known = !addr.is_empty();
        if known {
            self.lookup.set_endpoint_info(addr);
        }
        known
    }
}

/// Keeps the book fresh: at start, whenever a node or relay report arrives,
/// and every 15 s. `on_members` gets a member as soon as it is found, and
/// the members after each refresh.
pub(crate) async fn keep_fresh(
    mut book: AddressBook,
    on_members: impl Fn(Vec<PublicKey>) + Send + 'static,
) {
    let events = match book.registry.node_report_events().await {
        Ok(events) => events,
        Err(e) => {
            tracing::error!(error = %e, "cannot watch for node reports");
            return;
        }
    };
    let mut events = std::pin::pin!(events);
    // A new member relay is a new way to reach every member.
    let relays = match book.registry.relay_report_events().await {
        Ok(relays) => relays,
        Err(e) => {
            tracing::error!(error = %e, "cannot watch for relay reports");
            return;
        }
    };
    let mut relays = std::pin::pin!(relays);
    let mut interval = tokio::time::interval(REFRESH_INTERVAL);
    loop {
        match book.refresh(|member| on_members(vec![member])).await {
            Ok(members) => on_members(members),
            Err(e) => tracing::warn!(error = %e, "could not refresh the members' addresses"),
        }
        tokio::select! {
            _ = interval.tick() => {}
            event = events.next() => if event.is_none() {
                return;
            },
            event = relays.next() => if event.is_none() {
                return;
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::removal::{NodeRemoval, RemovalClaims};
    use crate::signed::tests::root_key;
    use crate::test_support::{TestNode, test_node, test_node_with_lookup};

    fn book(lookup: &MemoryLookup, registry: &NodeRegistry, node: &TestNode) -> AddressBook {
        AddressBook::new(lookup.clone(), registry.clone(), node.id()).unwrap()
    }

    fn addrs(node: &TestNode) -> Vec<SocketAddr> {
        node.endpoint.addr().ip_addrs().copied().collect()
    }

    #[tokio::test]
    async fn members_that_came_back_with_each_others_addresses_are_dialable() {
        let key = root_key();
        let lookup = MemoryLookup::new();
        let a = test_node_with_lookup(Some(lookup.clone())).await;
        let cluster_id = a.found(&key);
        let registry = a.registry().await;
        let (b, c) = (test_node().await, test_node().await);
        for (node, reported) in [(&b, addrs(&c)), (&c, addrs(&b))] {
            let claims =
                crate::join::JoinClaims::new(cluster_id, node.id(), Duration::from_secs(60));
            let token = crate::join::JoinToken::sign(&key, &claims);
            registry.admit(node.id(), &token).await.unwrap();
            registry
                .register_as(&a.docs, &node.key, reported)
                .await
                .unwrap();
        }

        book(&lookup, &registry, &a).refresh(|_| ()).await.unwrap();

        for node in [&b, &c] {
            let connecting = a
                .endpoint
                .connect(EndpointAddr::new(node.id()), iroh_blobs::ALPN);
            let connected = tokio::time::timeout(Duration::from_secs(10), connecting)
                .await
                .expect("connecting does not time out");
            assert_eq!(connected.unwrap().remote_id(), node.id());
        }
    }

    #[tokio::test]
    async fn a_member_is_dialable_by_id_after_refresh() {
        let key = root_key();
        let lookup = MemoryLookup::new();
        let a = test_node_with_lookup(Some(lookup.clone())).await;
        let cluster_id = a.found(&key);
        let registry = a.registry().await;
        let b = test_node_with_lookup(None).await;
        let token = crate::join::JoinToken::sign(
            &key,
            &crate::join::JoinClaims::new(cluster_id, b.id(), Duration::from_secs(60)),
        );
        registry.admit(b.id(), &token).await.unwrap();
        let b_addrs = b.endpoint.addr().ip_addrs().copied().collect();
        registry
            .register_as(&a.docs, &b.key, b_addrs)
            .await
            .unwrap();

        book(&lookup, &registry, &a).refresh(|_| ()).await.unwrap();

        let connected = tokio::time::timeout(
            Duration::from_secs(10),
            a.endpoint
                .connect(EndpointAddr::new(b.id()), iroh_blobs::ALPN),
        )
        .await
        .expect("connecting does not time out");
        assert_eq!(connected.unwrap().remote_id(), b.id());
    }

    #[tokio::test]
    async fn a_removed_node_is_not_added() {
        let key = root_key();
        let a = test_node().await;
        let cluster_id = a.found(&key);
        let registry = a.registry().await;
        let b = test_node().await;
        let token = crate::join::JoinToken::sign(
            &key,
            &crate::join::JoinClaims::new(cluster_id, b.id(), Duration::from_secs(60)),
        );
        registry.admit(b.id(), &token).await.unwrap();
        registry
            .register_as(&a.docs, &b.key, vec!["127.0.0.1:1".parse().unwrap()])
            .await
            .unwrap();
        let removal = NodeRemoval::sign(&key, &RemovalClaims::new(cluster_id, b.id()));
        assert!(registry.remove(&removal).await.unwrap());
        let lookup = MemoryLookup::new();

        let members = book(&lookup, &registry, &a).refresh(|_| ()).await.unwrap();

        assert!(members.is_empty());
        assert!(lookup.get_endpoint_info(b.id()).is_none());
    }
}
