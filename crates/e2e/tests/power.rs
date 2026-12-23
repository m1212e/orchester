//! End-to-end tests of power management (D14). e2e containers cannot
//! suspend: the nodes run with `ORCHESTER_FAKE_POWER` (compose.yaml), whose
//! fake writes `suspended`/`woken` markers and wakes on a magic packet.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

const IMAGE: &str = "registry:5000/orchester-test:1";

/// A cluster of `nodes` nodes.
fn cluster(name: &str, nodes: usize) -> Cluster {
    let cluster = Cluster::start(name, nodes);
    cluster.init();
    for n in 2..=nodes {
        cluster.join(n);
    }
    cluster
}

/// Writes `content` to `path` on the admin's machine.
fn write_admin_file(cluster: &Cluster, path: &str, content: &str) {
    cluster
        .exec(
            "admin",
            &[
                "sh",
                "-c",
                &format!("mkdir -p \"$(dirname {path})\" && cat > {path}"),
            ],
            Some(content),
        )
        .expect_success();
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn cluster_apply_records_the_config() {
    let cluster = cluster("power-apply", 2);
    let node2 = cluster.node_id(2);
    let prefix = &node2[..12];
    write_admin_file(
        &cluster,
        "/tmp/cluster.rhai",
        &format!(
            r#"
            let first = node(#{{
                name: "node1",
                power: power(#{{ enabled: true, idle_timeout: "10s" }}),
            }});
            let second = node(#{{
                id: "{prefix}",
                power: power(#{{ mode: PowerMode::Hibernate }}),
            }});
            "#
        ),
    );

    let applied = cluster
        .admin(&["cluster", "apply", "/tmp/cluster.rhai"])
        .expect_success();
    assert!(applied.contains("Applied the cluster config"), "{applied}");

    let expected =
        format!("node1  power on  idle 10s  suspend\n{prefix}  power off  idle 30m  hibernate\n");
    assert_eq!(
        cluster.admin(&["cluster", "show"]).expect_success(),
        expected
    );
    assert_eq!(
        cluster
            .admin(&["cluster", "show", "--iroh"])
            .expect_success(),
        expected
    );
    e2e::eventually("node2 shows the applied config", || {
        let shown = cluster.node(2, &["cluster", "show", "--local"]);
        shown.success && shown.stdout == expected
    });

    // node1's section enables power, but its NIC cannot wake it.
    cluster.eventually_logs(1, "Wake-on-LAN is not armed");
    assert!(!cluster.daemon_log(2).contains("Wake-on-LAN is not armed"));

    // A wake hook runs a command: only the node's own config.toml sets it.
    write_admin_file(
        &cluster,
        "/tmp/hook.rhai",
        "let n = node(#{ name: \"node1\", power: power(#{ enabled: true, wake_hook: \"reboot\" }) });\n",
    );
    let refused = cluster
        .admin(&["cluster", "apply", "/tmp/hook.rhai"])
        .expect_failure();
    assert!(refused.contains("wake_hook"), "{refused}");
    assert_eq!(
        cluster.admin(&["cluster", "show"]).expect_success(),
        expected
    );
}

/// Where the fake power control writes its markers on a node.
const MARKERS: &str = "/var/lib/orchester-e2e/power";

/// How long an idle node takes to suspend: its idle timeout, then up to
/// two checks 30 s apart.
const PATIENCE: Duration = Duration::from_secs(120);

/// Whether the fake on machine `nodeN` wrote `marker`.
fn has_marker(cluster: &Cluster, n: usize, marker: &str) -> bool {
    cluster
        .exec(
            &format!("node{n}"),
            &["test", "-e", &format!("{MARKERS}/{marker}")],
            None,
        )
        .success
}

/// Applies a cluster file that enables power on `nodes` with `idle`.
fn enable_power(cluster: &Cluster, nodes: &[usize], idle: &str) {
    let sections: String = nodes
        .iter()
        .map(|n| {
            format!(
                "node(#{{ name: \"node{n}\", power: power(#{{ enabled: true, idle_timeout: \"{idle}\" }}) }});\n"
            )
        })
        .collect();
    write_admin_file(cluster, "/tmp/cluster.rhai", &sections);
    cluster
        .admin(&["cluster", "apply", "/tmp/cluster.rhai"])
        .expect_success();
    // Every node has the config before anyone looks for the keeper: a node
    // without it has power off, stays awake and logs nothing about keeping.
    for n in nodes {
        cluster.eventually_logs(*n, "Wake-on-LAN is not armed");
    }
}

/// The machine whose daemon keeps the island awake, as it logs.
fn keeper(cluster: &Cluster, nodes: &[usize]) -> usize {
    let mut found = None;
    eventually_within(PATIENCE, "a node says it keeps the subnet awake", || {
        found = nodes
            .iter()
            .copied()
            .find(|n| cluster.daemon_log(*n).contains("awake for the others"));
        found.is_some()
    });
    found.expect("found")
}

/// The POWER column of `nodes` for the node `id`, as the admin sees it.
fn power_of(cluster: &Cluster, id: &str) -> String {
    let listed = cluster.admin(&["nodes"]);
    let Some(column) = listed
        .stdout
        .lines()
        .next()
        .and_then(|header| header.find("POWER"))
    else {
        return String::new();
    };
    listed
        .stdout
        .lines()
        .find(|line| line.starts_with(id))
        .and_then(|line| line.get(column..))
        .map(|rest| {
            rest.split("  ")
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned()
        })
        .unwrap_or_default()
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn node_sleep_then_wake_with_the_fake() {
    let cluster = cluster("power-sleep", 3);
    // Power on, but no node gets idle long enough to sleep by itself.
    enable_power(&cluster, &[1, 2, 3], "1h");
    // The keeper of the island never sleeps: ask another node, node2
    // unless node2 keeps the island.
    let keeper = keeper(&cluster, &[1, 2, 3]);
    let n = if keeper == 2 { 3 } else { 2 };
    let id = cluster.node_id(n);

    cluster.admin(&["node", "sleep", &id]).expect_success();
    eventually_within(PATIENCE, &format!("node{n} suspends"), || {
        has_marker(&cluster, n, "suspended")
    });
    eventually_within(PATIENCE, &format!("nodes shows node{n} asleep"), || {
        power_of(&cluster, &id).starts_with("asleep")
    });
    assert_eq!(power_of(&cluster, &cluster.node_id(keeper)), "awake");
    assert!(!has_marker(&cluster, keeper, "suspended"));

    cluster.admin(&["node", "wake", &id]).expect_success();
    eventually_within(PATIENCE, &format!("node{n} wakes"), || {
        has_marker(&cluster, n, "woken")
    });
    eventually_within(PATIENCE, &format!("nodes shows node{n} awake"), || {
        power_of(&cluster, &id) == "awake"
    });
    assert!(!has_marker(&cluster, n, "suspended"));

    // A sleep request for the keeper is refused by the node itself.
    cluster
        .admin(&["node", "sleep", &cluster.node_id(keeper)])
        .expect_success();
    cluster.eventually_logs(keeper, "an admin asks this node to sleep");
    assert!(!has_marker(&cluster, keeper, "suspended"));
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn an_idle_node_suspends_and_the_keeper_stays_awake() {
    let cluster = cluster("power-idle", 3);
    enable_power(&cluster, &[1, 2, 3], "10s");
    let keeper = keeper(&cluster, &[1, 2, 3]);
    let sleepers: Vec<usize> = [1, 2, 3].into_iter().filter(|n| *n != keeper).collect();
    eventually_within(PATIENCE, "the other nodes suspend", || {
        sleepers
            .iter()
            .all(|n| has_marker(&cluster, *n, "suspended"))
    });
    assert!(!has_marker(&cluster, keeper, "suspended"));
    eventually_within(PATIENCE, "nodes shows them asleep", || {
        sleepers
            .iter()
            .all(|n| power_of(&cluster, &cluster.node_id(*n)).starts_with("asleep"))
    });

    // A container pinned to a sleeping node wakes it.
    let pinned = sleepers[0];
    write_admin_file(
        &cluster,
        "/tmp/my-app/compose.rhai",
        &format!(
            "let web = container(#{{ image: \"{IMAGE}\", pin: Pin::Node(\"node{pinned}\") }});\n"
        ),
    );
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();
    eventually_within(PATIENCE, &format!("node{pinned} wakes"), || {
        has_marker(&cluster, pinned, "woken")
    });
    eventually_within(
        PATIENCE,
        &format!("my-app/web runs on node{pinned}"),
        || {
            let listed = cluster.admin(&["ps"]);
            listed.success
                && listed.stdout.lines().any(|line| {
                    let row: Vec<&str> = line.split_whitespace().collect();
                    row.first() == Some(&"my-app/web")
                        && row.get(2) == Some(&format!("node{pinned}").as_str())
                        && row.get(3) == Some(&"Running")
                })
        },
    );
    // The running container holds it awake; the keeper never slept.
    assert!(!has_marker(&cluster, pinned, "suspended"));
    assert!(!has_marker(&cluster, keeper, "suspended"));
}
