//! The direct path (D6.6, Q12): this node's side of `orchwg0`. It keeps
//! the helper's WireGuard configuration in step with the members' `net/`
//! and `nodes/` reports, and routes each peer's /24 over WireGuard once a
//! handshake proved the path (D6.7, `path::choose`).

use super::host::{NetHost, WgPeerStatus};
use helper::protocol::{PeerPath, WgPeerDual};
use iroh::PublicKey;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

/// The path each peer's subnet is routed over, as this node last set it.
pub(crate) type NetPaths = Arc<Mutex<BTreeMap<PublicKey, PeerPath>>>;

/// How often the handshakes are read and the routes chosen again.
const EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// How long one endpoint of a peer is tried before the next one.
const ENDPOINT_TRIAL_SECS: u64 = 30;

/// A handshake older than this means the endpoint does not work.
const STALE_SECS: u64 = 180;

/// A peer as this node wants it on `orchwg0`, every endpoint listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) public_key: [u8; 32],
    pub(crate) endpoints: Vec<SocketAddr>,
    pub(crate) subnet: [u8; 3],
}

/// The members other than `own` that own a subnet and report a WireGuard
/// key, with their reported addresses at their WireGuard port.
pub(crate) fn candidates(
    own: PublicKey,
    subnets: &BTreeMap<PublicKey, [u8; 3]>,
    reports: &[super::NetReport],
    entries: &[types::NodeRegistryEntry],
) -> BTreeMap<PublicKey, Candidate> {
    subnets
        .iter()
        .filter(|(id, _)| **id != own)
        .filter_map(|(id, subnet)| {
            let report = reports.iter().find(|r| r.node_id == *id.as_bytes())?;
            let addrs = entries
                .iter()
                .find(|entry| entry.node_id == *id.as_bytes())
                .map(|entry| entry.addrs.as_slice())
                .unwrap_or_default();
            let mut endpoints: Vec<SocketAddr> = Vec::new();
            for addr in addrs {
                let endpoint = SocketAddr::new(addr.ip(), report.wg_port);
                if usable(addr.ip()) && !endpoints.contains(&endpoint) {
                    endpoints.push(endpoint);
                }
            }
            Some((
                *id,
                Candidate {
                    public_key: report.wg_public,
                    endpoints,
                    subnet: *subnet,
                },
            ))
        })
        .collect()
}

/// Whether another node can send to `ip`.
fn usable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local(),
        IpAddr::V6(ip) => !ip.is_loopback() && !ip.is_unspecified() && !ip.is_unicast_link_local(),
    }
}

/// What this node remembers about a peer of `orchwg0`.
#[derive(Debug, Clone)]
struct PeerState {
    /// When it was first configured (s since the epoch).
    configured_at: u64,
    /// Which of its endpoints is in use, and since when.
    endpoint: usize,
    endpoint_since: u64,
    path: PeerPath,
    subnet: [u8; 3],
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Keeps `orchwg0` configured with the members as peers once `orch0` is
/// up (D6.6), and every 5 s routes each peer's subnet over the path its
/// handshakes call for (D6.7). Without WireGuard on this host every peer
/// stays on the iroh path.
pub(crate) async fn keep_wireguard(node: crate::node::Node, private_key: [u8; 32]) {
    use n0_future::StreamExt;
    let Some(host) = node.net_host.clone() else {
        return;
    };
    let mut tun = node.tun.clone();
    let events = match node.registry.net_report_events().await {
        Ok(events) => events,
        Err(e) => {
            tracing::error!(error = %e, "cannot watch the network reports");
            return;
        }
    };
    let mut events = std::pin::pin!(events);
    let mut peers: BTreeMap<PublicKey, PeerState> = BTreeMap::new();
    let mut applied: Option<(Ipv4Addr, Vec<WgPeerDual>)> = None;
    let mut warned = false;
    loop {
        let address = *tun.borrow_and_update();
        if let Some(address) = address {
            match round(
                &node,
                host.as_ref(),
                private_key,
                address,
                &mut peers,
                &mut applied,
            )
            .await
            {
                Ok(()) => warned = false,
                Err(e) if !warned => {
                    tracing::warn!(error = %e, "WireGuard is not set up; every peer uses the iroh path");
                    warned = true;
                }
                Err(e) => tracing::debug!(error = %e, "WireGuard is still not set up"),
            }
        }
        tokio::select! {
            event = events.next() => if event.is_none() { return },
            changed = tun.changed() => if changed.is_err() { return },
            () = tokio::time::sleep(EVERY) => {}
        }
    }
}

/// One round of [`keep_wireguard`].
async fn round(
    node: &crate::node::Node,
    host: &dyn NetHost,
    private_key: [u8; 32],
    address: Ipv4Addr,
    peers: &mut BTreeMap<PublicKey, PeerState>,
    applied: &mut Option<(Ipv4Addr, Vec<WgPeerDual>)>,
) -> anyhow::Result<()> {
    let own = node.registry.own_id()?;
    let subnets = node.subnets.borrow().clone();
    let reports = node.registry.net_reports().await?;
    let entries = node.registry.list_nodes().await?;
    let wanted = candidates(own, &subnets, &reports, &entries);
    let now = now_secs();
    let subnet_v6 = |subnet| super::v6::node_subnet(node.v6_prefix, subnet);

    // Peers that left go back to the iroh path.
    let gone: Vec<PublicKey> = peers
        .keys()
        .filter(|id| !wanted.contains_key(*id))
        .copied()
        .collect();
    for id in gone {
        if let Some(state) = peers.remove(&id)
            && state.path == PeerPath::WireGuard
            && let Err(e) = host
                .set_peer_route(state.subnet, subnet_v6(state.subnet), PeerPath::Iroh)
                .await
        {
            tracing::debug!(peer = %id, error = %e, "could not route a former peer's subnet back to orch0");
        }
        node.net_paths.lock().expect("paths lock").remove(&id);
    }

    let config: Vec<WgPeerDual> = wanted
        .iter()
        .map(|(id, candidate)| {
            let state = peers.entry(*id).or_insert(PeerState {
                configured_at: now,
                endpoint: 0,
                endpoint_since: now,
                path: PeerPath::Iroh,
                subnet: candidate.subnet,
            });
            if state.subnet != candidate.subnet {
                // A reclaimed subnet starts over on the iroh path.
                state.subnet = candidate.subnet;
                state.path = PeerPath::Iroh;
                state.configured_at = now;
                node.net_paths.lock().expect("paths lock").remove(id);
            }
            let mut endpoints = candidate.endpoints.clone();
            if !endpoints.is_empty() {
                let first = state.endpoint % endpoints.len();
                endpoints.rotate_left(first);
            }
            WgPeerDual {
                public_key: candidate.public_key,
                endpoints,
                subnet: candidate.subnet,
                subnet_v6: subnet_v6(candidate.subnet),
            }
        })
        .collect();
    if applied.as_ref() != Some(&(address, config.clone())) {
        let address_v6 = super::v6::mirror(node.v6_prefix, address);
        host.configure_wireguard(
            private_key,
            super::WG_PORT,
            address,
            address_v6,
            config.clone(),
        )
        .await?;
        *applied = Some((address, config));
        // A new peer starts on the iroh path until WireGuard proves itself.
        for (id, candidate) in &wanted {
            let known = node.net_paths.lock().expect("paths lock").contains_key(id);
            if !known {
                host.set_peer_route(
                    candidate.subnet,
                    subnet_v6(candidate.subnet),
                    PeerPath::Iroh,
                )
                .await?;
                node.net_paths
                    .lock()
                    .expect("paths lock")
                    .insert(*id, PeerPath::Iroh);
            }
        }
    }

    let status: Vec<WgPeerStatus> = host.wireguard_status().await?;
    for (id, candidate) in &wanted {
        let Some(state) = peers.get_mut(id) else {
            continue;
        };
        let handshake = status
            .iter()
            .find(|(key, ..)| *key == candidate.public_key)
            .and_then(|(_, handshake, ..)| *handshake);
        let path = super::path::choose(state.path, handshake, state.configured_at, now);
        if path != state.path {
            host.set_peer_route(candidate.subnet, subnet_v6(candidate.subnet), path)
                .await?;
            tracing::info!(
                peer = %id,
                ?path,
                reason = %match (path, handshake) {
                    (PeerPath::WireGuard, Some(at)) => format!("a WireGuard handshake {}s ago", now.saturating_sub(at)),
                    (_, Some(at)) => format!("the last WireGuard handshake was {}s ago", now.saturating_sub(at)),
                    (_, None) => "no WireGuard handshake".to_owned(),
                },
                "switched the overlay path to a peer"
            );
            state.path = path;
        }
        node.net_paths
            .lock()
            .expect("paths lock")
            .insert(*id, state.path);
        // An endpoint without a fresh handshake is replaced by the next.
        let fresh = handshake.is_some_and(|at| now.saturating_sub(at) < STALE_SECS);
        if !fresh
            && candidate.endpoints.len() > 1
            && now.saturating_sub(state.endpoint_since) >= ENDPOINT_TRIAL_SECS
        {
            state.endpoint = (state.endpoint + 1) % candidate.endpoints.len();
            state.endpoint_since = now;
            tracing::debug!(peer = %id, endpoint = state.endpoint, "trying the next WireGuard endpoint of a peer");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> PublicKey {
        iroh::SecretKey::from_bytes(&[seed; 32]).public()
    }

    #[test]
    fn candidates_are_the_other_members_with_a_subnet_and_a_key() {
        let (own, other, unreported) = (key(1), key(2), key(3));
        let subnets = BTreeMap::from([
            (own, [10, 213, 1]),
            (other, [10, 213, 2]),
            (unreported, [10, 213, 3]),
        ]);
        let report = |id: PublicKey, subnet| super::super::NetReport {
            node_id: *id.as_bytes(),
            subnet,
            claimed_at_ms: 0,
            wg_public: [id.as_bytes()[0]; 32],
            wg_port: 51820,
        };
        let entry = |id: PublicKey, addrs: &[&str]| types::NodeRegistryEntry {
            node_id: *id.as_bytes(),
            capabilities: Vec::new(),
            addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
        };
        let found = candidates(
            own,
            &subnets,
            &[report(own, [10, 213, 1]), report(other, [10, 213, 2])],
            &[entry(
                other,
                &[
                    "127.0.0.1:11204",
                    "172.20.0.3:11204",
                    "[fe80::1]:11204",
                    "172.20.0.3:11205",
                ],
            )],
        );
        assert_eq!(
            found,
            BTreeMap::from([(
                other,
                Candidate {
                    public_key: [other.as_bytes()[0]; 32],
                    endpoints: vec!["172.20.0.3:51820".parse().unwrap()],
                    subnet: [10, 213, 2],
                }
            )])
        );
    }
}
