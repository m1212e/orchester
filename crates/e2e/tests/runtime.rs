//! End-to-end tests of the container runtime: the privileged helper and
//! containerd on the nodes (D7). Ignored by default; `just e2e` runs them.

use e2e::{Cluster, eventually};

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn helper_check_reaches_the_helper_on_a_joined_node() {
    let cluster = Cluster::start("helper-check", 1);
    cluster.init();

    // `init` installed the helper as a system service, which starts on its own.
    eventually("the helper answers on node1", || {
        let checked = cluster.node(1, &["helper", "check"]);
        checked.success && checked.stdout.contains("is reachable")
    });
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn helper_check_runs_the_test_image() {
    let cluster = Cluster::start("helper-image", 1);
    cluster.init();
    eventually("the helper answers on node1", || {
        cluster.node(1, &["helper", "check"]).success
    });

    let ran = cluster
        .node(
            1,
            &[
                "helper",
                "check",
                "--image",
                "registry:5000/orchester-test:1",
            ],
        )
        .expect_success();

    assert!(
        ran.contains("ran registry:5000/orchester-test:1"),
        "unexpected output: {ran}"
    );
}
