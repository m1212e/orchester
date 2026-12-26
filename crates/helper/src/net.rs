//! The overlay's devices on the host (D6.2, §17): the TUN device `orch0`
//! and each container's network namespace and veth pair.
//!
//! Nearly everything runs as `ip` commands with fixed argument lists, never a
//! shell; interface and namespace names are only ever built here from the
//! container's id.

use crate::protocol::HelperContainerId;
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;

/// The overlay prefix: containers' and nodes' addresses lie in it.
pub const OVERLAY_PREFIX: (Ipv4Addr, u8) = (Ipv4Addr::new(10, 213, 0, 0), 16);

/// The TUN device the iroh path reads and writes (D6.3).
pub const TUN: &str = "orch0";

/// Its MTU: small enough for a QUIC datagram on any path.
pub const TUN_MTU: u16 = 1280;

/// The longest interface name the kernel takes (IFNAMSIZ less the NUL).
const MAX_IFNAME: usize = 15;

/// The host end of the container's veth pair: `oc` and the first 10 hex
/// digits of its id's hash.
pub fn host_interface(id: &HelperContainerId) -> String {
    let name = format!("oc{}", &id.hash()[..10]);
    debug_assert!(name.len() <= MAX_IFNAME);
    name
}

/// The name of the container's network namespace under `/run/netns`.
pub fn netns_name(id: &HelperContainerId) -> String {
    format!("orchester-{}", id.hash())
}

/// Where the container's network namespace is mounted.
pub fn netns_path(id: &HelperContainerId) -> PathBuf {
    PathBuf::from("/run/netns").join(netns_name(id))
}

/// Whether `address` lies in the overlay prefix.
pub fn in_overlay(address: Ipv4Addr) -> bool {
    let (prefix, len) = OVERLAY_PREFIX;
    let mask = u32::MAX << (32 - u32::from(len));
    u32::from(address) & mask == u32::from(prefix)
}

/// Refuses a container network whose address or gateway is outside the
/// overlay, or equal.
pub fn validate_container_network(address: Ipv4Addr, gateway: Ipv4Addr) -> anyhow::Result<()> {
    for (what, ip) in [("address", address), ("gateway", gateway)] {
        anyhow::ensure!(
            in_overlay(ip),
            "The container's {what} {ip} is outside the overlay {}/{}",
            OVERLAY_PREFIX.0,
            OVERLAY_PREFIX.1
        );
    }
    anyhow::ensure!(
        address != gateway,
        "The container's address {address} is its gateway"
    );
    Ok(())
}

/// Refuses a TUN address outside the overlay, or a prefix length other
/// than the overlay's.
pub fn validate_tun(address: Ipv4Addr, prefix_len: u8) -> anyhow::Result<()> {
    anyhow::ensure!(
        in_overlay(address),
        "The node address {address} is outside the overlay {}/{}",
        OVERLAY_PREFIX.0,
        OVERLAY_PREFIX.1
    );
    anyhow::ensure!(
        prefix_len == OVERLAY_PREFIX.1,
        "The node address must have the overlay's prefix length {}, not {prefix_len}",
        OVERLAY_PREFIX.1
    );
    Ok(())
}

/// Whether `v6` is the IPv6 counterpart of `v4` (D6.9): a ULA whose
/// subnet id is `00<third octet>` and whose interface id is the last octet.
pub fn mirrors(v4: Ipv4Addr, v6: Ipv6Addr) -> bool {
    let (v4, v6) = (v4.octets(), v6.octets());
    v6[0] == 0xfd && v6[6..8] == [0, v4[2]] && v6[8..15] == [0; 7] && v6[15] == v4[3]
}

/// Refuses an IPv6 address that does not mirror its IPv4 one.
pub fn validate_mirror(v4: Ipv4Addr, v6: Ipv6Addr) -> anyhow::Result<()> {
    anyhow::ensure!(
        mirrors(v4, v6),
        "The IPv6 address {v6} is not the counterpart of {v4} in the overlay"
    );
    Ok(())
}

/// Refuses an IPv6 /64 that is not the counterpart of the /24 `subnet`.
pub fn validate_subnet_v6(subnet: [u8; 3], subnet_v6: Ipv6Net) -> anyhow::Result<()> {
    let network = Ipv4Addr::new(subnet[0], subnet[1], subnet[2], 0);
    anyhow::ensure!(
        subnet_v6.prefix_len() == 64
            && subnet_v6.addr() == subnet_v6.network()
            && mirrors(network, subnet_v6.addr()),
        "The IPv6 subnet {subnet_v6} is not the counterpart of {network}/24"
    );
    Ok(())
}

/// Refuses IPv6 values of one request that lie in different /48s.
pub fn validate_same_prefix(addresses: &[Ipv6Addr]) -> anyhow::Result<()> {
    let prefix = |address: &Ipv6Addr| address.octets()[..6].to_vec();
    if let Some(first) = addresses.first() {
        anyhow::ensure!(
            addresses.iter().all(|a| prefix(a) == prefix(first)),
            "The IPv6 addresses lie in different overlay prefixes"
        );
    }
    Ok(())
}

/// Whether this host has IPv6 (not booted with `ipv6.disable=1`). Without
/// it the helper sets up the IPv4 half of a `…Dual` request only.
pub fn ipv6_available() -> bool {
    std::path::Path::new("/proc/sys/net/ipv6").exists()
}

/// Turns IPv6 on for the interface `name` (a host may disable it by
/// default).
pub(crate) fn enable_ipv6_on(name: &str) -> anyhow::Result<()> {
    enable_sysctl_value(&format!("/proc/sys/net/ipv6/conf/{name}/disable_ipv6"), "0")
}

/// Runs `ip` with `args`; fails with its error output.
pub(crate) async fn ip(args: &[&str]) -> anyhow::Result<()> {
    ip_output(args).await.map(|_| ())
}

/// [`ip`], and returns what it printed.
async fn ip_output(args: &[&str]) -> anyhow::Result<String> {
    let output = tokio::process::Command::new(crate::programs::ip()?)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "ip {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The addresses `ip -o addr show` lists.
fn listed_addresses(output: &str) -> Vec<IpNet> {
    output
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            words.find(|word| *word == "inet" || *word == "inet6")?;
            words.next()?.parse().ok()
        })
        .collect()
}

/// Makes `address` the only global address of its family on `device`. One
/// it has already stays untouched: taking it away, even for a moment,
/// drops the routes that depend on it.
pub(crate) async fn set_address(device: &str, address: IpNet) -> anyhow::Result<()> {
    let family = match address {
        IpNet::V4(_) => "-4",
        IpNet::V6(_) => "-6",
    };
    let shown = ip_output(&[
        "-o", family, "addr", "show", "dev", device, "scope", "global",
    ])
    .await?;
    let present = listed_addresses(&shown);
    // The others go first: with the first address of a subnet the kernel
    // removes the later ones in it too.
    for other in present.iter().filter(|other| **other != address) {
        ip(&[family, "addr", "del", &other.to_string(), "dev", device]).await?;
    }
    if !present.contains(&address) {
        let address = address.to_string();
        let mut args = vec![family, "addr", "add", &address, "dev", device];
        if family == "-6" {
            args.push("nodad");
        }
        ip(&args).await?;
    }
    Ok(())
}

/// Whether the interface `name` exists on the host.
fn link_exists(name: &str) -> bool {
    std::path::Path::new("/sys/class/net").join(name).exists()
}

/// Enables a sysctl switch under `/proc/sys`.
fn enable_sysctl(path: &str) -> anyhow::Result<()> {
    enable_sysctl_value(path, "1")
}

/// Sets a sysctl switch under `/proc/sys` to `value`.
pub(crate) fn enable_sysctl_value(path: &str, value: &str) -> anyhow::Result<()> {
    std::fs::write(path, value).map_err(|e| anyhow::anyhow!("Could not set {path}: {e}"))
}

/// Creates (or reuses) the TUN device `orch0` for `owner`, with `address`
/// as the node's address in the overlay, MTU 1280, up, the overlay routed
/// to it, and IPv4 forwarding on. Idempotent.
pub async fn create_tun(owner: u32, address: Ipv4Addr, prefix_len: u8) -> anyhow::Result<()> {
    validate_tun(address, prefix_len)?;
    let owned_by = std::fs::read_to_string(format!("/sys/class/net/{TUN}/owner"))
        .ok()
        .and_then(|text| text.trim().parse::<i64>().ok());
    if link_exists(TUN) && owned_by != Some(i64::from(owner)) {
        ip(&["link", "del", TUN]).await?;
    }
    if !link_exists(TUN) {
        let owner = owner.to_string();
        ip(&["tuntap", "add", "dev", TUN, "mode", "tun", "user", &owner]).await?;
    }
    // A new claim replaces the old address.
    set_address(TUN, Ipv4Net::new(address, prefix_len)?.into()).await?;
    ip(&["link", "set", TUN, "mtu", &TUN_MTU.to_string(), "up"]).await?;
    ip(&[
        "route",
        "replace",
        &format!("{}/{}", OVERLAY_PREFIX.0, OVERLAY_PREFIX.1),
        "dev",
        TUN,
        "src",
        &address.to_string(),
    ])
    .await?;
    // A peer's packets may come in over orchwg0 while its subnet is
    // routed here (D6.6): loose reverse path checks.
    enable_sysctl_value(&format!("/proc/sys/net/ipv4/conf/{TUN}/rp_filter"), "2")?;
    enable_sysctl("/proc/sys/net/ipv4/ip_forward")
}

/// [`create_tun`], and `orch0` also gets `address_v6` with the cluster's
/// /48 routed to it, and IPv6 forwarding on (D6.9). Idempotent.
pub async fn create_tun_dual(
    owner: u32,
    address: Ipv4Addr,
    prefix_len: u8,
    address_v6: Ipv6Net,
) -> anyhow::Result<()> {
    validate_tun(address, prefix_len)?;
    validate_mirror(address, address_v6.addr())?;
    anyhow::ensure!(
        address_v6.prefix_len() == 48,
        "The node's IPv6 address must have the overlay's prefix length 48, not {}",
        address_v6.prefix_len()
    );
    create_tun(owner, address, prefix_len).await?;
    if !ipv6_available() {
        return Ok(());
    }
    enable_ipv6_on(TUN)?;
    set_address(TUN, address_v6.into()).await?;
    ip(&[
        "-6",
        "route",
        "replace",
        &address_v6.trunc().to_string(),
        "dev",
        TUN,
    ])
    .await?;
    enable_sysctl("/proc/sys/net/ipv6/conf/all/forwarding")
}

/// Gives the container `id` its network: a namespace, a veth pair whose
/// inner end is `eth0` with `address/32` and a default route via
/// `gateway`, and whose host end is up with a /32 route to `address`.
/// A network the container had already is made again. Returns the
/// namespace's path.
pub async fn container_network(
    id: &HelperContainerId,
    address: Ipv4Addr,
    gateway: Ipv4Addr,
) -> anyhow::Result<PathBuf> {
    make_container_network(id, address, gateway, None).await
}

/// [`container_network`] for both families (D6.9): `eth0` also gets
/// `address_v6/128` and a default route via `gateway_v6`; the host end
/// answers for `gateway_v6` and routes `address_v6` to the container.
pub async fn container_network_dual(
    id: &HelperContainerId,
    address: Ipv4Addr,
    gateway: Ipv4Addr,
    address_v6: Ipv6Addr,
    gateway_v6: Ipv6Addr,
) -> anyhow::Result<PathBuf> {
    validate_mirror(address, address_v6)?;
    validate_mirror(gateway, gateway_v6)?;
    validate_same_prefix(&[address_v6, gateway_v6])?;
    let v6 = ipv6_available().then_some((address_v6, gateway_v6));
    make_container_network(id, address, gateway, v6).await
}

/// When a listening socket closes, the kernel gives the connections waiting on
/// it to another socket on the same port, instead of resetting them. A proxy
/// opens a new socket for each configuration, so it would drop requests
/// whenever its routes change. Linux 5.14 and later.
const MIGRATE_CONNECTIONS: &str = "/proc/sys/net/ipv4/tcp_migrate_req";

/// Moves the calling thread into the network namespace `netns`.
#[cfg(target_os = "linux")]
fn enter_network(netns: &std::path::Path) -> anyhow::Result<()> {
    use nix::sched::{CloneFlags, setns};
    Ok(setns(
        std::fs::File::open(netns)?,
        CloneFlags::CLONE_NEWNET,
    )?)
}

#[cfg(not(target_os = "linux"))]
fn enter_network(_: &std::path::Path) -> anyhow::Result<()> {
    anyhow::bail!("only Linux has network namespaces")
}

/// Sets the switch `path` under `/proc/sys/net` to `value` in the network
/// namespace `netns`. A thread of its own enters the namespace, so the helper
/// stays where it is.
async fn set_sysctl_in(
    netns: PathBuf,
    path: &'static str,
    value: &'static str,
) -> anyhow::Result<()> {
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let set = || {
            enter_network(&netns)?;
            enable_sysctl_value(path, value)
        };
        let _ = done.send(set());
    });
    result.await?
}

async fn make_container_network(
    id: &HelperContainerId,
    address: Ipv4Addr,
    gateway: Ipv4Addr,
    v6: Option<(Ipv6Addr, Ipv6Addr)>,
) -> anyhow::Result<PathBuf> {
    crate::protocol::validate_id(id)?;
    validate_container_network(address, gateway)?;
    delete_container_network(id).await?;
    let netns = netns_name(id);
    let host = host_interface(id);
    ip(&["netns", "add", &netns]).await?;
    let made = async {
        ip(&[
            "link", "add", &host, "type", "veth", "peer", "name", "eth0", "netns", &netns,
        ])
        .await?;
        if let Err(e) = set_sysctl_in(netns_path(id), MIGRATE_CONNECTIONS, "1").await {
            tracing::warn!(error = %e, "a proxy may drop a request when its routes change");
        }
        ip(&["-n", &netns, "link", "set", "lo", "up"]).await?;
        ip(&[
            "-n",
            &netns,
            "addr",
            "add",
            &format!("{address}/32"),
            "dev",
            "eth0",
        ])
        .await?;
        ip(&[
            "-n",
            &netns,
            "link",
            "set",
            "eth0",
            "mtu",
            &TUN_MTU.to_string(),
            "up",
        ])
        .await?;
        ip(&[
            "-n",
            &netns,
            "route",
            "add",
            "default",
            "via",
            &gateway.to_string(),
            "dev",
            "eth0",
            "onlink",
        ])
        .await?;
        ip(&["link", "set", &host, "up"]).await?;
        ip(&[
            "route",
            "replace",
            &format!("{address}/32"),
            "dev",
            &host,
            "src",
            &gateway.to_string(),
        ])
        .await?;
        if let Some((address_v6, gateway_v6)) = v6 {
            // A namespace may start with IPv6 off; best effort, as
            // the address below fails anyway if it stays off.
            let switch = "/proc/sys/net/ipv6/conf/eth0/disable_ipv6";
            let _ = set_sysctl_in(netns_path(id), switch, "0").await;
            ip(&[
                "-n",
                &netns,
                "-6",
                "addr",
                "add",
                &format!("{address_v6}/128"),
                "dev",
                "eth0",
                "nodad",
            ])
            .await?;
            ip(&[
                "-n",
                &netns,
                "-6",
                "route",
                "add",
                "default",
                "via",
                &gateway_v6.to_string(),
                "dev",
                "eth0",
                "onlink",
            ])
            .await?;
            enable_ipv6_on(&host)?;
            // The host end answers neighbour solicitations for the
            // gateway, as it answers ARP for the IPv4 one.
            ip(&[
                "-6",
                "addr",
                "add",
                &format!("{gateway_v6}/128"),
                "dev",
                &host,
                "nodad",
            ])
            .await?;
            ip(&[
                "-6",
                "route",
                "replace",
                &format!("{address_v6}/128"),
                "dev",
                &host,
            ])
            .await?;
        }
        Ok(())
    };
    if let Err(e) = made.await {
        // Leave nothing half made behind.
        let _ = delete_container_network(id).await;
        return Err(e);
    }
    Ok(netns_path(id))
}

/// Removes the container's network namespace and veth pair; nothing to
/// remove is no error.
pub async fn delete_container_network(id: &HelperContainerId) -> anyhow::Result<()> {
    crate::protocol::validate_id(id)?;
    let host = host_interface(id);
    if link_exists(&host) {
        ip(&["link", "del", &host]).await?;
    }
    if netns_path(id).exists() {
        ip(&["netns", "del", &netns_name(id)]).await?;
    }
    Ok(())
}

/// The ports the helper binds for the daemon (D11.2): DNS.
pub const BINDABLE_PORTS: [u16; 1] = [53];

/// Whether the daemon may have `port` on `address` bound: a port of
/// [`BINDABLE_PORTS`] on one of `orch0`'s addresses (`node_addresses`).
pub fn validate_bind_port(
    address: Ipv4Addr,
    port: u16,
    node_addresses: &[Ipv4Addr],
) -> anyhow::Result<()> {
    anyhow::ensure!(
        BINDABLE_PORTS.contains(&port),
        "the helper binds only port 53, not {port}"
    );
    anyhow::ensure!(
        node_addresses.contains(&address),
        "{address} is not this node's address on {TUN}"
    );
    Ok(())
}

/// The IPv4 addresses of `orch0`.
fn tun_addresses() -> anyhow::Result<Vec<Ipv4Addr>> {
    Ok(nix::ifaddrs::getifaddrs()?
        .filter(|interface| interface.interface_name == TUN)
        .filter_map(|interface| {
            let address = interface.address?;
            Some(address.as_sockaddr_in()?.ip())
        })
        .collect())
}

/// Binds `port` on `address` for the daemon (D11.2); a TCP socket also
/// listens.
pub fn bind_port(
    address: Ipv4Addr,
    port: u16,
    protocol: crate::protocol::Protocol,
) -> anyhow::Result<std::os::fd::OwnedFd> {
    use anyhow::Context as _;
    validate_bind_port(address, port, &tun_addresses()?)?;
    let at = std::net::SocketAddr::from((address, port));
    Ok(match protocol {
        crate::protocol::Protocol::Udp => std::net::UdpSocket::bind(at)
            .with_context(|| format!("Could not bind UDP {at}"))?
            .into(),
        crate::protocol::Protocol::Tcp => std::net::TcpListener::bind(at)
            .with_context(|| format!("Could not listen on TCP {at}"))?
            .into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(space: &str, name: &str, replica: u32) -> HelperContainerId {
        HelperContainerId {
            space: space.parse().unwrap(),
            name: name.into(),
            replica,
        }
    }

    #[test]
    fn binds_only_dns_on_the_nodes_own_address() {
        let own = [Ipv4Addr::new(10, 213, 4, 1)];
        assert!(validate_bind_port(own[0], 53, &own).is_ok());
        assert!(validate_bind_port(own[0], 22, &own).is_err());
        assert!(validate_bind_port(Ipv4Addr::new(10, 213, 5, 1), 53, &own).is_err());
        assert!(validate_bind_port(Ipv4Addr::UNSPECIFIED, 53, &own).is_err());
        assert!(validate_bind_port(own[0], 53, &[]).is_err());
    }

    #[test]
    fn names_are_derived_from_the_id_and_fit_in_ifnamsiz() {
        let long = id(
            "a-very-long-space-name/with/several/levels",
            "a-container-with-a-long-name",
            4_000_000_000,
        );
        for id in [id("my-app", "web", 0), long.clone()] {
            let host = host_interface(&id);
            assert!(host.len() <= MAX_IFNAME, "{host} is too long");
            assert!(host.starts_with("oc"), "{host}");
            assert_eq!(host, format!("oc{}", &id.hash()[..10]));
            assert_eq!(host_interface(&id.clone()), host, "stable per id");
            assert_eq!(netns_name(&id), format!("orchester-{}", id.hash()));
            assert_eq!(netns_path(&id), crate::oci::netns_path(&id));
        }
        assert_ne!(
            host_interface(&id("my-app", "web", 0)),
            host_interface(&id("my-app", "web", 1))
        );
        assert!(TUN.len() <= MAX_IFNAME);
    }

    #[test]
    fn refuses_addresses_outside_the_overlay() {
        let inside = Ipv4Addr::new(10, 213, 4, 2);
        let gateway = Ipv4Addr::new(10, 213, 4, 1);
        validate_container_network(inside, gateway).unwrap();
        validate_tun(gateway, 16).unwrap();

        let outside = Ipv4Addr::new(10, 214, 4, 2);
        assert!(validate_container_network(outside, gateway).is_err());
        assert!(validate_container_network(inside, Ipv4Addr::new(192, 168, 1, 1)).is_err());
        assert!(validate_container_network(gateway, gateway).is_err());
        assert!(validate_tun(Ipv4Addr::new(127, 0, 0, 1), 16).is_err());
        assert!(
            validate_tun(gateway, 8).is_err(),
            "only the overlay's prefix"
        );
        assert!(in_overlay(inside));
        assert!(!in_overlay(outside));
    }

    #[test]
    fn ipv6_values_must_mirror_their_ipv4_ones() {
        let v4 = Ipv4Addr::new(10, 213, 4, 2);
        validate_mirror(v4, "fd12:3456:789a:4::2".parse().unwrap()).unwrap();
        assert!(validate_mirror(v4, "fd12:3456:789a:4::3".parse().unwrap()).is_err());
        assert!(validate_mirror(v4, "fd12:3456:789a:5::2".parse().unwrap()).is_err());
        assert!(validate_mirror(v4, "2001:db8:0:4::2".parse().unwrap()).is_err());
        validate_subnet_v6([10, 213, 4], "fd12:3456:789a:4::/64".parse().unwrap()).unwrap();
        assert!(
            validate_subnet_v6([10, 213, 4], "fd12:3456:789a:4::/48".parse().unwrap()).is_err()
        );
        assert!(
            validate_subnet_v6([10, 213, 4], "fd12:3456:789a:4::1/64".parse().unwrap()).is_err()
        );
        assert!(
            validate_subnet_v6([10, 213, 4], "fd12:3456:789a:5::/64".parse().unwrap()).is_err()
        );
        validate_same_prefix(&[
            "fd12:3456:789a:4::2".parse().unwrap(),
            "fd12:3456:789a:5::1".parse().unwrap(),
        ])
        .unwrap();
        assert!(
            validate_same_prefix(&[
                "fd12:3456:789a:4::2".parse().unwrap(),
                "fd12:3456:789b:4::1".parse().unwrap(),
            ])
            .is_err()
        );
    }

    #[test]
    fn reads_the_addresses_ip_lists() {
        let shown = "5: orch0    inet 10.213.4.1/16 scope global orch0\\       valid_lft forever preferred_lft forever\n\
                     5: orch0    inet6 fd12:3456:789a:4::1/48 scope global nodad \\       valid_lft forever preferred_lft forever\n";
        assert_eq!(
            listed_addresses(shown),
            [
                "10.213.4.1/16".parse().unwrap(),
                "fd12:3456:789a:4::1/48".parse().unwrap()
            ]
        );
        assert!(listed_addresses("").is_empty());
    }
}
