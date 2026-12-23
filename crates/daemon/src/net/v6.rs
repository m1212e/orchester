//! IPv6 alongside IPv4 (D6.9): the cluster's ULA /48, each node's /64 and
//! every address mirror their IPv4 counterparts, so IPv6 needs no
//! allocation of its own.

use crate::cluster_id::ClusterId;
use ipnet::Ipv6Net;
use std::net::{Ipv4Addr, Ipv6Addr};

/// The key derivation context of the cluster's prefix.
const CONTEXT: &str = "orchester overlay v6";

/// The cluster's ULA /48: `fd` followed by the first 40 bits of
/// `blake3::derive_key("orchester overlay v6", cluster_id)`.
pub(crate) fn cluster_prefix(cluster_id: &ClusterId) -> Ipv6Addr {
    let key = blake3::derive_key(CONTEXT, cluster_id.as_bytes());
    let mut octets = [0; 16];
    octets[0] = 0xfd;
    octets[1..6].copy_from_slice(&key[..5]);
    Ipv6Addr::from(octets)
}

/// A node's /64: the cluster prefix with `00<third octet>` as subnet id.
pub(crate) fn node_subnet(prefix: Ipv6Addr, v4_subnet: [u8; 3]) -> Ipv6Net {
    let mut octets = [0; 16];
    octets[..6].copy_from_slice(&prefix.octets()[..6]);
    octets[7] = v4_subnet[2];
    Ipv6Net::new(Ipv6Addr::from(octets), 64).expect("64 is a valid prefix length")
}

/// The IPv6 counterpart of an overlay IPv4 address: its node's /64 with
/// the last octet as interface id.
pub(crate) fn mirror(prefix: Ipv6Addr, v4: Ipv4Addr) -> Ipv6Addr {
    let v4 = v4.octets();
    let mut octets = node_subnet(prefix, [v4[0], v4[1], v4[2]]).addr().octets();
    octets[15] = v4[3];
    Ipv6Addr::from(octets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prefix_is_a_ula_and_stable_per_cluster() {
        let cluster = ClusterId::from_bytes([3; 16]);
        let prefix = cluster_prefix(&cluster);
        let octets = prefix.octets();

        assert_eq!(octets[0], 0xfd, "a ULA prefix");
        let key = blake3::derive_key("orchester overlay v6", &[3; 16]);
        assert_eq!(octets[1..6], key[..5], "the first 40 bits of the key");
        assert_eq!(octets[6..], [0; 10], "a /48");
        assert_eq!(cluster_prefix(&ClusterId::from_bytes([3; 16])), prefix);
        assert_ne!(cluster_prefix(&ClusterId::from_bytes([4; 16])), prefix);
    }

    #[test]
    fn addresses_mirror_their_ipv4_counterpart() {
        let prefix: Ipv6Addr = "fd12:3456:789a::".parse().unwrap();

        let subnet = node_subnet(prefix, [10, 213, 4]);
        assert_eq!(subnet, "fd12:3456:789a:4::/64".parse::<Ipv6Net>().unwrap());
        assert_eq!(
            node_subnet(prefix, [10, 213, 200]),
            "fd12:3456:789a:c8::/64".parse::<Ipv6Net>().unwrap()
        );

        let address = mirror(prefix, Ipv4Addr::new(10, 213, 4, 2));
        assert_eq!(address, "fd12:3456:789a:4::2".parse::<Ipv6Addr>().unwrap());
        assert!(subnet.contains(&address));
        assert_eq!(
            mirror(prefix, Ipv4Addr::new(10, 213, 4, 1)),
            "fd12:3456:789a:4::1".parse::<Ipv6Addr>().unwrap(),
            "the node's address"
        );
        assert_eq!(
            mirror(prefix, Ipv4Addr::new(10, 213, 200, 254)),
            "fd12:3456:789a:c8::fe".parse::<Ipv6Addr>().unwrap()
        );
    }
}
