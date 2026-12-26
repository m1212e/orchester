//! End-to-end tests of replicated volumes (D18): the data of a container is
//! on several nodes, and the container finds it wherever it starts next.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

/// Pulling and starting a container takes longer than a sync.
const PATIENCE: Duration = Duration::from_secs(90);
/// A node is dead after about 22 s of silence. Then the volume is taken
/// over, and the image is pulled and started elsewhere.
const MOVE_WITHIN: Duration = Duration::from_secs(90);
/// Logs how often it was started, and what was written and is safe. (No
/// `sync`: that waits for all disks of the kernel, which the machines of all
/// tests share.)
const APP: &str = r#"
    let db = container(#{
        image: "registry:5000/orchester-test:1",
        command: ["busybox", "sh", "-c", `
            echo start | busybox dd of=/data/starts oflag=append conv=notrunc,fsync 2>/dev/null
            echo "start $(busybox wc -l < /data/starts)"
            n=0
            while true; do
                n=$((n + 1))
                echo "$n" | busybox dd of=/data/ticks conv=fsync 2>/dev/null && echo "tick $n"
                busybox sleep 1
            done`],
        volumes: [volume(#{ name: "data", mount: "/data", MODE })],
    });
"#;

const REPLICATED: &str = "mode: VolumeMode::Dynamic, replicas: 3, size_gb: 1";

fn deploy(cluster: &Cluster, mode: &str) {
    let write = "mkdir -p /tmp/my-app && cat > /tmp/my-app/compose.rhai";
    let compose = APP.replace("MODE", mode);
    cluster
        .exec("admin", &["sh", "-c", write], Some(&compose))
        .expect_success();
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();
}

/// Three nodes, with the container running; returns also the number of the
/// machine it runs on.
fn running(name: &str, mode: &str) -> (Cluster, usize) {
    let cluster = Cluster::start(name, 3);
    cluster.init();
    cluster.join(2);
    cluster.join(3);
    deploy(&cluster, mode);
    let node = eventually_starts(&cluster, "node1", 1, None);
    (cluster, node)
}

/// Waits until the container's start number `count` is on a node other than
/// `not_on`, as the machine `via` knows; returns the number of that machine.
fn eventually_starts(cluster: &Cluster, via: &str, count: u32, not_on: Option<usize>) -> usize {
    let mut node = 0;
    let what = format!("my-app/db logs start {count} on a node other than {not_on:?}");
    eventually_within(MOVE_WITHIN, &what, || {
        let Some(n) = running_on(cluster, via).filter(|n| Some(*n) != not_on) else {
            return false;
        };
        node = n;
        let logs = cluster.admin(&["logs", "my-app/db", "--via", via]);
        logs.success && logs.stdout.lines().any(|l| l == format!("start {count}"))
    });
    node
}

/// The machine `ps` shows running the container.
fn running_on(cluster: &Cluster, via: &str) -> Option<usize> {
    let listed = cluster.admin(&["ps", "--via", via]);
    let row = listed
        .stdout
        .lines()
        .find(|line| line.starts_with("my-app/db"))?;
    let columns: Vec<&str> = row.split_whitespace().collect();
    (listed.success && columns.get(3) == Some(&"Running"))
        .then(|| columns[2].strip_prefix("node")?.parse().ok())
        .flatten()
}

/// `(node, copy)` of each row of `volumes list`.
fn copies(cluster: &Cluster, via: &str) -> Vec<(String, String)> {
    let listed = cluster.admin(&["volumes", "list", "--via", via]);
    let rows = listed.stdout.lines().skip(1).map(|line| {
        let columns: Vec<&str> = line.split_whitespace().collect();
        (
            columns[3].to_owned(),
            columns[4..columns.len() - 1].join(" "),
        )
    });
    let mut rows: Vec<_> = rows.collect();
    rows.sort();
    rows
}

fn eventually_all_in_sync(cluster: &Cluster, serving: usize) {
    let via = format!("node{serving}");
    let mut last = Vec::new();
    let started = std::time::Instant::now();
    loop {
        let expected: Vec<_> = (1..=3)
            .map(|n| {
                let copy = if n == serving { "in use" } else { "in sync" };
                (format!("node{n}"), copy.to_owned())
            })
            .collect();
        if last == expected {
            return;
        }
        assert!(started.elapsed() < PATIENCE, "the copies are {last:?}");
        std::thread::sleep(Duration::from_millis(500));
        last = copies(cluster, &via);
    }
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_container_finds_its_replicated_data_on_another_node() {
    let (cluster, first) = running("replicated-moves", REPLICATED);
    eventually_all_in_sync(&cluster, first);

    cluster.stop(first);

    let via = format!("node{}", if first == 1 { 2 } else { 1 });
    let second = eventually_starts(&cluster, &via, 2, Some(first));

    // The node comes back and catches up with what it missed.
    cluster.start_machine(first);
    eventually_all_in_sync(&cluster, second);

    // An update keeps the data as well.
    deploy(&cluster, &format!("{REPLICATED}, read_only: false"));
    cluster.admin(&["undeploy", "my-app"]).expect_success();
    eventually_within(PATIENCE, "the volume can be deleted", || {
        cluster
            .admin(&["volumes", "remove", "my-app/db", "data", "--yes"])
            .success
    });
    eventually_within(PATIENCE, "no copy is left", || {
        (1..=3).all(|n| copies(&cluster, &format!("node{n}")).is_empty())
    });
    deploy(&cluster, REPLICATED);
    eventually_starts(&cluster, "node1", 1, None);
}

/// The last tick in the container's log, asked on the machine itself.
fn last_tick(cluster: &Cluster, n: usize) -> u32 {
    let logs = cluster.node(n, &["logs", "my-app/db", "--local"]);
    let mut ticks = logs.stdout.lines().filter_map(|l| l.strip_prefix("tick "));
    ticks.next_back().and_then(|t| t.parse().ok()).unwrap_or(0)
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_node_that_is_cut_off_can_not_write_to_a_volume_that_moved() {
    let (cluster, first) = running("replicated-partition", REPLICATED);
    eventually_all_in_sync(&cluster, first);
    eventually_within(PATIENCE, "the container writes", || {
        last_tick(&cluster, first) > 2
    });

    cluster.partition(&[first]);

    let via = format!("node{}", if first == 1 { 2 } else { 1 });
    let second = eventually_starts(&cluster, &via, 2, Some(first));
    // What the old container still writes never counts as written.
    let before = last_tick(&cluster, first);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(last_tick(&cluster, first), before);

    cluster.heal();

    eventually_all_in_sync(&cluster, second);
    assert_eq!(running_on(&cluster, &via), Some(second));
    eventually_starts(&cluster, &via, 2, Some(first));
    // The node that was cut off does not take the volume back, not even
    // until it learns that the container moved.
    std::thread::sleep(Duration::from_secs(15));
    let logs = cluster
        .admin(&["logs", "my-app/db", "--via", &via])
        .expect_success();
    let starts: Vec<&str> = logs.lines().filter(|l| l.starts_with("start ")).collect();
    assert_eq!(starts, ["start 2"]);
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_replicated_volume_outlives_restarts_of_the_daemon_and_the_helper() {
    let (cluster, node) = running("replicated-restarts", REPLICATED);
    eventually_all_in_sync(&cluster, node);
    let machine = format!("node{node}");

    for service in ["orchester", "orchester-helper"] {
        let restart = format!("kill -INT $(cat /var/lib/orchester-e2e/{service}.pid)");
        // A clean exit of the daemon's unit is not restarted: fail it.
        let restart = match service {
            "orchester" => restart.replace("-INT", "-KILL"),
            _ => restart,
        };
        cluster
            .exec(&machine, &["sh", "-c", &restart], None)
            .expect_success();
        let before = last_tick(&cluster, node);
        eventually_within(PATIENCE, "the container goes on writing", || {
            last_tick(&cluster, node) > before + 5
        });
    }

    let logs = cluster
        .node(node, &["logs", "my-app/db", "--local"])
        .expect_success();
    assert!(!logs.lines().any(|line| line == "start 2"), "{logs}");
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn the_data_of_a_volume_on_one_node_moves_into_a_replicated_one() {
    let (cluster, node) = running("replicated-adopts", "mode: VolumeMode::Static");
    let only: Vec<_> = copies(&cluster, "node1");
    assert_eq!(only, [(format!("node{node}"), "only one".to_owned())]);

    deploy(&cluster, REPLICATED);

    let now = eventually_starts(&cluster, "node1", 2, None);
    assert_eq!(now, node, "it starts where its data is");
    // What was there before stays until it is deleted.
    let leftover = (format!("node{node}"), "only one".to_owned());
    eventually_within(PATIENCE, "three nodes have a copy", || {
        copies(&cluster, "node1").len() == 4
    });
    assert!(copies(&cluster, "node1").contains(&leftover));
    cluster
        .admin(&["volumes", "remove", "my-app/db", "data", "--yes"])
        .expect_success();
    eventually_all_in_sync(&cluster, now);
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_cluster_that_lost_its_power_finds_the_data_again() {
    let (cluster, node) = running("replicated-power", REPLICATED);
    eventually_all_in_sync(&cluster, node);

    for n in 1..=3 {
        cluster.stop(n);
    }
    for n in 1..=3 {
        cluster.start_machine(n);
    }

    let now = eventually_starts(&cluster, "node1", 2, None);
    eventually_all_in_sync(&cluster, now);
}
