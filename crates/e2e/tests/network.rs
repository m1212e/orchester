//! End-to-end tests of the container network (D6): the helper's devices,
//! containers' overlay addresses and space isolation.

use e2e::{Cluster, eventually};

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
