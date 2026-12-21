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
fn publish(cluster: &Cluster, file: &str) -> String {
    let binary = format!("{}={file}", target(cluster));
    cluster
        .admin(&[
            "cluster",
            "upgrade",
            "--version",
            "99.0.0",
            "--binary",
            &binary,
        ])
        .expect_success()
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
