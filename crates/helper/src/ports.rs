//! Ports of the node that lead to containers: address translation in the
//! `inet orchester` table, next to the isolation rules.
//!
//! A connection to a published port goes to one of the port's targets. One
//! on this node sees the client's address. For one on another node the
//! source becomes this node's overlay address, so that the answers come
//! back this way; that node lets the overlay addresses of nodes through to
//! its exposed ports (`exposed`), and to nothing else.

use crate::firewall::{TABLE, overlay_v6};
use crate::net::{OVERLAY_PREFIX, TUN};
use crate::protocol::{ContainerEgress, Protocol, PublishedPorts, Reach};
use crate::wireguard::WG;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};

/// The most ports a node publishes, and the most targets of one.
const MAX_PORTS: usize = 1024;
const MAX_TARGETS: usize = 256;

/// Refuses addresses outside the overlay, and one port given twice.
pub fn validate(published: &PublishedPorts) -> anyhow::Result<()> {
    anyhow::ensure!(
        published.ports.len() <= MAX_PORTS && published.exposed.len() <= MAX_PORTS,
        "A node publishes at most {MAX_PORTS} ports"
    );
    let mut addresses = vec![(published.gateway, published.gateway_v6)];
    let mut seen = BTreeSet::new();
    for port in &published.ports {
        anyhow::ensure!(
            port.port != 0 && port.container_port != 0,
            "There is no port 0"
        );
        anyhow::ensure!(
            (1..=MAX_TARGETS).contains(&port.targets.len()),
            "A published port has 1 to {MAX_TARGETS} targets"
        );
        anyhow::ensure!(
            seen.insert((port.protocol, port.port)),
            "Port {} is published twice",
            port.port
        );
        addresses.extend(&port.targets);
    }
    addresses.extend(published.exposed.iter().map(|e| e.address));
    for (v4, v6) in &addresses {
        anyhow::ensure!(
            crate::net::in_overlay(*v4),
            "The address {v4} is outside the overlay"
        );
        crate::net::validate_mirror(*v4, *v6)?;
    }
    let v6: Vec<_> = addresses.iter().map(|(_, v6)| *v6).collect();
    crate::net::validate_same_prefix(&v6)
}

/// Whether a program on this machine already serves `port`, reachable from
/// outside. Containers would take its connections away.
pub fn in_use(protocol: Protocol, port: u16) -> bool {
    let name = protocol_name(protocol);
    ["", "6"].iter().any(|family| {
        std::fs::read_to_string(format!("/proc/net/{name}{family}"))
            .is_ok_and(|table| serves(&table, protocol, port))
    })
}

/// [`in_use`] for the text of `/proc/net/tcp` and the like.
fn serves(table: &str, protocol: Protocol, port: u16) -> bool {
    // TCP_LISTEN, and for UDP a socket that is not connected.
    let wanted = match protocol {
        Protocol::Tcp => "0A",
        Protocol::Udp => "07",
    };
    table.lines().skip(1).any(|line| {
        let mut columns = line.split_whitespace().skip(1);
        let (Some(local), _, Some(state)) = (columns.next(), columns.next(), columns.next()) else {
            return false;
        };
        let Some((address, number)) = local.split_once(':') else {
            return false;
        };
        // Loopback, whose first byte comes last, and ::1.
        let loopback = match address.len() {
            8 => address.ends_with("7F"),
            _ => address == "00000000000000000000000001000000",
        };
        state == wanted && !loopback && u16::from_str_radix(number, 16) == Ok(port)
    })
}

pub(crate) fn protocol_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Udp => "udp",
        Protocol::Tcp => "tcp",
    }
}

fn test(op: &str, left: Value, right: Value) -> Value {
    json!({"match": {"op": op, "left": left, "right": right}})
}

fn field(protocol: &str, field: &str) -> Value {
    json!({"payload": {"protocol": protocol, "field": field}})
}

fn meta(key: &str) -> Value {
    json!({"meta": {"key": key}})
}

fn overlay_v4() -> Value {
    json!({"prefix": {"addr": OVERLAY_PREFIX.0.to_string(), "len": OVERLAY_PREFIX.1}})
}

fn rule(chain: &str, expr: Vec<Value>) -> Value {
    json!({"add": {"rule": {"family": "inet", "table": TABLE, "chain": chain, "expr": expr}}})
}

/// The rules of `forward` that let connections to published ports in: those
/// this node translated, to its own containers, and those other nodes pass
/// on. They go before the rules that drop the rest.
pub(crate) fn forward_rules(published: &PublishedPorts) -> Vec<Value> {
    let accept = || json!({"accept": null});
    let mut rules = vec![rule(
        "forward",
        vec![
            test("in", json!({"ct": {"key": "status"}}), json!("dnat")),
            test("==", meta("oifname"), json!("oc*")),
            accept(),
        ],
    )];
    for exposed in &published.exposed {
        let (v4, v6) = exposed.address;
        for (address, family, overlay, host_bits, node) in [
            (v4.to_string(), "ip", overlay_v4(), "0.0.0.255", "0.0.0.1"),
            (
                v6.to_string(),
                "ip6",
                overlay_v6(v6),
                "::ffff:ffff:ffff:ffff",
                "::1",
            ),
        ] {
            rules.push(rule(
                "forward",
                vec![
                    test("!=", meta("iifname"), json!("oc*")),
                    test("==", field(family, "saddr"), overlay),
                    test(
                        "==",
                        json!({"&": [field(family, "saddr"), host_bits]}),
                        json!(node),
                    ),
                    test("==", field(family, "daddr"), json!(address)),
                    test(
                        "==",
                        field(protocol_name(exposed.protocol), "dport"),
                        json!(exposed.port),
                    ),
                    accept(),
                ],
            ));
        }
    }
    rules
}

/// The chains that translate addresses. A container that may not reach
/// everything outside gets no way around that over a published port.
pub(crate) fn nat_chains(
    published: &PublishedPorts,
    egress: &BTreeMap<Ipv4Addr, ContainerEgress>,
) -> Vec<Value> {
    let chain = |name: &str, hook: &str, prio: i32| {
        json!({"add": {"chain": {
            "family": "inet", "table": TABLE, "name": name,
            "type": "nat", "hook": hook, "prio": prio, "policy": "accept"
        }}})
    };
    let mut objects = vec![
        chain("publish", "prerouting", -100),
        chain("publish_local", "output", -100),
        // Before `postrouting`, which leaves these connections alone then.
        chain("publish_source", "postrouting", 90),
    ];
    for (address, _) in egress.iter().filter(|(_, e)| e.reach != Reach::All) {
        let v6 = egress[address].address_v6;
        for (family, source) in [("ip", IpAddr::V4(*address)), ("ip6", IpAddr::V6(v6))] {
            objects.push(rule(
                "publish",
                vec![
                    test("==", meta("iifname"), json!("oc*")),
                    test("==", field(family, "saddr"), json!(source.to_string())),
                    json!({"accept": null}),
                ],
            ));
        }
    }
    for port in &published.ports {
        let (v4, v6): (Vec<String>, Vec<String>) = port
            .targets
            .iter()
            .map(|(v4, v6)| (v4.to_string(), v6.to_string()))
            .unzip();
        for (family, targets, overlay) in [
            ("ip", v4, overlay_v4()),
            ("ip6", v6, overlay_v6(published.gateway_v6)),
        ] {
            let addr = match targets.as_slice() {
                [one] => json!(one),
                several => {
                    let choices: Vec<Value> = several
                        .iter()
                        .enumerate()
                        .map(|(n, target)| json!([n, target]))
                        .collect();
                    json!({"map": {
                        "key": {"numgen": {"mode": "random", "mod": several.len()}},
                        "data": {"set": choices}
                    }})
                }
            };
            for chain in ["publish", "publish_local"] {
                objects.push(rule(
                    chain,
                    vec![
                        test(
                            "==",
                            json!({"fib": {"result": "type", "flags": ["daddr"]}}),
                            json!("local"),
                        ),
                        // The node's own services in the overlay stay.
                        test("!=", field(family, "daddr"), overlay.clone()),
                        test(
                            "==",
                            field(protocol_name(port.protocol), "dport"),
                            json!(port.port),
                        ),
                        json!({"dnat": {"family": family, "addr": addr, "port": port.container_port}}),
                    ],
                ));
            }
        }
    }
    let loopback = json!({"prefix": {"addr": "127.0.0.0", "len": 8}});
    let sources: [(&str, Value, String); 2] = [
        ("ip", loopback, published.gateway.to_string()),
        ("ip6", json!("::1"), published.gateway_v6.to_string()),
    ];
    for (family, loopback, gateway) in sources {
        let from_loopback = test("==", field(family, "saddr"), loopback);
        // A container that reaches itself over the port would not
        // recognize its own address as the client.
        let from_container = test("==", meta("iifname"), json!("oc*"));
        let to_other_nodes = |device: &str| test("==", meta("oifname"), json!(device));
        for which in [
            from_loopback,
            from_container,
            to_other_nodes(TUN),
            to_other_nodes(WG),
        ] {
            objects.push(rule(
                "publish_source",
                vec![
                    test("in", json!({"ct": {"key": "status"}}), json!("dnat")),
                    which,
                    json!({"snat": {"family": family, "addr": gateway}}),
                ],
            ));
        }
    }
    objects
}

/// Lets connections from this machine to its own published ports over
/// `localhost` reach the containers. What arrives from outside for
/// `127.0.0.0/8` is dropped by the table's `prerouting`.
pub(crate) fn open_localhost() -> anyhow::Result<()> {
    for entry in std::fs::read_dir("/sys/class/net")? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.starts_with("oc") || name == TUN || name == WG {
            let path = format!("/proc/sys/net/ipv4/conf/{name}/route_localnet");
            // An interface may go at any moment.
            let _ = crate::net::enable_sysctl_value(&path, "1");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ExposedPort, PublishedPort};
    use std::net::Ipv6Addr;

    fn address(node: u8, last: u8) -> (Ipv4Addr, Ipv6Addr) {
        (
            Ipv4Addr::new(10, 213, node, last),
            Ipv6Addr::new(0xfd12, 1, 2, node.into(), 0, 0, 0, last.into()),
        )
    }

    fn published(ports: Vec<PublishedPort>) -> PublishedPorts {
        PublishedPorts {
            gateway: address(1, 1).0,
            gateway_v6: address(1, 1).1,
            ports,
            exposed: vec![ExposedPort {
                protocol: Protocol::Tcp,
                address: address(1, 2),
                port: 80,
            }],
        }
    }

    fn web(targets: Vec<(Ipv4Addr, Ipv6Addr)>) -> PublishedPort {
        PublishedPort {
            protocol: Protocol::Tcp,
            port: 8080,
            container_port: 80,
            targets,
        }
    }

    #[test]
    fn only_targets_in_the_overlay_are_published() {
        assert!(validate(&published(vec![web(vec![address(1, 2), address(2, 2)])])).is_ok());

        let outside = (Ipv4Addr::new(192, 168, 1, 2), address(1, 2).1);
        assert!(validate(&published(vec![web(vec![outside])])).is_err());
        assert!(validate(&published(vec![web(vec![])])).is_err());
        let twice = web(vec![address(1, 2)]);
        assert!(validate(&published(vec![twice.clone(), twice])).is_err());
    }

    #[test]
    fn a_port_a_program_serves_is_in_use() {
        let table = "  sl  local_address rem_address   st tx_queue\n\
                     0: 00000000:0016 00000000:0000 0A 00000000:00000000\n\
                     1: 0100007F:1F90 00000000:0000 0A 00000000:00000000\n\
                     2: 0100000A:0050 0200000A:C000 01 00000000:00000000\n";
        assert!(serves(table, Protocol::Tcp, 22));
        assert!(!serves(table, Protocol::Tcp, 8080), "loopback only");
        assert!(!serves(table, Protocol::Tcp, 80), "a connection");
        assert!(!serves(table, Protocol::Udp, 22));
    }
}
