//! End-to-end tests of what a container may reach outside the overlay
//! (`egress` in the compose file) and of containers that exit.
//!
//! The registry stands in for the internet: it runs beside the machines,
//! outside the overlay, as `registry` and `registry.example`.

use e2e::{Cluster, eventually, eventually_within};
use std::time::Duration;

const IMAGE: &str = "registry:5000/orchester-test:1";

/// Pulling and starting containers takes longer than a sync.
const PATIENCE: Duration = Duration::from_secs(120);

/// A one-node cluster with `compose` deployed as `/tmp/my-app`.
fn deployed(name: &str, compose: &str) -> Cluster {
    let cluster = Cluster::start(name, 1);
    cluster.init();
    cluster
        .exec(
            "admin",
            &[
                "sh",
                "-c",
                "mkdir -p /tmp/my-app && cat > /tmp/my-app/compose.rhai",
            ],
            Some(compose),
        )
        .expect_success();
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();
    cluster
}

/// The overlay address of `my-app/<name>` once it runs.
fn address(cluster: &Cluster, name: &str) -> Option<String> {
    let listed = cluster.admin(&["ps"]);
    let container = format!("my-app/{name}");
    listed
        .stdout
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .find(|row| row.len() == 5 && row[0] == container && row[3] == "Running")
        .map(|row| row[4].to_owned())
        .filter(|address| address.starts_with("10.213."))
}

/// The network namespace of the container with `address`.
fn netns_of(cluster: &Cluster, address: &str) -> String {
    cluster
        .netns(1)
        .into_iter()
        .find(|netns| {
            cluster
                .in_netns(1, netns, &["ip", "-br", "-4", "addr", "show", "eth0"])
                .stdout
                .contains(&format!("{address}/"))
        })
        .unwrap_or_else(|| panic!("no container has {address}"))
}

/// Whether a request from `netns` to `address` and `port` is answered.
fn reaches(cluster: &Cluster, netns: &str, address: &str, port: u16) -> bool {
    let url = format!("http://{address}:{port}/");
    cluster
        .in_netns(
            1,
            netns,
            &["busybox", "wget", "-q", "-T", "3", "-O", "-", &url],
        )
        .success
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn the_compose_file_decides_what_a_container_reaches_outside() {
    let one = |name: &str, egress: &str| {
        format!("let {name} = container(#{{ image: \"{IMAGE}\"{egress} }});\n")
    };
    let compose = [
        one("open", ""),
        one("picky", ", egress: Egress::Domains([\"registry.example\"])"),
        one("inner", ", egress: Egress::Overlay"),
        one("sealed", ", egress: Egress::None"),
    ]
    .concat();
    let cluster = deployed("egress", &compose);

    let mut addresses = Vec::new();
    eventually_within(PATIENCE, "the four containers run with addresses", || {
        addresses = ["open", "picky", "inner", "sealed"]
            .iter()
            .filter_map(|name| address(&cluster, name))
            .collect();
        addresses.len() == 4
    });
    let [open, picky, inner, sealed] = &addresses[..] else {
        unreachable!("four addresses")
    };
    let resolver = format!("{}.1", open.rsplit_once('.').expect("an IPv4 address").0);
    let netns = |address: &str| netns_of(&cluster, address);
    let (open_ns, picky_ns) = (netns(open), netns(picky));
    let (inner_ns, sealed_ns) = (netns(inner), netns(sealed));
    let registry = cluster
        .exec("node1", &["getent", "ahostsv4", "registry"], None)
        .expect_success()
        .split_whitespace()
        .next()
        .expect("the registry has an address")
        .to_owned();
    let looks_up = |netns: &str, name: &str| {
        let answer = cluster.in_netns(
            1,
            netns,
            &["busybox", "nslookup", "-type=a", name, &resolver],
        );
        answer.stdout.contains(&registry)
    };

    eventually("a container without `egress` reaches outside", || {
        reaches(&cluster, &open_ns, &registry, 5000)
    });
    assert!(looks_up(&open_ns, "registry.example"));

    // A domain's addresses open once the container looked the domain up.
    assert!(!reaches(&cluster, &picky_ns, &registry, 5000));
    assert!(!looks_up(&picky_ns, "registry"));
    assert!(!reaches(&cluster, &picky_ns, &registry, 5000));
    assert!(looks_up(&picky_ns, "registry.example"));
    assert!(reaches(&cluster, &picky_ns, &registry, 5000));

    let reaches_node = |netns: &str| {
        cluster
            .in_netns(
                1,
                netns,
                &["busybox", "nc", "-w", "3", &resolver, "22", "-e", "true"],
            )
            .success
    };
    assert!(reaches_node(&open_ns));

    // Overlay: other containers, nothing outside, and of the node only its
    // resolver.
    for (netns, others) in [(&inner_ns, true), (&sealed_ns, false)] {
        assert!(!looks_up(netns, "registry.example"));
        assert!(!reaches(&cluster, netns, &registry, 5000));
        assert_eq!(reaches(&cluster, netns, open, 8080), others);
        assert!(
            !reaches_node(netns),
            "a restricted container reached the node"
        );
    }
    // Others reach the sealed one, and its answers pass.
    assert!(reaches(&cluster, &open_ns, sealed, 8080));
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_container_that_exits_starts_again() {
    let cluster = deployed(
        "restart",
        &format!(
            "let job = container(#{{ image: \"{IMAGE}\", command: [\"busybox\", \"sh\", \"-c\", \"echo started; sleep 2; exit 3\"] }});\n"
        ),
    );
    eventually_within(PATIENCE, "the container started three times", || {
        let logs = cluster.admin(&["logs", "my-app/job"]);
        logs.stdout.matches("started").count() >= 3
    });
}
