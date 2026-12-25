//! End-to-end tests of sessions with containers: `orchester exec`, and logs
//! that are followed.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

/// Pulling and starting a container takes longer than a sync.
const PATIENCE: Duration = Duration::from_secs(90);

fn deploy(cluster: &Cluster, version: u32) {
    let compose = format!(
        r#"let web = container(#{{
            image: "registry:5000/orchester-test:1",
            command: ["busybox", "sh", "-c",
                "while true; do echo version $VERSION; busybox sleep 1; done"],
            env: #{{ VERSION: "{version}" }},
            replicas: 2,
            stop_seconds: 1,
        }});"#
    );
    let write = "mkdir -p /tmp/my-app && cat > /tmp/my-app/compose.rhai";
    cluster
        .exec("admin", &["sh", "-c", write], Some(&compose))
        .expect_success();
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();
}

fn running(name: &str) -> Cluster {
    let cluster = Cluster::start(name, 2);
    cluster.init();
    cluster.join(2);
    deploy(&cluster, 1);
    eventually_within(PATIENCE, "both replicas write", || {
        let logs = cluster.admin(&["logs", "my-app/web"]).stdout;
        logs.contains("web/0 | version 1") && logs.contains("web/1 | version 1")
    });
    cluster
}

fn exec(cluster: &Cluster, command: &[&str], input: Option<&str>) -> e2e::Output {
    let mut args = vec!["orchester", "exec", "my-app/web"];
    args.extend(command);
    cluster.exec("admin", &args, input)
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_command_runs_in_a_container_on_another_machine() {
    let cluster = running("exec");
    let busybox = |args: &[&'static str]| [&["--", "busybox"], args].concat();

    let env = exec(&cluster, &busybox(&["env"]), None).expect_success();
    assert!(env.contains("VERSION=1"), "{env}");

    // Its input, its two outputs and its exit status are those of the CLI.
    let command = busybox(&["sh", "-c", "busybox tr a-z A-Z; echo wrong >&2; exit 7"]);
    let ran = exec(&cluster, &command, Some("shout\n"));
    assert_eq!(ran.code, Some(7), "{}", ran.stderr);
    assert_eq!(ran.stdout, "SHOUT\n");
    assert!(ran.stderr.contains("wrong"), "{}", ran.stderr);

    // More than the pipes hold, in both directions at once.
    let echo = "set -o pipefail; head -c 3000000 /dev/urandom > /tmp/large && \
        orchester exec my-app/web -- busybox cat < /tmp/large | cmp - /tmp/large";
    cluster
        .exec("admin", &["bash", "-c", echo], None)
        .expect_success();

    // In a terminal, the container has one, too.
    let in_terminal = "stty rows 40 cols 111; exec orchester exec my-app/web -- busybox sh -c \
        'busybox tty; busybox stty size'";
    let script = ["script", "-qec", in_terminal, "/dev/null"];
    let shown = cluster.exec("admin", &script, None).expect_success();
    assert!(shown.contains("/dev/pts/"), "{shown}");
    assert!(shown.contains("40 111"), "{shown}");

    // What the admin leaves behind ends.
    let left = "timeout 5 orchester exec my-app/web --replica 0 -- busybox sleep 4321";
    cluster.exec("admin", &["sh", "-c", left], None);
    let still_runs = || {
        let processes = busybox(&["ps"]);
        exec(&cluster, &processes, None)
            .stdout
            .contains("sleep 4321")
    };
    eventually_within(PATIENCE, "the command is gone", || !still_runs());

    let refused = exec(&cluster, &["--", "/no/such/program"], None);
    assert!(!refused.success);
    assert!(
        refused.stderr.contains("/no/such/program"),
        "{}",
        refused.stderr
    );
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn followed_logs_go_on_after_an_update() {
    let cluster = running("follow");
    let follow = "timeout 45 orchester logs -f -n 1 my-app/web > /tmp/followed 2>&1 &";
    cluster
        .exec("admin", &["bash", "-c", follow], None)
        .expect_success();
    let followed = || {
        cluster
            .exec("admin", &["cat", "/tmp/followed"], None)
            .stdout
    };
    eventually_within(Duration::from_secs(15), "the logs go on", || {
        followed().matches("web/0 | version 1").count() > 4
    });

    deploy(&cluster, 2);

    eventually_within(
        Duration::from_secs(40),
        "both new replicas are followed",
        || {
            let followed = followed();
            followed.contains("web/0 | version 2") && followed.contains("web/1 | version 2")
        },
    );
}
