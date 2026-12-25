//! End-to-end tests of what containers see besides their image: volumes
//! and files, and that an image's user is looked up in the image.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

/// Pulling and starting a container takes longer than a sync.
const PATIENCE: Duration = Duration::from_secs(90);

/// A container that counts its starts in its volume. `version` only changes
/// the deployment, so its container is replaced.
fn write_app(cluster: &Cluster, version: u32) {
    let compose = format!(
        r#"
        let db = container(#{{
            image: "registry:5000/orchester-test-user:1",
            command: ["busybox", "sh", "-c", `
                echo "$(busybox cat /data/seed) as $(busybox id -un)"
                echo start >> /data/starts
                echo "start $(busybox wc -l < /data/starts), $(busybox cat /etc/app.conf)"
                exec busybox httpd -f -p 8080`],
            volumes: [volume(#{{ name: "data", mount: "/data" }})],
            files: #{{ "/etc/app.conf": file("app.conf") }},
            env: #{{ VERSION: "{version}" }},
        }});
        "#
    );
    for (name, text) in [
        ("compose.rhai", compose.as_str()),
        ("app.conf", "password=${secret:db_password}"),
    ] {
        let write = format!("mkdir -p /tmp/my-app && cat > /tmp/my-app/{name}");
        cluster
            .exec("admin", &["sh", "-c", &write], Some(text))
            .expect_success();
    }
}

/// Deploys and waits for the start number `starts`; returns the node.
fn deploy(cluster: &Cluster, version: u32, starts: u32) -> String {
    write_app(cluster, version);
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();
    let wanted = format!("start {starts}, password=hunter2");
    eventually_within(PATIENCE, &format!("the container logs `{wanted}`"), || {
        let logs = cluster.admin(&["logs", "my-app/db"]);
        logs.success && logs.stdout.contains(&wanted)
    });
    let listed = cluster.admin(&["ps"]).expect_success();
    let row = listed.lines().nth(1).expect("ps lists my-app/db");
    row.split_whitespace()
        .nth(2)
        .expect("a node column")
        .to_owned()
}

/// The rows of `volumes list`, split into columns, without the header.
fn volumes(cluster: &Cluster) -> Vec<Vec<String>> {
    let listed = cluster.admin(&["volumes", "list"]).expect_success();
    listed
        .lines()
        .skip(1)
        .map(|line| line.split_whitespace().map(str::to_owned).collect())
        .collect()
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_volume_outlives_its_container_and_is_found_again() {
    let cluster = Cluster::start("volumes", 2);
    cluster.init();
    cluster.join(2);
    let push = [
        "push-test-image",
        "registry:5000",
        "orchester-test-user",
        "1",
        "app",
    ];
    cluster.exec("node1", &push, None).expect_success();
    cluster
        .exec(
            "admin",
            &["orchester", "secrets", "set", "my-app/db_password"],
            Some("hunter2\n"),
        )
        .expect_success();

    let node = deploy(&cluster, 1, 1);
    let logs = cluster.admin(&["logs", "my-app/db"]).expect_success();
    assert!(logs.contains("from the image as app"), "{logs}");
    // An update makes a new container with the old data.
    assert_eq!(deploy(&cluster, 2, 2), node);
    let row = |used: &str| {
        vec![
            ["my-app/db", "0", "data", &node, "only", "one", used]
                .map(str::to_owned)
                .to_vec(),
        ]
    };
    assert_eq!(volumes(&cluster), row("yes"));

    let refused = cluster
        .admin(&["volumes", "remove", "my-app/db", "data", "--yes"])
        .expect_failure();
    assert!(refused.contains("uses the volume data"), "{refused}");

    cluster.admin(&["undeploy", "my-app"]).expect_success();
    eventually_within(PATIENCE, "the volume is left unused", || {
        volumes(&cluster) == row("no")
    });
    // Deployed again, it is back on the node with its data.
    assert_eq!(deploy(&cluster, 3, 3), node);

    cluster.admin(&["undeploy", "my-app"]).expect_success();
    eventually_within(PATIENCE, "the volume is deleted", || {
        cluster
            .admin(&["volumes", "remove", "my-app/db", "data", "--yes"])
            .success
    });
    eventually_within(PATIENCE, "no volume is listed", || {
        volumes(&cluster).is_empty()
    });
    deploy(&cluster, 4, 1);
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_directory_of_the_node_needs_roots_permission() {
    let cluster = Cluster::start("host-path", 1);
    cluster.init();
    cluster
        .exec(
            "node1",
            &[
                "sh",
                "-c",
                "mkdir -p /srv/media && echo film > /srv/media/list",
            ],
            None,
        )
        .expect_success();
    let compose = r#"
        let media = container(#{
            image: "registry:5000/orchester-test:1",
            command: ["busybox", "sh", "-c", "busybox cat /media/list; exec busybox httpd -f -p 8080"],
            volumes: [volume(#{ name: "media", mount: "/media", host_path: "/srv/media", read_only: true })],
        });
    "#;
    let write = "mkdir -p /tmp/my-app && cat > /tmp/my-app/compose.rhai";
    cluster
        .exec("admin", &["sh", "-c", write], Some(compose))
        .expect_success();
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();

    eventually_within(PATIENCE, "ps says how to allow it", || {
        let listed = cluster.admin(&["ps"]);
        listed.stdout.contains("helper allow-host-path /srv/media")
    });
    cluster
        .node(1, &["helper", "allow-host-path", "/srv/media"])
        .expect_success();
    eventually_within(PATIENCE, "the container reads the directory", || {
        let logs = cluster.admin(&["logs", "my-app/media"]);
        logs.success && logs.stdout.contains("film")
    });
}
