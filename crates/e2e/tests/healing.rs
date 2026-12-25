//! End-to-end tests of self-healing (D9.5, D9.6): replicas move off nodes
//! that stop or are cut off, and a node that comes back stops what moved
//! away from it.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

const IMAGE: &str = "registry:5000/orchester-test:1";

/// How long the cluster has to move a replica: a node is dead after about
/// 22 s of silence, then the image is pulled and started elsewhere.
const MOVE_WITHIN: Duration = Duration::from_secs(60);
/// Pulling and starting the first container takes longer than a sync.
const PATIENCE: Duration = Duration::from_secs(90);

/// A cluster of three nodes with `my-app/web` (one replica of the test
/// image) deployed and running; returns it with the number of the machine
/// that runs the replica.
fn running(name: &str) -> (Cluster, usize) {
    let cluster = Cluster::start(name, 3);
    cluster.init();
    cluster.join(2);
    cluster.join(3);
    let compose = format!("let web = container(#{{ image: \"{IMAGE}\" }});\n");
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

    eventually_within(PATIENCE, "ps shows my-app/web running", || {
        running_on(&cluster).len() == 1
    });
    let node = running_on(&cluster)[0].clone();
    let n = machine_number(&node);
    (cluster, n)
}

/// `node3` → 3.
fn machine_number(node: &str) -> usize {
    node.strip_prefix("node")
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{node} is not a machine of the cluster"))
}

/// The rows of `ps` (`--local` on the machine `via`, else from the admin's
/// machine), split into columns, without the header; nothing while no node
/// answers.
fn ps_rows(cluster: &Cluster, via: Option<usize>) -> Option<Vec<Vec<String>>> {
    let listed = match via {
        Some(n) => cluster.node(n, &["ps", "--local"]),
        None => cluster.admin(&["ps"]),
    };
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

/// The nodes `ps` from the admin's machine shows running a replica of
/// `my-app/web`.
fn running_on(cluster: &Cluster) -> Vec<String> {
    running_in(&ps_rows(cluster, None).unwrap_or_default())
}

fn running_in(rows: &[Vec<String>]) -> Vec<String> {
    rows.iter()
        .filter(|row| row[0] == "my-app/web" && row.get(3).map(String::as_str) == Some("Running"))
        .map(|row| row[2].clone())
        .collect()
}

/// Whether the runtime on the machine `nodeN` answers and runs no replica
/// of `my-app/web`: it stopped (and deleted) the one it had.
fn runtime_runs_no_replica(cluster: &Cluster, n: usize) -> bool {
    let listed = cluster.node(n, &["helper", "check", "--list"]);
    listed.success
        && !listed
            .stdout
            .lines()
            .any(|line| line.starts_with("my-app/web/") && line.ends_with(" Running"))
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_container_moves_when_its_node_stops() {
    let (cluster, n) = running("heal-moves");

    cluster.stop(n);

    let stopped = format!("node{n}");
    eventually_within(MOVE_WITHIN, "my-app/web runs on another node", || {
        let nodes = running_on(&cluster);
        nodes.len() == 1 && nodes[0] != stopped
    });
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_returning_node_stops_its_moved_container() {
    let (cluster, n) = running("heal-returns");
    cluster.stop(n);
    let stopped = format!("node{n}");
    eventually_within(MOVE_WITHIN, "my-app/web runs on another node", || {
        let nodes = running_on(&cluster);
        nodes.len() == 1 && nodes[0] != stopped
    });

    cluster.start_machine(n);

    eventually_within(
        MOVE_WITHIN,
        &format!("{stopped}'s runtime stops its old replica"),
        || runtime_runs_no_replica(&cluster, n),
    );
    // `ps` may ask the returned node, which learns the others' reports late.
    let one_elsewhere = || {
        let nodes = running_on(&cluster);
        nodes.len() == 1 && nodes[0] != stopped
    };
    eventually_within(MOVE_WITHIN, "ps shows it on one other node", one_elsewhere);
    // And it stays that way: the returning node does not start it again.
    std::thread::sleep(Duration::from_secs(5));
    assert!(runtime_runs_no_replica(&cluster, n));
    assert!(one_elsewhere());
}

/// The `(container, replica, node)` of each row of `ps`.
fn placements_in(rows: &[Vec<String>]) -> Vec<(String, String, String)> {
    rows.iter()
        .map(|row| (row[0].clone(), row[1].clone(), row[2].clone()))
        .collect()
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn the_minority_side_of_a_partition_starts_nothing() {
    let (cluster, a) = running("heal-partition");
    let before = ps_rows(&cluster, Some(a)).expect("ps --local answers on the node");
    let majority: Vec<usize> = (1..=3).filter(|n| *n != a).collect();
    let alone = format!("node{a}");

    cluster.partition(&[a]);

    // The majority side moves the container to one of its nodes.
    let via = format!("node{}", majority[0]);
    let ps_majority = || {
        let listed = cluster.admin(&["ps", "--via", &via]);
        if listed.success && listed.stdout.starts_with("CONTAINER") {
            listed
                .stdout
                .lines()
                .skip(1)
                .map(|line| line.split_whitespace().map(str::to_owned).collect())
                .collect()
        } else {
            Vec::new()
        }
    };
    eventually_within(MOVE_WITHIN, "the majority side runs my-app/web", || {
        let nodes = running_in(&ps_majority());
        nodes.len() == 1 && nodes[0] != alone
    });
    // A, alone, keeps its replica running and writes no placement.
    let during = ps_rows(&cluster, Some(a)).expect("ps --local answers on the cut-off node");
    assert_eq!(placements_in(&during), placements_in(&before));
    let listed = cluster
        .node(a, &["helper", "check", "--list"])
        .expect_success();
    assert!(
        listed
            .lines()
            .any(|line| line.starts_with("my-app/web/0 ") && line.ends_with(" Running")),
        "{listed}"
    );

    cluster.heal();

    eventually_within(MOVE_WITHIN, "exactly one replica runs", || {
        let nodes = running_in(&ps_majority());
        nodes.len() == 1 && nodes[0] != alone && runtime_runs_no_replica(&cluster, a)
    });
}
