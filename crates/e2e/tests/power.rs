//! End-to-end tests of power management (D14). e2e containers cannot
//! suspend: the nodes run with `ORCHESTER_FAKE_POWER` (compose.yaml), whose
//! fake writes `suspended`/`woken` markers and wakes on a magic packet.

use e2e::Cluster;

/// A cluster of `nodes` nodes.
fn cluster(name: &str, nodes: usize) -> Cluster {
    let cluster = Cluster::start(name, nodes);
    cluster.init();
    for n in 2..=nodes {
        cluster.join(n);
    }
    cluster
}

/// Writes `content` to `path` on the admin's machine.
fn write_admin_file(cluster: &Cluster, path: &str, content: &str) {
    cluster
        .exec(
            "admin",
            &["sh", "-c", &format!("cat > {path}")],
            Some(content),
        )
        .expect_success();
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn cluster_apply_records_the_config() {
    let cluster = cluster("power-apply", 2);
    let node2 = cluster.node_id(2);
    let prefix = &node2[..12];
    write_admin_file(
        &cluster,
        "/tmp/cluster.rhai",
        &format!(
            r#"
            let first = node(#{{
                name: "node1",
                power: power(#{{ enabled: true, idle_timeout: "10s" }}),
            }});
            let second = node(#{{
                id: "{prefix}",
                power: power(#{{ mode: PowerMode::Hibernate }}),
            }});
            "#
        ),
    );

    let applied = cluster
        .admin(&["cluster", "apply", "/tmp/cluster.rhai"])
        .expect_success();
    assert!(applied.contains("Applied the cluster config"), "{applied}");

    let expected =
        format!("node1  power on  idle 10s  suspend\n{prefix}  power off  idle 30m  hibernate\n");
    assert_eq!(
        cluster.admin(&["cluster", "show"]).expect_success(),
        expected
    );
    assert_eq!(
        cluster
            .admin(&["cluster", "show", "--iroh"])
            .expect_success(),
        expected
    );
    e2e::eventually("node2 shows the applied config", || {
        let shown = cluster.node(2, &["cluster", "show", "--local"]);
        shown.success && shown.stdout == expected
    });

    // node1's section enables power, but its NIC cannot wake it.
    cluster.eventually_logs(1, "Wake-on-LAN is not armed");
    assert!(!cluster.daemon_log(2).contains("Wake-on-LAN is not armed"));

    // A wake hook runs a command: only the node's own config.toml sets it.
    write_admin_file(
        &cluster,
        "/tmp/hook.rhai",
        "let n = node(#{ name: \"node1\", power: power(#{ enabled: true, wake_hook: \"reboot\" }) });\n",
    );
    let refused = cluster
        .admin(&["cluster", "apply", "/tmp/hook.rhai"])
        .expect_failure();
    assert!(refused.contains("wake_hook"), "{refused}");
    assert_eq!(
        cluster.admin(&["cluster", "show"]).expect_success(),
        expected
    );
}
