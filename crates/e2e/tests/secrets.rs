//! End-to-end tests of secrets (D10): values are encrypted on the admin's
//! machine and never shown, logged or stored in the clear.

use e2e::{Cluster, Output};

const VALUE: &str = "hunter2";

/// A cluster of `nodes` nodes.
fn cluster(name: &str, nodes: usize) -> Cluster {
    let cluster = Cluster::start(name, nodes);
    cluster.init();
    for n in 2..=nodes {
        cluster.join(n);
    }
    cluster
}

/// `orchester secrets set <path>` on the admin's machine with `value` piped
/// to stdin.
fn set(cluster: &Cluster, path: &str, value: &str) -> Output {
    cluster.exec(
        "admin",
        &["orchester", "secrets", "set", path],
        Some(&format!("{value}\n")),
    )
}

/// The rows of `secrets list [scope]`, split into columns, without the
/// header.
fn listed(cluster: &Cluster, scope: Option<&str>) -> Vec<Vec<String>> {
    let mut args = vec!["secrets", "list"];
    args.extend(scope);
    let table = cluster.admin(&args).expect_success();
    assert!(table.starts_with("SECRET"), "{table}");
    assert!(!table.contains(VALUE), "{table}");
    table
        .lines()
        .skip(1)
        .map(|line| line.split_whitespace().map(str::to_owned).collect())
        .collect()
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn secrets_set_then_list_shows_it_without_the_value() {
    let cluster = cluster("secrets-set", 2);

    let output = set(&cluster, "my-app/db_password", VALUE);

    assert!(output.success, "{}", output.stderr);
    assert!(
        output.stdout.contains("Set secret my-app/db_password"),
        "{}",
        output.stdout
    );
    assert!(!output.stdout.contains(VALUE) && !output.stderr.contains(VALUE));
    assert_eq!(
        listed(&cluster, None),
        [["my-app/db_password".to_owned(), "1".to_owned()]]
    );
    assert_eq!(listed(&cluster, Some("my-app")).len(), 1);
    assert_eq!(listed(&cluster, Some("other")).len(), 0);
    // Every node holds the key, and none has the value in the clear: not in
    // its log, not in its data directory.
    for n in [1, 2] {
        cluster.eventually_logs(n, "holding the secrets key");
        assert!(!cluster.daemon_log(n).contains(VALUE), "node{n} logged it");
        cluster
            .exec(
                &format!("node{n}"),
                &["test", "-d", "/root/.local/share/orchester"],
                None,
            )
            .expect_success();
        let grep = cluster.exec(
            &format!("node{n}"),
            &["grep", "-rlaF", VALUE, "/root/.local/share/orchester"],
            None,
        );
        assert!(
            !grep.success && grep.stdout.is_empty(),
            "node{n} stores it in the clear: {}",
            grep.stdout
        );
    }
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn secrets_delete_removes_it() {
    let cluster = cluster("secrets-delete", 1);
    set(&cluster, "my-app/db_password", VALUE).expect_success();
    set(&cluster, "api_key", "other").expect_success();
    assert_eq!(listed(&cluster, None).len(), 2);

    let deleted = cluster
        .admin(&["secrets", "delete", "my-app/db_password"])
        .expect_success();

    assert!(
        deleted.contains("Deleted secret my-app/db_password"),
        "{deleted}"
    );
    assert_eq!(
        listed(&cluster, None),
        [["api_key".to_owned(), "1".to_owned()]]
    );
    let again = cluster
        .admin(&["secrets", "delete", "my-app/db_password"])
        .expect_failure();
    assert!(
        again.contains("No secret named my-app/db_password"),
        "{again}"
    );
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn removing_a_node_with_rotation_starts_a_new_generation() {
    let cluster = cluster("secrets-rotate", 3);
    set(&cluster, "my-app/old", VALUE).expect_success();
    assert_eq!(
        listed(&cluster, None),
        [["my-app/old".to_owned(), "1".to_owned()]]
    );
    let removed = cluster.node_id(3);

    let output = cluster
        .admin(&["node", "remove", &removed, "--rotate-secrets-key"])
        .expect_success();

    assert!(
        output.contains(&format!("Removed node {removed}")),
        "{output}"
    );
    assert!(
        output.contains(
            "These secrets are still readable by the removed node until you set them again: my-app/old"
        ),
        "{output}"
    );
    set(&cluster, "my-app/new", "fresh").expect_success();
    assert_eq!(
        listed(&cluster, None),
        [
            ["my-app/new".to_owned(), "2".to_owned()],
            ["my-app/old".to_owned(), "1".to_owned()]
        ]
    );
    // The remaining nodes hold the new generation.
    for n in [1, 2] {
        cluster.eventually_logs(n, "holding the secrets key generation=2");
    }
}

const IMAGE: &str = "registry:5000/orchester-test:1";

/// Pulling and starting a container takes longer than a sync.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(120);

/// Writes `compose` to `path` on the admin's machine.
fn write(cluster: &Cluster, path: &str, compose: &str) {
    cluster
        .exec(
            "admin",
            &[
                "sh",
                "-c",
                &format!("mkdir -p \"$(dirname {path})\" && cat > {path}"),
            ],
            Some(compose),
        )
        .expect_success();
}

/// The rows of `orchester ps` for `container`, split into columns.
fn ps_rows(cluster: &Cluster, container: &str) -> Vec<String> {
    let listed = cluster.admin(&["ps"]);
    if !listed.success {
        return Vec::new();
    }
    listed
        .stdout
        .lines()
        .filter(|line| line.split_whitespace().next() == Some(container))
        .map(str::to_owned)
        .collect()
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_container_gets_its_secret_in_its_environment() {
    let cluster = cluster("secrets-env", 2);
    set(&cluster, "my-app/greeting", "hello").expect_success();
    write(
        &cluster,
        "/tmp/my-app/compose.rhai",
        &format!(
            r#"let web = container(#{{ image: "{IMAGE}", env: #{{ GREETING: secret("greeting") }}, command: ["busybox", "sh", "-c", "echo $GREETING; exec busybox httpd -f -p 8080"] }});
"#
        ),
    );

    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();

    e2e::eventually_within(PATIENCE, "ps shows my-app/web running", || {
        ps_rows(&cluster, "my-app/web")
            .iter()
            .any(|row| row.contains("Running"))
    });
    e2e::eventually_within(PATIENCE, "logs show `hello`", || {
        let logs = cluster.admin(&["logs", "my-app/web"]);
        logs.success && logs.stdout.lines().any(|line| line == "hello")
    });
    // The value is only in the container: not in a daemon's log.
    for n in [1, 2] {
        assert!(
            !cluster.daemon_log(n).contains("hello"),
            "node{n} logged it"
        );
    }
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_container_cannot_read_a_sibling_spaces_secret() {
    let cluster = cluster("secrets-sibling", 1);
    set(&cluster, "my-app/workers/key", VALUE).expect_success();
    write(
        &cluster,
        "/tmp/my-app/api/compose.rhai",
        &format!(
            r#"let api = container(#{{ image: "{IMAGE}", env: #{{ KEY: secret("my-app/workers/key") }} }});
"#
        ),
    );

    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();

    let mut rows = Vec::new();
    e2e::eventually_within(PATIENCE, "ps shows my-app/api/api failed", || {
        rows = ps_rows(&cluster, "my-app/api/api");
        rows.iter().any(|row| row.contains("is not visible"))
    });
    let row = &rows[0];
    assert!(row.contains("Failed"), "{row}");
    assert!(
        row.contains("secret my-app/workers/key is not visible from my-app/api"),
        "{row}"
    );
    assert!(!row.contains(VALUE), "{row}");
}
