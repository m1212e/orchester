//! The container network (D6, §17): subnet claims, the helper's devices,
//! the iroh path and space isolation.

pub(crate) mod forward;
pub(crate) mod host;
pub(crate) mod isolation;
pub(crate) mod path;
pub(crate) mod subnets;
pub(crate) mod v6;
pub(crate) mod wireguard;

use std::net::Ipv4Addr;
use std::sync::Arc;

/// The overlay prefix every node claims its /24 in (Q13).
pub(crate) const OVERLAY_PREFIX: (Ipv4Addr, u8) = helper::net::OVERLAY_PREFIX;

/// The node's own address in its subnet: `.1`.
pub(crate) fn node_address(subnet: [u8; 3]) -> Ipv4Addr {
    Ipv4Addr::new(subnet[0], subnet[1], subnet[2], 1)
}

/// How long `keep_tun` waits before it asks an unreachable helper again.
const TUN_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// Sets up `orch0` with this node's address once it owns a subnet, and
/// again when its subnet changes (D6.2). `tun` carries the node's address
/// while `orch0` has it. Without a reachable helper it logs one warning
/// and the node runs without a network, asking again every 5 s (the
/// helper may start after the daemon).
pub(crate) async fn keep_tun(
    host: Arc<dyn host::NetHost>,
    v6_prefix: std::net::Ipv6Addr,
    mut subnet: tokio::sync::watch::Receiver<Option<[u8; 3]>>,
    tun: tokio::sync::watch::Sender<Option<Ipv4Addr>>,
) {
    let mut warned = false;
    loop {
        let owned = *subnet.borrow_and_update();
        if let Some(owned) = owned {
            let address = node_address(owned);
            let address_v6 = ipnet::Ipv6Net::new(v6::mirror(v6_prefix, address), 48)
                .expect("48 is a valid prefix length");
            match host.create_tun(address, OVERLAY_PREFIX.1, address_v6).await {
                Ok(()) => {
                    tracing::info!(%address, "the overlay device orch0 is up");
                    tun.send_replace(Some(address));
                }
                Err(e) => {
                    if warned {
                        tracing::debug!(error = %e, "the overlay network is still not set up");
                    } else {
                        tracing::warn!(error = %e, "could not set up the overlay network; running without one until the helper answers");
                        warned = true;
                    }
                    tun.send_replace(None);
                    tokio::select! {
                        () = tokio::time::sleep(TUN_RETRY) => continue,
                        changed = subnet.changed() => if changed.is_err() { return } else { continue },
                    }
                }
            }
        }
        if subnet.changed().await.is_err() {
            return;
        }
    }
}

/// A node's network report under `net/<id>` (postcard, Q10): the /24 it
/// claims and its WireGuard key and port.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct NetReport {
    pub(crate) node_id: [u8; 32],
    /// The first three octets of the claimed /24.
    pub(crate) subnet: [u8; 3],
    pub(crate) claimed_at_ms: u64,
    pub(crate) wg_public: [u8; 32],
    pub(crate) wg_port: u16,
}

/// The UDP port WireGuard listens on (configurable in a later phase).
pub(crate) const WG_PORT: u16 = 51820;

/// The node's WireGuard key pair `(private, public)`: X25519, generated on
/// first start and kept in `redb`.
pub(crate) fn wg_keys(db: &db::Db) -> anyhow::Result<([u8; 32], [u8; 32])> {
    let store = db.wg_key();
    let private = match store.get()? {
        Some(private) => private,
        None => {
            // 32 random bytes; X25519 clamps them.
            let private = iroh::SecretKey::generate().to_bytes();
            store.set(&private)?;
            private
        }
    };
    let public = curve25519_dalek::MontgomeryPoint::mul_base_clamped(private).to_bytes();
    Ok((private, public))
}

/// How often the claim is checked even when no report changes.
const RECHECK: std::time::Duration = std::time::Duration::from_secs(30);

/// Keeps this node's subnet claim (D6.1): it keeps its last claim while it
/// still wins, else claims the next free /24 and writes `net/<id>`; it
/// checks again whenever a `net/` or `nodes/` report changes. `subnet`
/// carries the /24 this node owns, once it owns one.
pub(crate) async fn keep_claim(
    registry: crate::node_registry::NodeRegistry,
    wg_public: [u8; 32],
    subnet: tokio::sync::watch::Sender<Option<[u8; 3]>>,
    subnets: tokio::sync::watch::Sender<std::collections::BTreeMap<iroh::PublicKey, [u8; 3]>>,
) {
    use n0_future::StreamExt;
    let events = match registry.net_report_events().await {
        Ok(events) => events,
        Err(e) => {
            tracing::error!(error = %e, "cannot watch the network reports");
            return;
        }
    };
    let mut events = std::pin::pin!(events);
    loop {
        match check_claim(&registry, wg_public).await {
            Ok((owned, assigned)) => {
                subnets.send_if_modified(|current| {
                    let changed = *current != assigned;
                    *current = assigned;
                    changed
                });
                subnet.send_if_modified(|current| {
                    let changed = *current != owned;
                    if changed {
                        tracing::info!(subnet = ?owned, "this node's overlay subnet");
                    }
                    *current = owned;
                    changed
                });
            }
            Err(e) => tracing::warn!(error = %e, "could not check this node's subnet claim"),
        }
        tokio::select! {
            event = events.next() => if event.is_none() { return },
            () = tokio::time::sleep(RECHECK) => {}
        }
    }
}

/// One round of [`keep_claim`]: the subnet this node owns after it, if
/// any, and the subnets of all members.
async fn check_claim(
    registry: &crate::node_registry::NodeRegistry,
    wg_public: [u8; 32],
) -> anyhow::Result<(
    Option<[u8; 3]>,
    std::collections::BTreeMap<iroh::PublicKey, [u8; 3]>,
)> {
    let own = registry.own_id()?;
    let members = crate::health::member_ids(registry).await?;
    let reports = registry.net_reports().await?;
    let assigned = subnets::assign(&reports, &members);
    let previous = reports
        .iter()
        .find(|report| report.node_id == *own.as_bytes());
    if let Some(&subnet) = assigned.get(&own) {
        let report = previous.expect("an assigned subnet has a report");
        if report.wg_public != wg_public || report.wg_port != WG_PORT {
            registry
                .report_net(&NetReport {
                    wg_public,
                    wg_port: WG_PORT,
                    ..report.clone()
                })
                .await?;
        }
        return Ok((Some(subnet), assigned));
    }
    // A node that is not listed yet (before its first sync) waits, so it
    // does not claim against an empty view of the cluster.
    if !members.contains(&own) {
        return Ok((None, assigned));
    }
    let taken = assigned.values().copied().collect();
    let Some(subnet) = subnets::next_claim(own, &taken) else {
        tracing::warn!("every subnet of the overlay is taken; this node gets no network");
        return Ok((None, assigned));
    };
    if previous.is_some() {
        tracing::warn!(
            ?subnet,
            "another node won this node's subnet; claiming a new one"
        );
    }
    let claimed_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    registry
        .report_net(&NetReport {
            node_id: *own.as_bytes(),
            subnet,
            claimed_at_ms,
            wg_public,
            wg_port: WG_PORT,
        })
        .await?;
    // It owns the subnet once the next round sees its claim win.
    Ok((None, assigned))
}

/// Starts the iroh path once `orch0` is up (D6.3): attaches to the device
/// and forwards packets between it and the other members. Without `orch0`
/// the forwarder does not start.
pub(crate) async fn start_forwarder(
    endpoint: iroh::Endpoint,
    mut tun: tokio::sync::watch::Receiver<Option<Ipv4Addr>>,
    subnets: tokio::sync::watch::Receiver<std::collections::BTreeMap<iroh::PublicKey, [u8; 3]>>,
    v6_prefix: std::net::Ipv6Addr,
    reachable: tokio::sync::watch::Receiver<forward::Reachable>,
    protocol: forward::NetProtocol,
) {
    if tun.wait_for(Option::is_some).await.is_err() {
        return;
    }
    let device = match forward::TunDevice::open() {
        Ok(device) => device,
        Err(e) => {
            tracing::warn!(error = %e, "could not open orch0; the iroh path does not run");
            return;
        }
    };
    let forwarder =
        forward::Forwarder::new(endpoint, Arc::new(device), subnets, v6_prefix, reachable);
    let _ = protocol.forwarder.set(forwarder.clone());
    tracing::info!("forwarding overlay packets over iroh");
    forwarder.run().await;
}

/// How often a node measures and gossips which members it reaches (D6.8).
const REACHABLE_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a member's gossiped reachable set counts.
const REACHABLE_FOR: std::time::Duration = std::time::Duration::from_secs(35);

/// Measures every 10 s which members this node reaches on the iroh path,
/// gossips it as `TopologyMessage::Reachable`, and keeps `reachable` in
/// step with its own set and the members' gossiped ones (D6.8). A set
/// not heard again within 35 s, or of a node that is no member, is
/// dropped.
pub(crate) async fn keep_reachable(
    node: crate::node::Node,
    reachable: tokio::sync::watch::Sender<forward::Reachable>,
) {
    use crate::gossip::Topic;
    use crate::gossip::messages::TopologyMessage;
    use std::collections::{BTreeMap, BTreeSet};
    use tokio::sync::broadcast::error::RecvError;
    use tokio::time::Instant;

    let Ok(own) = node.registry.own_id() else {
        return;
    };
    let mut heard = node.topics.subscribe(Topic::Topology);
    let mut sets: BTreeMap<iroh::PublicKey, (Instant, BTreeSet<iroh::PublicKey>)> = BTreeMap::new();
    let mut members: Vec<iroh::PublicKey> = Vec::new();
    let mut tick = tokio::time::interval(REACHABLE_EVERY);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                match crate::health::member_ids(&node.registry).await {
                    Ok(current) => members = current,
                    Err(e) => tracing::debug!(error = %e, "could not list the members"),
                }
                if let Some(forwarder) = node.forwarder.get() {
                    let reached = forwarder.probe(&members).await;
                    let message = TopologyMessage::Reachable {
                        peers: reached.iter().map(|peer| *peer.as_bytes()).collect(),
                    };
                    sets.insert(own, (Instant::now(), reached));
                    if let Err(e) = node.topics.broadcast(Topic::Topology, message.to_bytes()).await {
                        tracing::debug!(error = %e, "could not gossip the reachable members");
                    }
                }
            }
            received = heard.recv() => match received {
                Ok((sender, payload)) => {
                    let Ok(TopologyMessage::Reachable { peers }) = TopologyMessage::from_bytes(&payload) else {
                        continue;
                    };
                    let peers = peers
                        .iter()
                        .filter_map(|peer| iroh::PublicKey::from_bytes(peer).ok())
                        .collect();
                    sets.insert(sender, (Instant::now(), peers));
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            },
        }
        sets.retain(|id, (at, _)| members.contains(id) && at.elapsed() < REACHABLE_FOR);
        let current: forward::Reachable = sets
            .iter()
            .map(|(id, (_, peers))| (*id, peers.clone()))
            .collect();
        reachable.send_if_modified(|known| {
            let changed = *known != current;
            *known = current;
            changed
        });
    }
}

/// How often the isolation rules are recomputed without a report change.
const FIREWALL_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// Keeps the isolation rules (D6.5) in step with the containers' addresses
/// in the `status/` reports: recomputes them on every change of a report
/// and applies them when they differ from the last applied ones.
pub(crate) async fn keep_firewall(node: crate::node::Node) {
    use n0_future::StreamExt;
    let Some(host) = node.net_host.clone() else {
        return;
    };
    let mut tun = node.tun.clone();
    if tun.wait_for(Option::is_some).await.is_err() {
        return;
    }
    let events = match node.registry.status_report_events().await {
        Ok(events) => events,
        Err(e) => {
            tracing::error!(error = %e, "cannot watch the container reports");
            return;
        }
    };
    let mut events = std::pin::pin!(events);
    let mut applied: Option<host::Allowed> = None;
    loop {
        match firewall_rules(&node.registry).await {
            Ok(allowed) if applied.as_ref() != Some(&allowed) => {
                let allowed_v6 = isolation::allowed_sources_v6(node.v6_prefix, &allowed);
                match host.apply_firewall(allowed.clone(), allowed_v6).await {
                    Ok(()) => {
                        tracing::debug!(containers = allowed.len(), "applied the isolation rules");
                        applied = Some(allowed);
                    }
                    Err(e) => tracing::warn!(error = %e, "could not apply the isolation rules"),
                }
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "could not compute the isolation rules"),
        }
        tokio::select! {
            event = events.next() => if event.is_none() { return },
            () = tokio::time::sleep(FIREWALL_EVERY) => {}
        }
    }
}

/// The isolation rules for this node's containers, from every member's
/// `status/` report.
async fn firewall_rules(
    registry: &crate::node_registry::NodeRegistry,
) -> anyhow::Result<host::Allowed> {
    let own = registry.own_id()?;
    let reports = registry.container_reports().await?;
    let addressed =
        |report: &crate::node_registry::NodeContainers| -> Vec<(Ipv4Addr, types::SpacePath)> {
            report
                .containers
                .iter()
                .filter_map(|c| Some((c.address?, c.container.space.clone())))
                .collect()
        };
    let local = reports.get(&own).map(addressed).unwrap_or_default();
    let all: Vec<_> = reports.values().flat_map(addressed).collect();
    Ok(isolation::allowed_sources(&local, &all))
}
