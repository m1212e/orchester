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

/// The RESTARTS column of `my-app` as listed through the machine `nodeN`.
fn restarts_via(cluster: &Cluster, n: usize) -> Option<String> {
    deployments_via(cluster, n).lines().find_map(|line| {
        let columns: Vec<&str> = line.split_whitespace().collect();
        (columns.first() == Some(&"my-app")).then(|| columns[3].to_owned())
    })
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn undeploy_removes_the_deployment_everywhere() {
    let cluster = Cluster::start("undeploy", 2);
    cluster.init();
    cluster.join(2);
    write_app(&cluster, APP);
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();
    for n in [1, 2] {
        eventually(&format!("node{n} lists my-app"), || {
            deployments_via(&cluster, n).contains("my-app")
        });
    }

    let undeployed = cluster.admin(&["undeploy", "my-app"]).expect_success();

    assert!(undeployed.contains("Undeployed my-app"), "{undeployed}");
    for n in [1, 2] {
        eventually(&format!("node{n} no longer lists my-app"), || {
            let listed = deployments_via(&cluster, n);
            listed.contains("ROOT") && !listed.contains("my-app")
        });
    }
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn redeploy_counts_a_restart() {
    let cluster = Cluster::start("redeploy", 1);
    cluster.init();
    write_app(&cluster, APP);
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();
    assert_eq!(restarts_via(&cluster, 1).as_deref(), Some("0"));

    let redeployed = cluster.admin(&["redeploy", "my-app"]).expect_success();

    assert!(
        redeployed.contains("Redeployed my-app (restart 1)"),
        "{redeployed}"
    );
    assert_eq!(restarts_via(&cluster, 1).as_deref(), Some("1"));
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn undeploy_of_an_unknown_name_fails() {
    let cluster = Cluster::start("undeploy-unknown", 1);
    cluster.init();

    let error = cluster.admin(&["undeploy", "my-app"]).expect_failure();

    assert!(error.contains("No deployment named"), "{error}");
}
