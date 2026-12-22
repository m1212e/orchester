//! Members are dialable by node id (D2.1): the endpoint learns the direct
//! addresses every member reported in the node registry, so gossip, which
//! bootstraps by node id, and everything else can dial a member without
//! n0's address lookup.

use iroh::address_lookup::MemoryLookup;
use iroh::{EndpointAddr, PublicKey, TransportAddr};
use n0_future::StreamExt;
use std::time::Duration;

use crate::node_registry::NodeRegistry;

/// How often the addresses are read again without a new report, and the
/// members that are no gossip neighbours yet are asked again.
const REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// Puts the reported direct addresses of every listed member but this node,
/// and the member relays, into `lookup`, replacing what it held for them.
/// Returns the members.
pub(crate) async fn refresh(
    lookup: &MemoryLookup,
    registry: &NodeRegistry,
    own_id: PublicKey,
) -> anyhow::Result<Vec<PublicKey>> {
    // A member behind NAT is reached through the member relays (D2.5); iroh
    // tries each, and the member's home relay answers.
    let relays: Vec<TransportAddr> = registry
        .relay_reports()
        .await?
        .into_iter()
        .filter_map(|report| report.url.parse().ok())
        .map(TransportAddr::Relay)
        .collect();
    let mut members = Vec::new();
    for report in registry.list_nodes().await? {
        let Ok(node_id) = PublicKey::from_bytes(&report.node_id) else {
            continue;
        };
        if node_id == own_id {
            continue;
        }
        members.push(node_id);
        if report.addrs.is_empty() && relays.is_empty() {
            // Nothing new: what is known of it may still work.
            continue;
        }
        let addr = EndpointAddr::from_parts(
            node_id,
            report
                .addrs
                .iter()
                .copied()
                .map(TransportAddr::Ip)
                .chain(relays.iter().cloned()),
        );
        if report.addrs.is_empty() {
            // Its report is not readable now: keep the known addresses.
            lookup.add_endpoint_info(addr);
        } else {
            lookup.set_endpoint_info(addr);
        }
    }
    Ok(members)
}

/// Keeps `lookup` fresh: at start, whenever a node or relay report arrives,
/// and every 15 s. `on_members` gets the members after each refresh.
pub(crate) async fn keep_fresh(
    lookup: MemoryLookup,
    registry: NodeRegistry,
    own_id: PublicKey,
    on_members: impl Fn(Vec<PublicKey>) + Send + 'static,
) {
    let events = match registry.node_report_events().await {
        Ok(events) => events,
        Err(e) => {
            tracing::error!(error = %e, "cannot watch for node reports");
            return;
        }
    };
    let mut events = std::pin::pin!(events);
    // A new member relay is a new way to reach every member.
    let relays = match registry.relay_report_events().await {
        Ok(relays) => relays,
        Err(e) => {
            tracing::error!(error = %e, "cannot watch for relay reports");
            return;
        }
    };
    let mut relays = std::pin::pin!(relays);
    let mut interval = tokio::time::interval(REFRESH_INTERVAL);
    loop {
        match refresh(&lookup, &registry, own_id).await {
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
    use crate::test_support::{test_node, test_node_with_lookup};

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

        refresh(&lookup, &registry, a.id()).await.unwrap();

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

        let members = refresh(&lookup, &registry, a.id()).await.unwrap();

        assert!(members.is_empty());
        assert!(lookup.get_endpoint_info(b.id()).is_none());
    }
}
