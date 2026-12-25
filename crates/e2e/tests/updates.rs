//! End-to-end tests of health checks and of deployments that replace one
//! replica after the other.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

/// Pulling and starting a container takes longer than a sync.
const PATIENCE: Duration = Duration::from_secs(120);

/// Deploys two replicas of the test image that serve `version` at
/// `/version` on port 80 of the nodes, and are healthy if `path` is there.
fn deploy(cluster: &Cluster, version: &str, path: &str) {
    let compose = format!(
        r#"let web = container(#{{
            image: "registry:5000/orchester-test:1",
            replicas: 2,
            files: #{{ "/version": "{version}" }},
            ports: [port(#{{ container: 8080, host: 80, expose: true }})],
            health_check: health_check(#{{ path: "{path}", interval_seconds: 2, retries: 2, start_seconds: 5 }}),
        }});
        "#
    );
    deploy_file(cluster, "shop", &compose);
}

fn deploy_file(cluster: &Cluster, app: &str, compose: &str) {
    let write = format!("mkdir -p /tmp/{app} && cat > /tmp/{app}/compose.rhai");
    cluster
        .exec("admin", &["sh", "-c", &write], Some(compose))
        .expect_success();
    cluster
        .admin(&["deploy", &format!("/tmp/{app}")])
        .expect_success();
}

/// Waits until both replicas run and none waits for the other.
fn settles(cluster: &Cluster) {
    eventually_within(PATIENCE, "both replicas are up to date", || {
        let listed = cluster.admin(&["ps"]).stdout;
        listed.matches("Running").count() == 2 && !listed.contains("waits for")
    });
}

/// The version `node` serves.
fn version(cluster: &Cluster, node: &str) -> String {
    let url = format!("http://{node}/version");
    let get = ["curl", "-fsS", "--noproxy", "*", "--max-time", "3", &url];
    cluster.exec("admin", &get, None).stdout
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_deployment_drops_no_request_and_stops_at_a_version_that_does_not_work() {
    let cluster = Cluster::start("updates", 2);
    cluster.init();
    cluster.join(2);
    deploy(&cluster, "one", "/version");
    for node in ["node1", "node2"] {
        eventually_within(
            PATIENCE,
            &format!("{node} serves the first version"),
            || version(&cluster, node) == "one",
        );
    }
    settles(&cluster);

    // Asks both nodes all the time while the versions change.
    let ask = r#"nohup sh -c 'while [ ! -e /tmp/done ]; do
            for node in node1 node2; do
                curl -fsS --noproxy "*" --max-time 3 "http://$node/version" >/dev/null || echo "$(date +%T) $node"
                echo >>/tmp/asked
            done
            sleep 0.05
        done' >/tmp/failed 2>&1 &"#;
    cluster
        .exec("admin", &["sh", "-c", ask], None)
        .expect_success();
    deploy(&cluster, "two", "/version");
    for node in ["node1", "node2"] {
        eventually_within(
            PATIENCE,
            &format!("{node} serves the second version"),
            || version(&cluster, node) == "two",
        );
    }

    settles(&cluster);

    deploy(&cluster, "three", "/not-there");
    eventually_within(PATIENCE, "the first replica does not work", || {
        let listed = cluster.admin(&["ps"]).stdout;
        listed.contains("/not-there answered 404") && listed.contains("waits for replica 0")
    });
    std::thread::sleep(Duration::from_secs(10));
    for node in ["node1", "node2"] {
        assert_eq!(version(&cluster, node), "two", "{node}");
    }

    let read = "touch /tmp/done; cat /tmp/failed; wc -l </tmp/asked >&2";
    let asked = cluster.exec("admin", &["sh", "-c", read], None);
    assert_eq!(asked.stdout, "", "of {} requests", asked.stderr);
    let count: u32 = asked.stderr.trim().parse().expect("a number of requests");
    assert!(count > 100, "only {count} requests");
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_replica_that_stops_working_starts_again() {
    let cluster = Cluster::start("unhealthy", 1);
    cluster.init();
    // Works for 15 s after each start, then only looks as if it did.
    deploy_file(
        &cluster,
        "app",
        r#"let web = container(#{
            image: "registry:5000/orchester-test:1",
            command: ["busybox", "sh", "-c", "busybox touch /works; busybox sleep 15; busybox rm /works; busybox sleep 1000"],
            stop_seconds: 1,
            health_check: health_check(#{ command: ["busybox", "test", "-e", "/works"], interval_seconds: 1, retries: 2 }),
        });
        "#,
    );

    let shows = |status: &str| cluster.admin(&["ps"]).stdout.contains(status);
    eventually_within(PATIENCE, "it runs", || shows("Running"));
    cluster.eventually_logs(1, "a replica does not work");
    eventually_within(PATIENCE, "it runs again", || shows("Running"));
}
