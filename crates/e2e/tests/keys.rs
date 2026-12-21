//! End-to-end tests of delegated keys: tokens minted by the root key in the
//! admin's SSH agent, used by another key in the same agent.

use e2e::Cluster;

/// Adds a second key to the SSH agent on the admin's machine, which is not
/// the root key of any cluster, and returns the path of its public key.
fn add_other_key(cluster: &Cluster) -> &'static str {
    let other = "/root/.ssh/other";
    for command in [
        &["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", other][..],
        &["ssh-add", "-q", other],
    ] {
        cluster.exec("admin", command, None).expect_success();
    }
    "/root/.ssh/other.pub"
}

/// Writes `/tmp/<name>/compose.rhai` on the admin's machine.
fn write_app(cluster: &Cluster, name: &str) {
    cluster
        .exec(
            "admin",
            &[
                "sh",
                "-c",
                &format!("mkdir -p /tmp/{name} && cat > /tmp/{name}/compose.rhai"),
            ],
            Some("let web = container(#{ image: \"nginx:1\" });\n"),
        )
        .expect_success();
}

const TOKEN: &str = "/root/ci.biscuit";

/// `keys add ci` for the other key with the given rights and spaces.
fn add_ci_key(cluster: &Cluster, other: &str, allow: &str, space: &str) -> String {
    cluster
        .admin(&[
            "keys", "add", "ci", "--pubkey", other, "--allow", allow, "--space", space, "--out",
            TOKEN,
        ])
        .expect_success()
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_delegated_key_deploys_within_its_space_only() {
    let cluster = Cluster::start("keys-deploy", 1);
    cluster.init();
    let other = add_other_key(&cluster);

    let added = add_ci_key(&cluster, other, "deploy", "my-app");
    assert!(
        added.contains(&format!("Added key ci; its token is in {TOKEN}")),
        "{added}"
    );

    write_app(&cluster, "my-app");
    write_app(&cluster, "other");
    let deployed = cluster
        .admin(&["deploy", "/tmp/my-app", "--pubkey", other, "--token", TOKEN])
        .expect_success();
    assert!(deployed.contains("Deployed my-app"), "{deployed}");

    let refused = cluster
        .admin(&["deploy", "/tmp/other", "--pubkey", other, "--token", TOKEN])
        .expect_failure();
    assert!(refused.contains("does not allow"), "{refused}");
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn keys_list_shows_an_added_key() {
    let cluster = Cluster::start("keys-list", 2);
    cluster.init();
    cluster.join(2);
    let other = add_other_key(&cluster);
    add_ci_key(&cluster, other, "deploy,pin", "my-app");

    for node in ["node1", "node2"] {
        e2e::eventually(&format!("{node} lists the key ci"), || {
            let listed = cluster.admin(&["keys", "list", "--via", node]);
            listed.success
                && listed.stdout.lines().any(|line| {
                    line.split_whitespace().collect::<Vec<_>>()
                        == ["ci", "deploy,pin", "my-app", "never", "no"]
                })
        });
    }
    let listed = cluster.admin(&["keys", "list"]).expect_success();
    assert!(listed.starts_with("NAME"), "{listed}");
}

/// The root key's public key on the admin's machine.
const ROOT_PUB: &str = "/root/.ssh/id_ed25519.pub";

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_revoked_key_can_no_longer_deploy() {
    let cluster = Cluster::start("keys-revoke", 1);
    cluster.init();
    let other = add_other_key(&cluster);
    add_ci_key(&cluster, other, "deploy", "my-app");
    write_app(&cluster, "my-app");
    let deploy = ["deploy", "/tmp/my-app", "--pubkey", other, "--token", TOKEN];
    cluster.admin(&deploy).expect_success();

    let revoked = cluster
        .admin(&["keys", "revoke", "ci", "--pubkey", ROOT_PUB])
        .expect_success();
    assert!(
        revoked.contains("Revoked key ci; 1 operation(s) it signed stay valid"),
        "{revoked}"
    );

    let refused = cluster.admin(&deploy).expect_failure();
    assert!(refused.contains("signed with a revoked key"), "{refused}");
    let listed = cluster.admin(&["deployments"]).expect_success();
    assert!(listed.contains("my-app"), "{listed}");
    let keys = cluster.admin(&["keys", "list"]).expect_success();
    assert!(
        keys.lines()
            .any(|line| line.starts_with("ci ") && line.trim_end().ends_with("yes")),
        "{keys}"
    );
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_delegated_key_joins_and_removes_a_node() {
    let cluster = Cluster::start("keys-join", 2);
    cluster.init();
    let other = add_other_key(&cluster);
    let ops = "/root/ops.biscuit";
    cluster
        .admin(&[
            "keys",
            "add",
            "ops",
            "--pubkey",
            other,
            "--allow",
            "join,remove-node",
            "--space",
            "*",
            "--out",
            ops,
        ])
        .expect_success();

    cluster
        .admin(&["join", "node2", "--pubkey", other, "--token", ops])
        .expect_success();
    let node2 = cluster.node_id(2);
    cluster.eventually_logs(2, "listening");
    e2e::eventually("node1 lists node2", || {
        cluster
            .admin(&["nodes", "--via", "node1"])
            .stdout
            .contains(&node2)
    });

    let removed = cluster
        .admin(&["node", "remove", &node2, "--pubkey", other, "--token", ops])
        .expect_success();
    assert!(
        removed.contains(&format!("Removed node {node2} from the cluster")),
        "{removed}"
    );
    cluster.eventually_drops(1, &node2);
    cluster.eventually_logs(2, "This node was removed from the cluster");
}
