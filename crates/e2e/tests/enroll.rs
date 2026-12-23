//! End-to-end test of approval (D19.4): a machine that starts with the seed
//! of a node image becomes a member once an admin approved it.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

const SEED: &str = "/tmp/seed.toml";

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn an_approved_machine_becomes_a_member() {
    let cluster = Cluster::start("enroll", 2);
    cluster.init();

    // What `image write` puts on the image, without the image.
    let args = [
        "image",
        "write",
        "--name",
        "web1",
        "--out",
        SEED,
        "--seed-only",
    ];
    cluster.admin(&args).expect_success();
    let seed = cluster.exec("admin", &["cat", SEED], None).expect_success();
    cluster
        .exec(
            "node2",
            &["sh", "-c", &format!("cat > {SEED}")],
            Some(&seed),
        )
        .expect_success();
    let machine = cluster.node_id(2);

    // As `orchester-enroll.service` does on the image: it waits in the
    // background until the machine is approved.
    let enroll = format!("orchester os enroll --seed {SEED} >/tmp/enroll.log 2>&1 &");
    cluster
        .exec("node2", &["sh", "-c", &enroll], None)
        .expect_success();
    let patience = Duration::from_secs(60);
    eventually_within(patience, "web1 waits for approval", || {
        let pending = cluster.admin(&["node", "pending"]);
        pending.success && pending.stdout.contains("web1") && pending.stdout.contains(&machine)
    });
    let nodes = cluster.admin(&["nodes"]).expect_success();
    assert!(!nodes.contains(&machine), "not a member yet:\n{nodes}");

    cluster.admin(&["node", "approve", "web1"]).expect_success();

    cluster.eventually_lists(1, &machine);
    cluster.eventually_lists(2, &machine);
    let pending = cluster.admin(&["node", "pending"]).expect_success();
    assert!(!pending.contains("web1"), "{pending}");
    // The admin's machine can reach it from now on, though not over SSH.
    assert!(cluster.cluster_file().contains(&machine));
    assert!(
        !cluster.exec("node2", &["test", "-e", SEED], None).success,
        "the seed is deleted"
    );
}
