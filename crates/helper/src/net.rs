//! The overlay's devices on the host (D6.2, §17): the TUN device `orch0`
//! and each container's network namespace and veth pair.
//!
//! Everything runs as `ip` commands with fixed argument lists, never a
//! shell; interface and namespace names are only ever built here from the
//! container's id.

use crate::protocol::HelperContainerId;
use std::net::Ipv4Addr;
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

/// Where `ip` may be: the helper runs no command by a name from `PATH`.
const IP_PATHS: &[&str] = &["/usr/sbin/ip", "/sbin/ip", "/usr/bin/ip", "/bin/ip"];

/// Runs `ip` with `args`; fails with its error output.
pub(crate) async fn ip(args: &[&str]) -> anyhow::Result<()> {
    let binary = IP_PATHS
        .iter()
        .find(|path| std::path::Path::new(path).exists())
        .ok_or_else(|| anyhow::anyhow!("iproute2's `ip` is not installed"))?;
    let output = tokio::process::Command::new(binary)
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
    ip(&["-4", "addr", "flush", "dev", TUN]).await?;
    ip(&[
        "addr",
        "add",
        &format!("{address}/{prefix_len}"),
        "dev",
        TUN,
    ])
    .await?;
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
    crate::containerd::validate_id(id)?;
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
        .await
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
    crate::containerd::validate_id(id)?;
    let host = host_interface(id);
    if link_exists(&host) {
        ip(&["link", "del", &host]).await?;
    }
    if netns_path(id).exists() {
        ip(&["netns", "del", &netns_name(id)]).await?;
    }
    Ok(())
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
}
