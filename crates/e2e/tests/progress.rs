//! End-to-end tests of what `orchester deploy` shows: what changes, and how
//! far the cluster is until everything works.

use e2e::{Cluster, Output};

fn compose(version: &str) -> String {
    format!(
        r#"let web = container(#{{
            image: "registry:5000/orchester-test:{version}",
            command: ["busybox", "sleep", "1000"],
            replicas: 2,
            stop_seconds: 1,
        }});
        let job = container(#{{
            image: "registry:5000/orchester-test:1",
            command: ["busybox", "true"],
            restart: "Never",
        }});"#
    )
}

/// Runs `orchester deploy` the way an admin does, who has not turned off the
/// waiting.
fn deploy(cluster: &Cluster, compose: &str, args: &str) -> Output {
    let run = format!(
        "mkdir -p /tmp/my-app && cat > /tmp/my-app/compose.rhai && \
         env -u ORCHESTER_DETACH orchester deploy /tmp/my-app {args}"
    );
    cluster.exec("admin", &["sh", "-c", &run], Some(compose))
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn deploy_ends_once_everything_works_or_says_what_does_not() {
    let cluster = Cluster::start("progress", 2);
    cluster.init();
    cluster.join(2);

    let planned = deploy(&cluster, &compose("1"), "--dry-run").expect_success();
    assert_eq!(planned, "+ my-app/job\n+ my-app/web\n");
    let deployments = cluster.admin(&["deployments"]).expect_success();
    assert!(!deployments.contains("my-app"), "{deployments}");

    let shown = deploy(&cluster, &compose("1"), "").expect_success();
    assert!(shown.contains("my-app/job  1/1 finished"), "{shown}");
    assert!(shown.contains("my-app/web  2/2 ready"), "{shown}");
    let ps = cluster.admin(&["ps"]).expect_success();
    assert_eq!(ps.matches("Running").count(), 2, "{ps}");

    let scrape =
        "exec 3<>/dev/tcp/127.0.0.1/9464; printf 'GET /metrics HTTP/1.1\\r\\n\\r\\n' >&3; cat <&3";
    let metrics = cluster
        .exec("node1", &["bash", "-c", scrape], None)
        .expect_success();
    assert!(metrics.starts_with("HTTP/1.1 200 OK\r\n"), "{metrics}");
    for text in [
        "orchester_node_up{node=\"node2\"} 1",
        "orchester_replica_running{container=\"my-app/web\",replica=\"0\"",
        "orchester_container_memory_bytes{container=\"my-app/web\"",
    ] {
        assert!(metrics.contains(text), "{text} is missing:\n{metrics}");
    }

    let shown = deploy(&cluster, &compose("1"), "").expect_success();
    assert!(shown.contains("already deployed like this"), "{shown}");

    // An image that does not exist: the old replicas go on.
    let failed = deploy(&cluster, &compose("none"), "--timeout 20s");
    assert!(!failed.success, "{}", failed.stdout);
    assert!(
        failed.stdout.contains(
            "~ my-app/web: image registry:5000/orchester-test:1 → registry:5000/orchester-test:none"
        ),
        "{}",
        failed.stdout
    );
    assert!(
        failed.stderr.contains("not all of it works") && failed.stderr.contains("my-app/web/0"),
        "{}",
        failed.stderr
    );
    let ps = cluster.admin(&["ps"]).expect_success();
    assert_eq!(ps.matches("Running").count(), 2, "{ps}");

    let redeploy = "env -u ORCHESTER_DETACH orchester redeploy my-app";
    deploy(&cluster, &compose("1"), "").expect_success();
    let shown = cluster
        .exec("admin", &["sh", "-c", redeploy], None)
        .expect_success();
    assert!(shown.contains("my-app/web  2/2 ready"), "{shown}");
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn status_shows_the_live_cluster_and_the_logs_of_a_container() {
    let cluster = Cluster::start("status", 2);
    cluster.init();
    cluster.join(2);
    let compose = r#"let web = container(#{
        image: "registry:5000/orchester-test:1",
        command: ["busybox", "sh", "-c", "echo hello from the log; busybox sleep 1000"],
        replicas: 2,
        stop_seconds: 1,
    });"#;
    deploy(&cluster, compose, "").expect_success();

    // `script` gives it a terminal; what it draws ends up in a file.
    let watch = "stty rows 40 cols 120; exec orchester status";
    let run = format!("(sleep 6; printf q) | script -qec '{watch}' /tmp/drawn > /dev/null");
    cluster
        .exec("admin", &["sh", "-c", &run], None)
        .expect_success();
    let drawn = cluster
        .exec("admin", &["cat", "/tmp/drawn"], None)
        .expect_success();
    for text in ["Nodes", "node1", "node2", "my-app", "Running", "hello"] {
        assert!(drawn.contains(text), "{text} is missing:\n{drawn}");
    }
}
