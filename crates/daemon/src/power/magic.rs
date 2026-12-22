//! Wake-on-LAN (§19, D14.1): the magic packet, sent as a UDP broadcast to
//! port 9 on the interface that shares a subnet with the sleeping node.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use types::{BoxFuture, PowerError, PowerReport, Waker};

/// The port magic packets go to ("discard").
const PORT: u16 = 9;

/// The magic packet that wakes `mac`: six `0xFF`, then the MAC 16 times.
pub(crate) fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xFF; 102];
    let (repeats, _) = packet[6..].as_chunks_mut::<6>();
    for repeat in repeats {
        *repeat = mac;
    }
    packet
}

/// An IPv4 address of one of this machine's interfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Interface {
    pub(crate) name: String,
    pub(crate) address: Ipv4Addr,
    pub(crate) prefix_len: u8,
}

impl Interface {
    /// The interface's subnet, as (network address, prefix length).
    pub(crate) fn subnet(&self) -> (Ipv4Addr, u8) {
        (network(self.address, self.prefix_len), self.prefix_len)
    }

    /// The subnet's broadcast address.
    pub(crate) fn broadcast(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.address) | !mask(self.prefix_len))
    }

    /// Whether `subnet` lies within this interface's subnet.
    fn contains(&self, (address, prefix_len): (Ipv4Addr, u8)) -> bool {
        prefix_len >= self.prefix_len
            && network(address, self.prefix_len) == network(self.address, self.prefix_len)
    }
}

fn mask(prefix_len: u8) -> u32 {
    match prefix_len {
        0 => 0,
        len => u32::MAX << (32 - u32::from(len.min(32))),
    }
}

/// The network address of `address` with a prefix of `prefix_len` bits.
pub(crate) fn network(address: Ipv4Addr, prefix_len: u8) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(address) & mask(prefix_len))
}

/// The first interface whose subnet contains one of `target`'s subnets.
pub(crate) fn pick_interface<'a>(
    interfaces: &'a [Interface],
    target: &[(Ipv4Addr, u8)],
) -> Option<&'a Interface> {
    interfaces
        .iter()
        .find(|interface| target.iter().any(|subnet| interface.contains(*subnet)))
}

/// Whether an address is one this machine can share with others on a LAN:
/// not loopback, link-local or the overlay (D6).
fn is_lan(address: Ipv4Addr) -> bool {
    let (overlay, overlay_len) = helper::net::OVERLAY_PREFIX;
    !address.is_loopback()
        && !address.is_link_local()
        && !address.is_unspecified()
        && network(address, overlay_len) != overlay
}

/// Whether an interface leads to a network outside this machine: a network
/// card, a bridge, bond or VLAN on one, or whatever carries the default
/// route. The bridges of container engines and VPN tunnels do not: every
/// machine has the same `172.17.0.0/16` behind its `docker0`.
fn leads_outside(name: &str, default_interface: Option<&str>) -> bool {
    if default_interface == Some(name) {
        return true;
    }
    let class = std::path::Path::new("/sys/class/net").join(name);
    if class.join("device").exists() {
        return true;
    }
    std::fs::read_dir(&class).is_ok_and(|entries| {
        entries
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("lower_"))
            .any(|entry| entry.path().join("device").exists())
    })
}

/// The IPv4 addresses of this machine's LAN interfaces (`getifaddrs`).
pub(crate) fn interfaces() -> Vec<Interface> {
    let default_interface = super::default_interface();
    let mut found = all_interfaces();
    if found
        .iter()
        .any(|interface| leads_outside(&interface.name, default_interface.as_deref()))
    {
        found.retain(|interface| leads_outside(&interface.name, default_interface.as_deref()));
    }
    found
}

/// [`interfaces`], those of container engines and VPNs too.
fn all_interfaces() -> Vec<Interface> {
    let Ok(addresses) = nix::ifaddrs::getifaddrs() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in addresses {
        let (Some(address), Some(netmask)) = (entry.address, entry.netmask) else {
            continue;
        };
        let (Some(address), Some(netmask)) = (address.as_sockaddr_in(), netmask.as_sockaddr_in())
        else {
            continue;
        };
        let address = address.ip();
        if !is_lan(address) {
            continue;
        }
        found.push(Interface {
            name: entry.interface_name,
            address,
            prefix_len: u32::from(netmask.ip()).count_ones() as u8,
        });
    }
    found
}

/// Sends the magic packet from the interface on the target's subnet.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MagicPacketWaker;

impl MagicPacketWaker {
    fn send(target: &PowerReport) -> Result<(), PowerError> {
        let mac = target
            .mac
            .ok_or_else(|| PowerError::CannotWake("it reported no MAC address".into()))?;
        let interfaces = interfaces();
        let interface = pick_interface(&interfaces, &target.subnets).ok_or_else(|| {
            PowerError::CannotWake("no interface of this node is on its subnet".into())
        })?;
        let socket = UdpSocket::bind(SocketAddrV4::new(interface.address, 0))
            .map_err(|e| PowerError::Other(format!("cannot bind a UDP socket: {e}")))?;
        socket
            .set_broadcast(true)
            .map_err(|e| PowerError::Other(format!("cannot set SO_BROADCAST: {e}")))?;
        socket
            .send_to(
                &magic_packet(mac),
                SocketAddrV4::new(interface.broadcast(), PORT),
            )
            .map_err(|e| PowerError::Other(format!("cannot send the magic packet: {e}")))?;
        tracing::info!(
            interface = %interface.name,
            broadcast = %interface.broadcast(),
            "sent a magic packet"
        );
        Ok(())
    }
}

impl Waker for MagicPacketWaker {
    fn wake<'a>(&'a self, target: &'a PowerReport) -> BoxFuture<'a, Result<(), PowerError>> {
        Box::pin(async move { Self::send(target) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_packet_is_six_ff_and_sixteen_macs() {
        let mac = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
        let packet = magic_packet(mac);
        assert_eq!(packet.len(), 102);
        assert_eq!(packet[..6], [0xFF; 6]);
        for repeat in 0..16 {
            let at = 6 + repeat * 6;
            assert_eq!(packet[at..at + 6], mac, "repeat {repeat}");
        }
    }

    #[test]
    fn picks_the_interface_on_the_targets_subnet() {
        let interface = |name: &str, address: [u8; 4], prefix_len| Interface {
            name: name.into(),
            address: address.into(),
            prefix_len,
        };
        let interfaces = vec![
            interface("eth0", [192, 168, 1, 10], 24),
            interface("eth1", [10, 0, 5, 3], 16),
        ];
        let target = |subnets: &[([u8; 4], u8)]| -> Vec<(Ipv4Addr, u8)> {
            subnets
                .iter()
                .map(|(a, p)| (Ipv4Addr::from(*a), *p))
                .collect()
        };

        let picked = pick_interface(&interfaces, &target(&[([10, 0, 0, 0], 16)]));
        assert_eq!(picked.map(|i| i.name.as_str()), Some("eth1"));
        let picked = pick_interface(
            &interfaces,
            &target(&[([172, 16, 0, 0], 12), ([192, 168, 1, 0], 24)]),
        );
        assert_eq!(picked.map(|i| i.name.as_str()), Some("eth0"));
        // A smaller subnet inside ours is still reached by our broadcast.
        let picked = pick_interface(&interfaces, &target(&[([10, 0, 7, 0], 24)]));
        assert_eq!(picked.map(|i| i.name.as_str()), Some("eth1"));
        // Neither another subnet nor a wider one that only contains ours.
        assert_eq!(
            pick_interface(&interfaces, &target(&[([192, 168, 2, 0], 24)])),
            None
        );
        assert_eq!(
            pick_interface(&interfaces, &target(&[([10, 0, 0, 0], 8)])),
            None
        );
        assert_eq!(pick_interface(&interfaces, &[]), None);

        assert_eq!(interfaces[0].broadcast(), Ipv4Addr::new(192, 168, 1, 255));
        assert_eq!(interfaces[1].subnet(), (Ipv4Addr::new(10, 0, 0, 0), 16));
    }
}
