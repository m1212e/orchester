//! End-to-end tests of deployments: signed operations from the admin's
//! machine, folded by every node.

use e2e::{Cluster, eventually};

const APP: &str = "let web = container(#{ image: \"nginx:1\" });\n";

/// Writes `/tmp/my-app/compose.rhai` on the admin's machine.
fn write_app(cluster: &Cluster, compose: &str) {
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
}

/// What `orchester deployments` prints when asked through the machine
/// `nodeN`, or nothing while it does not answer.
fn deployments_via(cluster: &Cluster, n: usize) -> String {
    let listed = cluster.admin(&["deployments", "--via", &format!("node{n}")]);
    if listed.success {
        listed.stdout
    } else {
        String::new()
    }
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn deploy_records_a_deployment_that_every_node_lists() {
    let cluster = Cluster::start("deploy", 2);
    cluster.init();
    cluster.join(2);
    write_app(&cluster, APP);

    let deployed = cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();

    assert!(deployed.contains("Deployed my-app"), "{deployed}");
    for n in [1, 2] {
        eventually(&format!("node{n} lists my-app"), || {
            deployments_via(&cluster, n).contains("my-app")
        });
    }
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn deploy_refuses_a_broken_compose_file_and_changes_nothing() {
    let cluster = Cluster::start("deploy-broken", 1);
    cluster.init();
    write_app(
        &cluster,
        "let web = container(#{ image: \"nginx:1\", imag: \"x\" });\n",
    );

    let error = cluster.admin(&["deploy", "/tmp/my-app"]).expect_failure();

    assert!(error.contains("Not deployed"), "{error}");
    let listed = cluster.admin(&["deployments"]).expect_success();
    assert!(listed.contains("ROOT"), "{listed}");
    assert!(!listed.contains("my-app"), "{listed}");
}
