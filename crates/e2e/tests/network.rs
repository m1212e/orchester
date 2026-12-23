//! End-to-end tests of the container network (D6): the helper's devices,
//! containers' overlay addresses and space isolation.

use e2e::{Cluster, eventually, eventually_within};
use std::time::Duration;

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn helper_creates_the_tun_device_for_the_daemon_user() {
    let cluster = Cluster::start("net-tun", 1);
    cluster.init();

    eventually("orch0 exists on node1", || {
        cluster
            .exec("node1", &["ip", "-br", "link", "show", "orch0"], None)
            .success
    });
    // The daemon runs as the user `init` set it up for (root on the e2e
    // machines).
    let uid = cluster
        .exec("node1", &["id", "-u"], None)
        .expect_success()
        .trim()
        .to_owned();
    let owner = cluster
        .exec("node1", &["cat", "/sys/class/net/orch0/owner"], None)
        .expect_success();
    assert_eq!(owner.trim(), uid, "orch0 belongs to the daemon's user");
    let address = cluster
        .exec("node1", &["ip", "-br", "-4", "addr", "show", "orch0"], None)
        .expect_success();
    assert!(
        address.contains("10.213."),
        "orch0 has no overlay address: {address}"
    );
}

const IMAGE: &str = "registry:5000/orchester-test:1";

/// Pulling and starting containers takes longer than a sync.
const PATIENCE: Duration = Duration::from_secs(120);

/// A cluster of `nodes` nodes with `compose` deployed as `/tmp/my-app`.
fn deployed(name: &str, nodes: usize, files: &[(&str, &str)]) -> Cluster {
    let cluster = Cluster::start(name, nodes);
    cluster.init();
    for n in 2..=nodes {
        cluster.join(n);
    }
    for (path, text) in files {
        let dir = std::path::Path::new(path)
            .parent()
            .expect("a file has a directory")
            .display()
            .to_string();
        cluster
            .exec(
                "admin",
                &["sh", "-c", &format!("mkdir -p {dir} && cat > {path}")],
                Some(text),
            )
            .expect_success();
    }
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();
    cluster
}

/// A running replica as `orchester ps` shows it.
#[derive(Debug, Clone)]
struct Replica {
    container: String,
    replica: String,
    node: String,
    address: String,
}

/// The running replicas that have an overlay address.
fn addressed(cluster: &Cluster) -> Vec<Replica> {
    let listed = cluster.admin(&["ps"]);
    if !listed.success || !listed.stdout.starts_with("CONTAINER") {
        return Vec::new();
    }
    listed
        .stdout
        .lines()
        .skip(1)
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|row| row.len() == 5 && row[3] == "Running" && row[4].starts_with("10.213."))
        .map(|row| Replica {
            container: row[0].to_owned(),
            replica: row[1].to_owned(),
            node: row[2].to_owned(),
            address: row[4].to_owned(),
        })
        .collect()
}

/// The number of the machine a node name from `ps` names (`nodeN`).
fn machine_number(node: &str) -> usize {
    node.strip_prefix("node")
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{node} is not an e2e machine"))
}

/// Whether the container at `from` (on its node) fetches `/` from
/// `address`, trying each of the node's container namespaces.
fn reaches(cluster: &Cluster, from: &Replica, address: &str) -> bool {
    let n = machine_number(&from.node);
    let url = format!("http://{address}:8080/");
    cluster.netns(n).iter().any(|netns| {
        // The namespace of `from`: its eth0 has its address.
        let own = cluster.in_netns(n, netns, &["ip", "-br", "-4", "addr", "show", "eth0"]);
        own.success
            && own.stdout.contains(&format!("{}/", from.address))
            && cluster
                .in_netns(
                    n,
                    netns,
                    &["busybox", "wget", "-q", "-T", "5", "-O", "-", &url],
                )
                .stdout
                .contains("orchester-test")
    })
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn containers_on_two_nodes_reach_each_other() {
    let compose = format!("let web = container(#{{ image: \"{IMAGE}\", replicas: 2 }});\n");
    let cluster = deployed(
        "net-two-nodes",
        2,
        &[("/tmp/my-app/compose.rhai", &compose)],
    );

    let mut replicas = Vec::new();
    eventually_within(PATIENCE, "both replicas run with addresses", || {
        replicas = addressed(&cluster);
        replicas.len() == 2
    });
    replicas.sort_by(|a, b| a.replica.cmp(&b.replica));
    let (first, second) = (&replicas[0], &replicas[1]);
    assert_eq!(first.container, "my-app/web");
    assert_ne!(first.node, second.node, "the replicas run on two nodes");
    assert_ne!(first.address, second.address);

    eventually("replica 0 reaches replica 1 across the nodes", || {
        reaches(&cluster, first, &second.address)
    });
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_container_reaches_its_parent_space_but_not_its_sibling() {
    let one = |name: &str| format!("let {name} = container(#{{ image: \"{IMAGE}\" }});\n");
    let cluster = deployed(
        "net-isolation",
        2,
        &[
            ("/tmp/my-app/compose.rhai", &one("web")),
            ("/tmp/my-app/api/compose.rhai", &one("api")),
            ("/tmp/my-app/workers/compose.rhai", &one("worker")),
        ],
    );

    let mut replicas = Vec::new();
    eventually_within(PATIENCE, "the three containers run with addresses", || {
        replicas = addressed(&cluster);
        replicas.len() == 3
    });
    let find = |container: &str| {
        replicas
            .iter()
            .find(|replica| replica.container == container)
            .unwrap_or_else(|| panic!("{container} runs: {replicas:?}"))
            .clone()
    };
    let (web, api, worker) = (
        find("my-app/web"),
        find("my-app/api/api"),
        find("my-app/workers/worker"),
    );

    eventually("api reaches web in its parent space", || {
        reaches(&cluster, &api, &web.address)
    });
    eventually("web reaches api in its child space", || {
        reaches(&cluster, &web, &api.address)
    });
    eventually("api cannot reach worker in its sibling space", || {
        !reaches(&cluster, &api, &worker.address)
    });
    // Still so once the rules settled.
    assert!(!reaches(&cluster, &api, &worker.address));
    assert!(reaches(&cluster, &api, &web.address));
}

/// A container of each replica of `web` with 2 replicas on 2 nodes, the
/// one on node1 first.
fn web_on_two_nodes(cluster: &Cluster) -> (Replica, Replica) {
    let mut replicas = Vec::new();
    eventually_within(PATIENCE, "both replicas run with addresses", || {
        replicas = addressed(cluster);
        replicas.len() == 2
    });
    replicas.sort_by_key(|replica| machine_number(&replica.node));
    assert_ne!(
        replicas[0].node, replicas[1].node,
        "the replicas run on two nodes"
    );
    (replicas[0].clone(), replicas[1].clone())
}

/// The device the kernel of machine `n` routes `address` over.
fn route_device(cluster: &Cluster, n: usize, address: &str) -> String {
    let route = cluster.exec(&format!("node{n}"), &["ip", "route", "get", address], None);
    route
        .stdout
        .split_whitespace()
        .skip_while(|word| *word != "dev")
        .nth(1)
        .unwrap_or_default()
        .to_owned()
}

/// Whether `wg show orchwg0 latest-handshakes` on machine `n` lists a
/// handshake younger than 3 minutes.
fn recent_handshake(cluster: &Cluster, n: usize) -> bool {
    let machine = format!("node{n}");
    let shown = cluster.exec(
        &machine,
        &["wg", "show", "orchwg0", "latest-handshakes"],
        None,
    );
    let now: u64 = cluster
        .exec(&machine, &["date", "+%s"], None)
        .stdout
        .trim()
        .parse()
        .unwrap_or(0);
    shown.success
        && shown.stdout.lines().any(|line| {
            line.split_whitespace()
                .nth(1)
                .and_then(|at| at.parse::<u64>().ok())
                .is_some_and(|at| at > 0 && now.saturating_sub(at) < 180)
        })
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn two_nodes_on_one_network_use_wireguard() {
    let compose = format!("let web = container(#{{ image: \"{IMAGE}\", replicas: 2 }});\n");
    let cluster = deployed(
        "net-wireguard",
        2,
        &[("/tmp/my-app/compose.rhai", &compose)],
    );
    let (on_node1, on_node2) = web_on_two_nodes(&cluster);
    assert_eq!(on_node1.node, "node1");

    eventually("node1's container reaches node2's", || {
        reaches(&cluster, &on_node1, &on_node2.address)
    });
    eventually_within(
        PATIENCE,
        "node1 had a recent WireGuard handshake with node2",
        || recent_handshake(&cluster, 1),
    );
    eventually_within(PATIENCE, "node2's subnet is routed over orchwg0", || {
        route_device(&cluster, 1, &on_node2.address) == "orchwg0"
    });
    // Traffic still flows on the direct path.
    eventually("node1's container reaches node2's over WireGuard", || {
        reaches(&cluster, &on_node1, &on_node2.address)
    });
}

/// The NET column of `nodes --local` on machine `n` for the node `peer`.
fn net_path(cluster: &Cluster, n: usize, peer: &str) -> String {
    let listed = cluster.node(n, &["nodes", "--local"]);
    let Some(header) = listed.stdout.lines().next() else {
        return String::new();
    };
    let Some(column) = header.find("NET") else {
        return String::new();
    };
    listed
        .stdout
        .lines()
        .find(|line| line.starts_with(peer))
        .and_then(|line| line.get(column..))
        .unwrap_or_default()
        .trim()
        .to_owned()
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn blocked_udp_falls_back_to_iroh() {
    let block = ["-p", "udp", "--dport", "51820", "-j", "DROP"];
    let iptables = |action: &'static str| {
        let mut command = vec!["iptables", action, "INPUT"];
        command.extend(block);
        command
    };
    let cluster = Cluster::start("net-blocked-udp", 2);
    // Before any handshake could happen.
    cluster
        .exec("node2", &iptables("-A"), None)
        .expect_success();
    cluster.init();
    cluster.join(2);
    let compose = format!("let web = container(#{{ image: \"{IMAGE}\", replicas: 2 }});\n");
    cluster
        .exec(
            "admin",
            &[
                "sh",
                "-c",
                "mkdir -p /tmp/my-app && cat > /tmp/my-app/compose.rhai",
            ],
            Some(&compose),
        )
        .expect_success();
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();
    let (on_node1, on_node2) = web_on_two_nodes(&cluster);
    let node2 = cluster.node_id(2);

    eventually("the containers reach each other without WireGuard", || {
        reaches(&cluster, &on_node1, &on_node2.address)
    });
    eventually("nodes shows iroh for the pair", || {
        net_path(&cluster, 1, &node2) == "iroh"
    });
    assert_eq!(route_device(&cluster, 1, &on_node2.address), "orch0");

    cluster
        .exec("node2", &iptables("-D"), None)
        .expect_success();
    eventually_within(PATIENCE, "the pair moves to wireguard", || {
        net_path(&cluster, 1, &node2) == "wireguard"
    });
    eventually("the containers still reach each other", || {
        reaches(&cluster, &on_node1, &on_node2.address)
    });
}

/// The running replicas with both addresses, as `ps --wide` shows them.
fn addressed_wide(cluster: &Cluster) -> Vec<(Replica, String)> {
    let listed = cluster.admin(&["ps", "--wide"]);
    if !listed.success || !listed.stdout.starts_with("CONTAINER") {
        return Vec::new();
    }
    listed
        .stdout
        .lines()
        .skip(1)
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|row| {
            row.len() == 6
                && row[3] == "Running"
                && row[4].starts_with("10.213.")
                && row[5].starts_with("fd")
        })
        .map(|row| {
            let replica = Replica {
                container: row[0].to_owned(),
                replica: row[1].to_owned(),
                node: row[2].to_owned(),
                address: row[4].to_owned(),
            };
            (replica, row[5].to_owned())
        })
        .collect()
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn containers_reach_each_other_over_ipv6() {
    let compose = format!("let web = container(#{{ image: \"{IMAGE}\", replicas: 2 }});\n");
    let cluster = deployed("net-ipv6", 2, &[("/tmp/my-app/compose.rhai", &compose)]);

    let mut replicas = Vec::new();
    eventually_within(PATIENCE, "both replicas run with both addresses", || {
        replicas = addressed_wide(&cluster);
        replicas.len() == 2
    });
    replicas.sort_by(|a, b| a.0.replica.cmp(&b.0.replica));
    let ((first, _), (second, second_v6)) = (&replicas[0], &replicas[1]);
    assert_ne!(first.node, second.node, "the replicas run on two nodes");
    assert!(
        second_v6.ends_with(&format!(
            "::{:x}",
            second
                .address
                .rsplit('.')
                .next()
                .unwrap()
                .parse::<u8>()
                .unwrap()
        )),
        "{second_v6} mirrors {}",
        second.address
    );

    eventually("replica 0 reaches replica 1 over IPv6", || {
        reaches(&cluster, first, &format!("[{second_v6}]"))
    });
}
