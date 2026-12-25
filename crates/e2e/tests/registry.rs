//! End-to-end tests of images from a registry that asks for a password.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

const PATIENCE: Duration = Duration::from_secs(90);

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_private_image_runs_once_the_cluster_can_log_in() {
    let cluster = Cluster::start("registry", 1);
    cluster.init();
    cluster.start_private_registry();
    let compose = "let web = container(#{ image: \"vault:5000/team/app:1\" });\n";
    let write = "mkdir -p /tmp/shop && cat > /tmp/shop/compose.rhai";
    cluster
        .exec("admin", &["sh", "-c", write], Some(compose))
        .expect_success();
    cluster.admin(&["deploy", "/tmp/shop"]).expect_success();
    let shows = |text: &str| cluster.admin(&["ps"]).stdout.contains(text);
    eventually_within(PATIENCE, "ps says how to log in", || {
        shows("orchester registry login vault:5000")
    });

    let login = |password: &str| {
        let command = format!(
            "echo {password} | orchester registry login vault:5000 -u e2e --password-stdin --space shop"
        );
        cluster.exec("admin", &["sh", "-c", &command], None)
    };
    login("wrong").expect_success();
    eventually_within(PATIENCE, "ps says that the login does not work", || {
        shows("Does the account")
    });
    let shown = login("e2e-password").expect_success();
    assert!(!shown.contains("e2e-password"), "{shown}");
    eventually_within(PATIENCE, "the container runs", || shows("Running"));

    let listed = cluster.admin(&["registry", "list"]).expect_success();
    assert!(listed.contains("vault:5000  shop"), "{listed}");
    let secrets = cluster.admin(&["secrets", "list"]).expect_success();
    assert!(!secrets.contains("vault"), "{secrets}");
    let log = cluster.daemon_log(1);
    assert!(!log.contains("e2e-password"), "the log names the password");
    cluster
        .admin(&["registry", "logout", "vault:5000", "--space", "shop"])
        .expect_success();
    cluster
        .admin(&["registry", "logout", "vault:5000", "--space", "shop"])
        .expect_failure();
}
