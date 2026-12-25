//! End-to-end tests of rolling upgrades (D12): the admin publishes a binary,
//! and the nodes replace theirs with it one at a time.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

/// The binary the e2e builder builds with `ORCHESTER_VERSION=99.0.0`.
const BINARY_99: &str = "/target/e2e/orchester-99";

/// The Rust target of the e2e machines.
fn target(cluster: &Cluster) -> String {
    let arch = cluster
        .exec("admin", &["uname", "-m"], None)
        .expect_success();
    format!("{}-unknown-linux-gnu", arch.trim())
}

/// A cluster of `nodes` nodes.
fn cluster(name: &str, nodes: usize) -> Cluster {
    let cluster = Cluster::start(name, nodes);
    cluster.init();
    for n in 2..=nodes {
        cluster.join(n);
    }
    cluster
}

/// `cluster upgrade --version 99.0.0 --binary <target>=<file>` on the
/// admin's machine.
fn upgrade(cluster: &Cluster, file: &str, more: &[&str]) -> e2e::Output {
    let binary = format!("{}={file}", target(cluster));
    let args = [
        "cluster",
        "upgrade",
        "--version",
        "99.0.0",
        "--binary",
        &binary,
    ];
    cluster.admin(&[&args, more].concat())
}

fn publish(cluster: &Cluster, file: &str) -> String {
    upgrade(cluster, file, &[]).expect_success()
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn upgrade_publishes_the_binary() {
    let cluster = cluster("upgrade-publish", 2);
    let before = cluster
        .admin(&["cluster", "upgrade", "--status"])
        .expect_success();
    assert!(before.contains("No upgrade published"), "{before}");

    let published = publish(&cluster, BINARY_99);

    assert!(published.contains("99.0.0"), "{published}");
    eventually_within(Duration::from_secs(30), "the status names 99.0.0", || {
        let status = cluster.admin(&["cluster", "upgrade", "--status"]);
        status.success && status.stdout.contains("Target version 99.0.0 (1 binaries)")
    });
    // The file went into a node's blob store, not stays in its incoming
    // folder.
    for n in [1, 2] {
        let left = cluster.exec(
            &format!("node{n}"),
            &[
                "sh",
                "-c",
                "ls -A /root/.local/share/orchester/incoming 2>/dev/null",
            ],
            None,
        );
        assert!(left.stdout.trim().is_empty(), "node{n}: {}", left.stdout);
    }
}

/// The rows of the `NODE  VERSION  STATE` table of `cluster upgrade
/// --status`: (node id, version, state).
fn version_rows(status: &str) -> Vec<(String, String, String)> {
    status
        .lines()
        .skip_while(|line| !line.starts_with("NODE  VERSION  STATE"))
        .skip(1)
        .filter_map(|line| {
            let mut columns = line.splitn(3, "  ");
            Some((
                columns.next()?.to_owned(),
                columns.next()?.to_owned(),
                columns.next()?.to_owned(),
            ))
        })
        .collect()
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn an_upgrade_rolls_through_all_nodes() {
    let cluster = Cluster::start("upgrade-roll", 3);
    let ids = [cluster.init(), cluster.join(2), cluster.join(3)];

    publish(&cluster, BINARY_99);

    // Polled by hand, so a timeout shows the last status.
    let all_upgraded = |status: &str| {
        let rows = version_rows(status);
        ids.iter().all(|id| {
            rows.iter().any(|(node, version, state)| {
                node == id && version == "99.0.0" && state == "running"
            })
        })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    let last = loop {
        let status = cluster.admin(&["cluster", "upgrade", "--status"]);
        let shown = format!("{}{}", status.stdout, status.stderr);
        if status.success && all_upgraded(&status.stdout) {
            break shown;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "not every node runs 99.0.0 after 5 minutes:\n{shown}"
        );
        std::thread::sleep(Duration::from_secs(2));
    };
    assert!(last.contains("Target version 99.0.0"), "{last}");
    // Each machine runs the new binary itself.
    for n in 1..=3 {
        let version = cluster.node(n, &["self-check"]);
        assert!(
            version.stdout.contains("99.0.0"),
            "node{n}: {}",
            version.stdout
        );
    }
    eventually_within(Duration::from_secs(60), "nodes lists all three", || {
        let listed = cluster.admin(&["nodes"]);
        listed.success && ids.iter().all(|id| listed.stdout.contains(id.as_str()))
    });
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_binary_that_fails_its_self_check_is_not_installed() {
    let cluster = Cluster::start("upgrade-broken", 3);
    let ids = [cluster.init(), cluster.join(2), cluster.join(3)];
    // Not a program, but published with its own hash.
    cluster
        .exec(
            "admin",
            &["sh", "-c", "head -c 65536 /dev/urandom >/tmp/broken"],
            None,
        )
        .expect_success();

    // As a new helper it does not run, so nothing is published.
    let refused = upgrade(&cluster, "/tmp/broken", &[]).expect_failure();
    assert!(refused.contains("Could not install"), "{refused}");
    let status = cluster.admin(&["cluster", "upgrade", "--status"]);
    let status = status.expect_success();
    assert!(status.contains("No upgrade published"), "{status}");

    upgrade(&cluster, "/tmp/broken", &["--skip-helpers"]).expect_success();

    let mut rows = Vec::new();
    eventually_within(Duration::from_secs(120), "a node reports Failed", || {
        let status = cluster.admin(&["cluster", "upgrade", "--status"]);
        rows = version_rows(&status.stdout);
        status.success && rows.iter().any(|(_, _, state)| state.starts_with("failed"))
    });
    // It blocks the rest: nobody runs or downloads 99.0.0, for a while.
    std::thread::sleep(Duration::from_secs(15));
    let status = cluster
        .admin(&["cluster", "upgrade", "--status"])
        .expect_success();
    let rows = version_rows(&status);
    let failed: Vec<_> = rows
        .iter()
        .filter(|(_, _, state)| state.starts_with("failed"))
        .collect();
    assert_eq!(failed.len(), 1, "{status}");
    for id in &ids {
        let (_, version, state) = rows
            .iter()
            .find(|(node, _, _)| node == id)
            .unwrap_or_else(|| panic!("{id} reports no version: {status}"));
        assert_ne!(version, "99.0.0", "{status}");
        assert!(
            state == "running" || state.starts_with("failed"),
            "{id}: {state}\n{status}"
        );
    }
    // Every machine still runs its old binary.
    for n in 1..=3 {
        cluster.node(n, &["self-check"]).expect_success();
    }
}
