//! End-to-end tests of backups: of the cluster with its secrets, and of what
//! is in volumes.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

/// Pulling and starting a container takes longer than a sync.
const PATIENCE: Duration = Duration::from_secs(90);

/// Counts up in a file of its volume, and says so.
fn compose(mode: &str) -> String {
    format!(
        r#"let db = container(#{{
            image: "registry:5000/orchester-test:1",
            command: ["busybox", "sh", "-c",
                "echo started with $(busybox cat /data/value) $PASSWORD; busybox sleep 100000"],
            env: #{{ PASSWORD: secret("my-app/password") }},
            volumes: [#{{ name: "data", mount: "/data", {mode} }}],
            stop_seconds: 1,
        }});"#
    )
}

fn deploy(cluster: &Cluster, compose: &str) {
    let run = "mkdir -p /tmp/my-app && cat > /tmp/my-app/compose.rhai && \
               env -u ORCHESTER_DETACH orchester deploy /tmp/my-app --timeout 90s";
    cluster
        .exec("admin", &["sh", "-c", run], Some(compose))
        .expect_success();
}

fn in_container(cluster: &Cluster, script: &str) -> String {
    let args = ["exec", "my-app/db", "--", "busybox", "sh", "-c", script];
    cluster.admin(&args).expect_success()
}

fn sh(cluster: &Cluster, script: &str) -> e2e::Output {
    let script = format!("set -o pipefail; {script}");
    cluster.exec("admin", &["bash", "-c", &script], None)
}

/// Saves the volume, changes it, and gets it back.
fn a_volume_comes_back(cluster: &Cluster) {
    in_container(
        cluster,
        "busybox mkdir -p /data/dir && echo first > /data/value && echo x > /data/dir/file && \
         busybox chown 1000:1000 /data/dir && busybox chmod 700 /data/dir",
    );
    sh(
        cluster,
        "orchester volumes backup my-app/db data -o /tmp/db.tar",
    )
    .expect_success();
    let listed = sh(cluster, "tar tvf /tmp/db.tar --numeric-owner").expect_success();
    assert!(listed.contains("drwx------ 1000/1000"), "{listed}");
    // It went on after the pause.
    in_container(
        cluster,
        "echo second > /data/value && busybox rm -r /data/dir && echo y > /data/new",
    );

    // An archive that breaks off changes nothing.
    let broken = "head -c 1000 /tmp/db.tar | orchester volumes restore my-app/db data --yes";
    let refused = sh(cluster, broken);
    assert!(!refused.success, "{}", refused.stdout);
    assert_eq!(in_container(cluster, "busybox cat /data/value"), "second\n");

    sh(
        cluster,
        "orchester volumes restore my-app/db data --yes < /tmp/db.tar",
    )
    .expect_success();
    eventually_within(PATIENCE, "the container has the old data", || {
        cluster
            .admin(&["logs", "my-app/db"])
            .stdout
            .contains("started with first hunter2")
    });
    let shown = in_container(
        cluster,
        "busybox ls /data; busybox stat -c '%u %a' /data/dir; busybox cat /data/dir/file",
    );
    assert!(!shown.contains("new"), "{shown}");
    assert!(shown.contains("1000 700\nx\n"), "{shown}");
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_cluster_and_its_volume_move_to_a_new_cluster() {
    let cluster = Cluster::start("backup", 2);
    cluster.init();
    cluster
        .exec(
            "admin",
            &["orchester", "secrets", "set", "my-app/password"],
            Some("hunter2"),
        )
        .expect_success();
    deploy(&cluster, &compose("mode: VolumeMode::Static"));
    a_volume_comes_back(&cluster);

    let passphrase = "export ORCHESTER_BACKUP_PASSPHRASE=correct-horse";
    sh(
        &cluster,
        &format!("{passphrase}; orchester cluster backup /tmp/cluster.age"),
    )
    .expect_success();
    let hidden = sh(&cluster, "grep -c hunter2 /tmp/cluster.age");
    assert_eq!(hidden.stdout.trim(), "0");

    // The other machine founds a cluster of its own.
    let new = "export ORCHESTER_CLUSTER_FILE=/tmp/other.toml";
    sh(&cluster, &format!("{new}; orchester init node2")).expect_success();
    let wrong = format!(
        "{new}; ORCHESTER_BACKUP_PASSPHRASE=wrong orchester cluster restore /tmp/cluster.age"
    );
    let refused = sh(&cluster, &wrong).expect_failure();
    assert!(refused.contains("passphrase"), "{refused}");
    let restore = format!("{new}; {passphrase}; orchester cluster restore /tmp/cluster.age");
    sh(&cluster, &restore).expect_success();
    // A second time, there is nothing to do.
    let again = sh(&cluster, &restore).expect_success();
    assert!(again.contains("Kept 2"), "{again}");

    eventually_within(PATIENCE, "the container runs there", || {
        sh(&cluster, &format!("{new}; orchester ps"))
            .stdout
            .contains("Running")
    });
    sh(
        &cluster,
        &format!("{new}; orchester volumes restore my-app/db data --yes -i /tmp/db.tar"),
    )
    .expect_success();
    eventually_within(PATIENCE, "it has the data and the secret", || {
        sh(&cluster, &format!("{new}; orchester logs my-app/db"))
            .stdout
            .contains("started with first hunter2")
    });
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_replicated_volume_comes_back_from_an_archive() {
    let cluster = Cluster::start("backup-dynamic", 3);
    cluster.init();
    cluster.join(2);
    cluster.join(3);
    cluster
        .exec(
            "admin",
            &["orchester", "secrets", "set", "my-app/password"],
            Some("hunter2"),
        )
        .expect_success();
    deploy(&cluster, &compose("mode: VolumeMode::Dynamic"));
    a_volume_comes_back(&cluster);
}
