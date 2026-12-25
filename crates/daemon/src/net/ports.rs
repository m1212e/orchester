//! The ports of nodes that lead to containers: `host` ports on the nodes
//! that run a replica, exposed ports on every node.

use super::firewall::Local;
use helper::protocol::{self, ExposedPort, PublishedPort, PublishedPorts};
use state::{Operation, Snapshot};
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use types::{Container, ContainerPath, Port, Protocol};

/// A port of a node.
pub(crate) type NodePort = (Protocol, u16);

pub(crate) fn wire(protocol: Protocol) -> protocol::Protocol {
    match protocol {
        Protocol::Tcp => protocol::Protocol::Tcp,
        Protocol::Udp => protocol::Protocol::Udp,
    }
}

/// The ports a container takes on the nodes it runs on.
pub(crate) fn taken_by(ports: &[Port]) -> impl Iterator<Item = NodePort> + '_ {
    ports.iter().filter_map(Port::published)
}

/// Why a deployment cannot have the ports it wants, if so: a port that is
/// exposed is taken on every node, so no other container can have it.
pub(crate) fn conflict(snapshot: &Snapshot, operation: &Operation) -> Option<String> {
    let Operation::Deploy {
        root, containers, ..
    } = operation
    else {
        return None;
    };
    let others = snapshot
        .deployments
        .iter()
        .filter(|(other, _)| *other != root)
        .flat_map(|(_, deployment)| &deployment.containers);
    let mut taken: BTreeMap<NodePort, Vec<(ContainerPath, bool)>> = BTreeMap::new();
    let mut found = None;
    let mut take = |container: &Container, report: bool| {
        for port in &container.spec.ports {
            let Some(published) = port.published() else {
                continue;
            };
            let holders = taken.entry(published).or_default();
            let conflicting = holders.iter().find(|(_, expose)| *expose || port.expose);
            if let Some((holder, _)) = conflicting
                && report
                && found.is_none()
            {
                found = Some(format!(
                    "{} cannot have port {}/{} of the nodes: {holder} has it",
                    container.path(),
                    published.1,
                    published.0,
                ));
            }
            holders.push((container.path(), port.expose));
        }
    };
    others.for_each(|container| take(container, false));
    containers
        .iter()
        .for_each(|container| take(container, true));
    found
}

/// A replica that runs somewhere, as its node reports it.
pub(crate) type Running = (ContainerPath, Ipv4Addr);

/// The ports this node publishes. `local` are its own containers and
/// `running` the replicas that run on any node; `free` says whether nothing
/// else on this machine serves a port. An exposed port leads to the
/// replicas of this node if one runs, else to those of the others. Pure.
pub(crate) fn published(
    local: &BTreeMap<Ipv4Addr, Local>,
    running: &[Running],
    snapshot: &Snapshot,
    gateway: Ipv4Addr,
    v6_prefix: Ipv6Addr,
    free: &dyn Fn(NodePort) -> bool,
) -> Option<PublishedPorts> {
    let pair = |address: Ipv4Addr| (address, super::v6::mirror(v6_prefix, address));
    let runs = |address: &Ipv4Addr| running.iter().any(|(_, at)| at == address);
    // By port: whose it is, the container's port, and where it leads.
    let mut ports: BTreeMap<NodePort, (ContainerPath, u16, Vec<Ipv4Addr>)> = BTreeMap::new();
    let mut exposed = Vec::new();
    for (address, container) in local {
        for port in &container.ports {
            let Some(published) = port.published() else {
                continue;
            };
            if port.expose {
                exposed.push(ExposedPort {
                    protocol: wire(port.protocol),
                    address: pair(*address),
                    port: port.container,
                });
                if !runs(address) {
                    continue;
                }
            }
            let entry = ports
                .entry(published)
                .or_insert_with(|| (container.path.clone(), port.container, Vec::new()));
            if entry.0 == container.path {
                entry.2.push(*address);
            }
        }
    }
    for container in snapshot.deployments.values().flat_map(|d| &d.containers) {
        let path = container.path();
        for port in container.spec.ports.iter().filter(|port| port.expose) {
            let Some(published) = port.published() else {
                continue;
            };
            let targets: Vec<Ipv4Addr> = running
                .iter()
                .filter(|(running, address)| *running == path && !local.contains_key(address))
                .map(|(_, address)| *address)
                .collect();
            if !targets.is_empty() {
                ports
                    .entry(published)
                    .or_insert((path.clone(), port.container, targets));
            }
        }
    }
    let ports: Vec<PublishedPort> = ports
        .into_iter()
        .filter(|(published, _)| free(*published))
        .map(
            |((protocol, port), (_, container_port, targets))| PublishedPort {
                protocol: wire(protocol),
                port,
                container_port,
                targets: targets.into_iter().map(pair).collect(),
            },
        )
        .collect();
    (!ports.is_empty() || !exposed.is_empty()).then(|| {
        let (gateway, gateway_v6) = pair(gateway);
        PublishedPorts {
            gateway,
            gateway_v6,
            ports,
            exposed,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use state::{Deployment, OpHash};
    use types::{ContainerSpec, Egress};

    const PREFIX: Ipv6Addr = Ipv6Addr::new(0xfd12, 0x3456, 0x789a, 0, 0, 0, 0, 0);

    fn ip(node: u8, last: u8) -> Ipv4Addr {
        Ipv4Addr::new(10, 213, node, last)
    }

    fn port(host: Option<u16>, expose: bool) -> Port {
        Port {
            container: 80,
            host,
            expose,
            protocol: Protocol::Tcp,
        }
    }

    fn container(path: &str, port: Port) -> Container {
        let path: ContainerPath = path.parse().unwrap();
        Container {
            space: path.space,
            name: path.name,
            spec: ContainerSpec {
                ports: vec![port],
                ..ContainerSpec::new("nginx")
            },
        }
    }

    fn snapshot(root: &str, containers: Vec<Container>) -> Snapshot {
        let mut snapshot = Snapshot::default();
        snapshot.deployments.insert(
            root.parse().unwrap(),
            Deployment {
                version: OpHash([1; 32]),
                seq: 1,
                deploy_seq: 1,
                containers,
                restarts: 0,
            },
        );
        snapshot
    }

    fn local(path: &str, port: Port) -> Local {
        let path: ContainerPath = path.parse().unwrap();
        Local {
            path,
            egress: Egress::All,
            ports: vec![port],
        }
    }

    #[test]
    fn an_exposed_port_prefers_this_nodes_replica() {
        let web = port(Some(8080), true);
        let snapshot = snapshot("my-app", vec![container("my-app/web", web.clone())]);
        let path: ContainerPath = "my-app/web".parse().unwrap();
        let here = BTreeMap::from([(ip(1, 2), local("my-app/web", web))]);
        let targets = |local: &BTreeMap<Ipv4Addr, Local>, running: &[Running]| {
            published(local, running, &snapshot, ip(1, 1), PREFIX, &|_| true).map(|p| {
                p.ports
                    .first()
                    .map(|p| p.targets.iter().map(|t| t.0).collect())
            })
        };
        let both = [(path.clone(), ip(1, 2)), (path.clone(), ip(2, 2))];

        assert_eq!(targets(&here, &both), Some(Some(vec![ip(1, 2)])));
        // While its own does not run, and on a node without one.
        assert_eq!(targets(&here, &both[1..]), Some(Some(vec![ip(2, 2)])));
        assert_eq!(
            targets(&BTreeMap::new(), &both[1..]),
            Some(Some(vec![ip(2, 2)]))
        );
        assert_eq!(targets(&BTreeMap::new(), &[]), None);
    }

    #[test]
    fn a_host_port_leads_to_this_nodes_replica_only() {
        let web = port(Some(8080), false);
        let snapshot = snapshot("my-app", vec![container("my-app/web", web.clone())]);
        let here = BTreeMap::from([(ip(1, 2), local("my-app/web", web))]);
        let elsewhere: Running = ("my-app/web".parse().unwrap(), ip(2, 2));
        let running = std::slice::from_ref(&elsewhere);
        let publish = |local: &BTreeMap<Ipv4Addr, Local>, free: bool| {
            published(local, running, &snapshot, ip(1, 1), PREFIX, &|_| free)
        };

        let ports = publish(&here, true).unwrap();
        assert_eq!(ports.ports[0].targets[0].0, ip(1, 2));
        assert_eq!(
            (ports.ports[0].port, ports.ports[0].container_port),
            (8080, 80)
        );
        assert!(ports.exposed.is_empty());
        assert_eq!(publish(&BTreeMap::new(), true), None);
        assert_eq!(publish(&here, false), None, "another program has the port");
    }

    #[test]
    fn an_exposed_port_is_taken_everywhere() {
        let deployed = snapshot("one", vec![container("one/web", port(Some(80), false))]);
        let deploy = |root: &str, port: Port| Operation::Deploy {
            root: root.parse().unwrap(),
            containers: vec![container(&format!("{root}/web"), port)],
            seq: 1,
        };

        // Two host ports can live on different nodes.
        assert_eq!(
            conflict(&deployed, &deploy("two", port(Some(80), false))),
            None
        );
        assert_eq!(
            conflict(&deployed, &deploy("two", port(None, true))).as_deref(),
            Some("two/web cannot have port 80/tcp of the nodes: one/web has it")
        );
        assert_eq!(
            conflict(&deployed, &deploy("two", port(Some(81), true))),
            None
        );
        // A deployment replaces itself.
        assert_eq!(conflict(&deployed, &deploy("one", port(None, true))), None);
    }
}
