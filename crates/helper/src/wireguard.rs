//! The direct path between nodes (D6.6, Q12): the kernel WireGuard
//! interface `orchwg0`, configured over netlink (`wireguard-control`, kernel
//! backend only), and the per-peer routes that pick `orchwg0` or `orch0`.

use crate::net::{OVERLAY_PREFIX, TUN};
use crate::protocol::{PeerPath, WgPeer, WgPeerDual};
use ipnet::Ipv6Net;
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use wireguard_control::{Backend, Device, DeviceUpdate, InterfaceName, Key, PeerConfigBuilder};

/// The WireGuard interface.
pub const WG: &str = "orchwg0";

/// How often a peer is sent a keepalive, so NAT mappings and the
/// handshake stay fresh.
pub const KEEPALIVE_SECS: u16 = 25;

/// What `orchwg0` is set to: the pure result of a `ConfigureWireGuard`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceConfig {
    pub private_key: [u8; 32],
    pub port: u16,
    /// The node's address on the interface, as a host route.
    pub address: Ipv4Addr,
    /// Its IPv6 counterpart (D6.9).
    pub address_v6: Option<Ipv6Addr>,
    pub peers: Vec<PeerConfig>,
}

/// One peer of [`DeviceConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerConfig {
    pub public_key: [u8; 32],
    /// The first endpoint the daemon listed; the daemon rotates them.
    pub endpoint: Option<SocketAddr>,
    /// The peer's subnets, as `(network, prefix length)`.
    pub allowed_ips: Vec<(IpAddr, u8)>,
    pub keepalive_secs: u16,
}

/// The /24 a subnet's first three octets name, if it lies in the overlay.
pub fn subnet_network(subnet: [u8; 3]) -> anyhow::Result<Ipv4Addr> {
    let network = Ipv4Addr::new(subnet[0], subnet[1], subnet[2], 0);
    anyhow::ensure!(
        crate::net::in_overlay(network),
        "The subnet {network}/24 is outside the overlay {}/{}",
        OVERLAY_PREFIX.0,
        OVERLAY_PREFIX.1
    );
    Ok(network)
}

/// Builds `orchwg0`'s configuration: each peer gets its /24 as allowed
/// IPs, a keepalive of 25 s and its first endpoint. Refuses addresses and
/// subnets outside the overlay, a peer with this node's own subnet, and
/// two peers with one key or one subnet.
pub fn device_config(
    private_key: [u8; 32],
    port: u16,
    address: Ipv4Addr,
    peers: &[WgPeer],
) -> anyhow::Result<DeviceConfig> {
    anyhow::ensure!(port != 0, "WireGuard needs a port");
    anyhow::ensure!(
        crate::net::in_overlay(address),
        "The node address {address} is outside the overlay {}/{}",
        OVERLAY_PREFIX.0,
        OVERLAY_PREFIX.1
    );
    let own = <[u8; 3]>::try_from(&address.octets()[..3]).expect("three octets");
    let mut keys = BTreeSet::new();
    let mut subnets = BTreeSet::from([own]);
    let mut configs = Vec::with_capacity(peers.len());
    for peer in peers {
        let network = subnet_network(peer.subnet)?;
        anyhow::ensure!(
            subnets.insert(peer.subnet),
            "The subnet {network}/24 is given twice, or is this node's own"
        );
        anyhow::ensure!(
            keys.insert(peer.public_key),
            "A WireGuard peer is given twice"
        );
        configs.push(PeerConfig {
            public_key: peer.public_key,
            endpoint: peer.endpoints.first().copied(),
            allowed_ips: vec![(IpAddr::V4(network), 24)],
            keepalive_secs: KEEPALIVE_SECS,
        });
    }
    Ok(DeviceConfig {
        private_key,
        port,
        address,
        address_v6: None,
        peers: configs,
    })
}

/// [`device_config`] for both families (D6.9): each peer also gets its
/// /64 as allowed IPs, and the interface the node's IPv6 address.
pub fn device_config_dual(
    private_key: [u8; 32],
    port: u16,
    address: Ipv4Addr,
    address_v6: Ipv6Addr,
    peers: &[WgPeerDual],
) -> anyhow::Result<DeviceConfig> {
    crate::net::validate_mirror(address, address_v6)?;
    let mut v6 = vec![address_v6];
    for peer in peers {
        crate::net::validate_subnet_v6(peer.subnet, peer.subnet_v6)?;
        v6.push(peer.subnet_v6.addr());
    }
    crate::net::validate_same_prefix(&v6)?;
    let v4: Vec<WgPeer> = peers.iter().map(WgPeerDual::v4).collect();
    let mut config = device_config(private_key, port, address, &v4)?;
    config.address_v6 = Some(address_v6);
    for (config, peer) in config.peers.iter_mut().zip(peers) {
        config
            .allowed_ips
            .push((IpAddr::V6(peer.subnet_v6.network()), 64));
    }
    Ok(config)
}

fn interface() -> InterfaceName {
    WG.parse().expect("orchwg0 is a valid interface name")
}

/// Applies `config` to `orchwg0`, creating it if needed: key and port,
/// the node's address, up, then the peers. Peers that are not listed are
/// removed; listed ones keep their sessions. Idempotent.
pub async fn configure(config: DeviceConfig) -> anyhow::Result<()> {
    let base = config.clone();
    // Creates the interface if it is missing.
    blocking(move || {
        DeviceUpdate::new()
            .set_private_key(Key(base.private_key))
            .set_listen_port(base.port)
            .apply(&interface(), Backend::Kernel)
    })
    .await
    .map_err(|e| {
        anyhow::anyhow!("Could not create {WG} (is the wireguard kernel module there?): {e}")
    })?;
    crate::net::ip(&["-4", "addr", "flush", "dev", WG]).await?;
    crate::net::ip(&["addr", "add", &format!("{}/32", config.address), "dev", WG]).await?;
    if let Some(address_v6) = config.address_v6
        && crate::net::ipv6_available()
    {
        crate::net::enable_ipv6_on(WG)?;
        crate::net::ip(&["-6", "addr", "flush", "dev", WG, "scope", "global"]).await?;
        crate::net::ip(&[
            "-6",
            "addr",
            "add",
            &format!("{address_v6}/128"),
            "dev",
            WG,
            "nodad",
        ])
        .await?;
    }
    crate::net::ip(&["link", "set", WG, "up"]).await?;
    // Packets of a peer arrive here while the reply may go over orch0
    // (each node picks its path on its own): loose reverse path checks.
    crate::net::enable_sysctl_value(&format!("/proc/sys/net/ipv4/conf/{WG}/rp_filter"), "2")?;
    blocking(move || {
        let current = Device::get(&interface(), Backend::Kernel)?;
        let wanted: BTreeSet<[u8; 32]> = config.peers.iter().map(|p| p.public_key).collect();
        let mut update = DeviceUpdate::new();
        for peer in &current.peers {
            if !wanted.contains(&peer.config.public_key.0) {
                update = update.remove_peer_by_key(&peer.config.public_key);
            }
        }
        for peer in &config.peers {
            let mut builder = PeerConfigBuilder::new(&Key(peer.public_key))
                .replace_allowed_ips()
                .set_persistent_keepalive_interval(peer.keepalive_secs);
            for (ip, cidr) in &peer.allowed_ips {
                builder = builder.add_allowed_ip(*ip, *cidr);
            }
            if let Some(endpoint) = peer.endpoint {
                builder = builder.set_endpoint(endpoint);
            }
            update = update.add_peer(builder);
        }
        update.apply(&interface(), Backend::Kernel)
    })
    .await
    .map_err(|e| anyhow::anyhow!("Could not configure {WG}: {e}"))
}

/// Each peer's key, last handshake (seconds since the epoch), and bytes
/// received and sent.
pub async fn status() -> anyhow::Result<Vec<([u8; 32], Option<u64>, u64, u64)>> {
    let device = blocking(|| Device::get(&interface(), Backend::Kernel))
        .await
        .map_err(|e| anyhow::anyhow!("Could not read {WG}: {e}"))?;
    Ok(device
        .peers
        .iter()
        .map(|peer| {
            let handshake = peer
                .stats
                .last_handshake_time
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|since| since.as_secs())
                .filter(|secs| *secs > 0);
            (
                peer.config.public_key.0,
                handshake,
                peer.stats.rx_bytes,
                peer.stats.tx_bytes,
            )
        })
        .collect())
}

/// Routes the /24 `subnet` over `orchwg0` or `orch0`.
pub async fn set_peer_route(subnet: [u8; 3], path: PeerPath) -> anyhow::Result<()> {
    let network = subnet_network(subnet)?;
    let device = match path {
        PeerPath::WireGuard => WG,
        PeerPath::Iroh => TUN,
    };
    crate::net::ip(&["route", "replace", &format!("{network}/24"), "dev", device]).await
}

/// [`set_peer_route`], and the peer's /64 too (D6.9).
pub async fn set_peer_route_dual(
    subnet: [u8; 3],
    subnet_v6: Ipv6Net,
    path: PeerPath,
) -> anyhow::Result<()> {
    crate::net::validate_subnet_v6(subnet, subnet_v6)?;
    set_peer_route(subnet, path).await?;
    if !crate::net::ipv6_available() {
        return Ok(());
    }
    let device = match path {
        PeerPath::WireGuard => WG,
        PeerPath::Iroh => TUN,
    };
    crate::net::ip(&[
        "-6",
        "route",
        "replace",
        &subnet_v6.to_string(),
        "dev",
        device,
    ])
    .await
}

/// Runs a netlink call off the async threads.
async fn blocking<T: Send + 'static>(
    call: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(call)
        .await
        .map_err(std::io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(seed: u8, subnet: [u8; 3], endpoints: &[&str]) -> WgPeer {
        WgPeer {
            public_key: [seed; 32],
            endpoints: endpoints.iter().map(|e| e.parse().unwrap()).collect(),
            subnet,
        }
    }

    #[test]
    fn peers_get_their_subnet_as_allowed_ips_and_keepalive() {
        let config = device_config(
            [1; 32],
            51820,
            Ipv4Addr::new(10, 213, 4, 1),
            &[
                peer(2, [10, 213, 5], &["172.20.0.3:51820", "192.168.1.3:51820"]),
                peer(3, [10, 213, 9], &[]),
            ],
        )
        .unwrap();

        assert_eq!(config.port, 51820);
        assert_eq!(config.private_key, [1; 32]);
        assert_eq!(config.address, Ipv4Addr::new(10, 213, 4, 1));
        assert_eq!(
            config.peers,
            vec![
                PeerConfig {
                    public_key: [2; 32],
                    endpoint: Some("172.20.0.3:51820".parse().unwrap()),
                    allowed_ips: vec![(IpAddr::V4(Ipv4Addr::new(10, 213, 5, 0)), 24)],
                    keepalive_secs: 25,
                },
                PeerConfig {
                    public_key: [3; 32],
                    endpoint: None,
                    allowed_ips: vec![(IpAddr::V4(Ipv4Addr::new(10, 213, 9, 0)), 24)],
                    keepalive_secs: 25,
                },
            ]
        );
    }

    #[test]
    fn refuses_a_subnet_outside_the_overlay() {
        let address = Ipv4Addr::new(10, 213, 4, 1);
        let outside = device_config([1; 32], 51820, address, &[peer(2, [10, 214, 5], &[])]);
        assert!(outside.is_err());
        let private = device_config([1; 32], 51820, address, &[peer(2, [192, 168, 1], &[])]);
        assert!(private.is_err());
        let own = device_config([1; 32], 51820, address, &[peer(2, [10, 213, 4], &[])]);
        assert!(own.is_err(), "a peer cannot take this node's own subnet");
        let twice = device_config(
            [1; 32],
            51820,
            address,
            &[peer(2, [10, 213, 5], &[]), peer(3, [10, 213, 5], &[])],
        );
        assert!(twice.is_err());
        let node_outside = device_config([1; 32], 51820, Ipv4Addr::new(10, 1, 4, 1), &[]);
        assert!(node_outside.is_err());
        assert!(set_peer_route_refuses_outside());
    }

    #[test]
    fn dual_peers_get_their_ipv6_subnet_too() {
        let config = device_config_dual(
            [1; 32],
            51820,
            Ipv4Addr::new(10, 213, 4, 1),
            "fd12:3456:789a:4::1".parse().unwrap(),
            &[WgPeerDual {
                public_key: [2; 32],
                endpoints: Vec::new(),
                subnet: [10, 213, 5],
                subnet_v6: "fd12:3456:789a:5::/64".parse().unwrap(),
            }],
        )
        .unwrap();
        assert_eq!(
            config.peers[0].allowed_ips,
            vec![
                (IpAddr::V4(Ipv4Addr::new(10, 213, 5, 0)), 24),
                (IpAddr::V6("fd12:3456:789a:5::".parse().unwrap()), 64),
            ]
        );
        assert_eq!(
            config.address_v6,
            Some("fd12:3456:789a:4::1".parse().unwrap())
        );

        let mismatched = device_config_dual(
            [1; 32],
            51820,
            Ipv4Addr::new(10, 213, 4, 1),
            "fd12:3456:789a:4::1".parse().unwrap(),
            &[WgPeerDual {
                public_key: [2; 32],
                endpoints: Vec::new(),
                subnet: [10, 213, 5],
                subnet_v6: "fd12:3456:789a:6::/64".parse().unwrap(),
            }],
        );
        assert!(mismatched.is_err(), "the /64 must mirror the /24");
    }

    fn set_peer_route_refuses_outside() -> bool {
        subnet_network([10, 214, 0]).is_err() && subnet_network([10, 213, 7]).is_ok()
    }
}
