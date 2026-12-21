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
