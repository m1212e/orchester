//! End-to-end tests of placement (D8): deployed containers run on the
//! nodes, through the helper and containerd.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

const IMAGE: &str = "registry:5000/orchester-test:1";

/// Pulling and starting a container takes longer than a sync.
const PATIENCE: Duration = Duration::from_secs(90);

/// Writes `/tmp/my-app/compose.rhai` on the admin's machine with one
/// container `web` of the test image.
fn write_app(cluster: &Cluster, fields: &str) {
    let compose = format!("let web = container(#{{ image: \"{IMAGE}\"{fields} }});\n");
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
}

/// A cluster of `nodes` nodes with `my-app` deployed.
fn deployed(name: &str, nodes: usize, fields: &str) -> Cluster {
    let cluster = Cluster::start(name, nodes);
    cluster.init();
    for n in 2..=nodes {
        cluster.join(n);
    }
    write_app(&cluster, fields);
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();
    cluster
}

/// The rows of `orchester ps` on the admin's machine, split into columns,
/// without the header; nothing while no node answers.
fn ps(cluster: &Cluster) -> Option<Vec<Vec<String>>> {
    let listed = cluster.admin(&["ps"]);
    if !listed.success || !listed.stdout.starts_with("CONTAINER") {
        return None;
    }
    Some(
        listed
            .stdout
            .lines()
            .skip(1)
            .map(|line| line.split_whitespace().map(str::to_owned).collect())
            .collect(),
    )
}

/// The nodes `ps` shows running a replica of `my-app/web`, by replica.
fn running_on(cluster: &Cluster) -> Vec<String> {
    ps(cluster)
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row[0] == "my-app/web" && row.get(3).map(String::as_str) == Some("Running"))
        .map(|row| row[2].clone())
        .collect()
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_deployed_container_runs_on_a_node() {
    let cluster = deployed("ps-runs", 2, "");

    eventually_within(PATIENCE, "ps shows my-app/web running", || {
        running_on(&cluster).len() == 1
    });
    let rows = ps(&cluster).expect("ps answers");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][1], "0");
    assert!(
        ["node1", "node2"].contains(&rows[0][2].as_str()),
        "{rows:?}"
    );
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn replicas_spread_over_nodes() {
    let cluster = deployed("ps-spread", 3, ", replicas: 2");

    eventually_within(PATIENCE, "ps shows two replicas running", || {
        running_on(&cluster).len() == 2
    });
    let nodes = running_on(&cluster);
    assert_ne!(nodes[0], nodes[1], "two replicas on one node: {nodes:?}");
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn undeploy_stops_the_containers() {
    let cluster = deployed("ps-undeploy", 2, "");
    eventually_within(PATIENCE, "ps shows my-app/web running", || {
        running_on(&cluster).len() == 1
    });

    cluster.admin(&["undeploy", "my-app"]).expect_success();

    eventually_within(PATIENCE, "ps no longer lists my-app", || {
        ps(&cluster).is_some_and(|rows| rows.is_empty())
    });
    for n in [1, 2] {
        eventually_within(PATIENCE, &format!("node{n}'s runtime runs nothing"), || {
            let listed = cluster.node(n, &["helper", "check", "--list"]);
            listed.success && !listed.stdout.contains("my-app")
        });
    }
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn pin_set_moves_a_container_to_the_named_node() {
    let cluster = deployed("pin-set", 2, "");
    eventually_within(PATIENCE, "ps shows my-app/web running", || {
        running_on(&cluster).len() == 1
    });
    let first = running_on(&cluster)[0].clone();
    let other = if first == "node1" { "node2" } else { "node1" };

    let pinned = cluster
        .admin(&["pin", "set", "my-app/web", other])
        .expect_success();

    assert!(
        pinned.contains(&format!("Pinned my-app/web to {other}")),
        "{pinned}"
    );
    eventually_within(PATIENCE, &format!("my-app/web runs on {other}"), || {
        running_on(&cluster) == [other]
    });
    let shown = cluster
        .admin(&["pin", "show", "my-app/web"])
        .expect_success();
    assert!(
        shown.contains(&format!("pinned to {other} (pin set)")),
        "{shown}"
    );
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn drain_moves_containers_off_a_node() {
    let cluster = deployed("drain", 3, "");
    eventually_within(PATIENCE, "ps shows my-app/web running", || {
        running_on(&cluster).len() == 1
    });
    let first = running_on(&cluster)[0].clone();
    let n: usize = first
        .strip_prefix("node")
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("runs on {first}, not on a nodeN"));
    let node_id = cluster.node_id(n);

    let drained = cluster.admin(&["node", "drain", &node_id]).expect_success();

    assert!(
        drained.contains(&format!("Draining node {node_id}")),
        "{drained}"
    );
    eventually_within(PATIENCE, &format!("my-app/web leaves {first}"), || {
        let nodes = running_on(&cluster);
        nodes.len() == 1 && nodes[0] != first
    });
    let listed = cluster.admin(&["nodes"]).expect_success();
    let row = listed
        .lines()
        .find(|line| line.starts_with(&node_id))
        .unwrap_or_else(|| panic!("nodes does not list {node_id}: {listed}"));
    assert!(row.contains("draining"), "{row}");
    eventually_within(PATIENCE, &format!("{first}'s runtime runs nothing"), || {
        let listed = cluster.node(n, &["helper", "check", "--list"]);
        listed.success && !listed.stdout.contains("my-app")
    });
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn logs_show_the_output_of_a_container() {
    let cluster = deployed(
        "logs",
        2,
        r#", command: ["busybox", "sh", "-c", "echo started; exec busybox httpd -f -p 8080"]"#,
    );
    eventually_within(PATIENCE, "ps shows my-app/web running", || {
        running_on(&cluster).len() == 1
    });

    eventually_within(PATIENCE, "logs show `started`", || {
        let logs = cluster.admin(&["logs", "my-app/web"]);
        logs.success && logs.stdout.lines().any(|line| line == "started")
    });
}
