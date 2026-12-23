//! End-to-end test of root key rotation: the admin's SSH agent holds the old
//! and the new root key.

use e2e::Cluster;

const OLD_PUB: &str = "/root/.ssh/id_ed25519.pub";

/// Adds a new key to the SSH agent on the admin's machine and returns the
/// path of its public key.
fn add_new_key(cluster: &Cluster) -> &'static str {
    let new = "/root/.ssh/new_root";
    for command in [
        &["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", new][..],
        &["ssh-add", "-q", new],
    ] {
        cluster.exec("admin", command, None).expect_success();
    }
    "/root/.ssh/new_root.pub"
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn after_root_rotation_only_the_new_key_signs() {
    let cluster = Cluster::start("rotation", 2);
    let node1 = cluster.init();
    let node2 = cluster.join(2);
    cluster.eventually_lists(1, &node2);
    let new = add_new_key(&cluster);

    let rotated = cluster
        .admin(&["root-key", "rotate", "--new-pubkey", new])
        .expect_success();
    assert!(rotated.contains("The root key is now SHA256:"), "{rotated}");
    assert!(rotated.contains("Reissue delegation tokens with keys add."));

    let refused = cluster
        .admin(&["node", "remove", &node2, "--pubkey", OLD_PUB])
        .expect_failure();
    assert!(
        refused.contains("not signed by the cluster's root key"),
        "{refused}"
    );

    cluster
        .exec(
            "admin",
            &[
                "sh",
                "-c",
                "mkdir -p /tmp/my-app && cat > /tmp/my-app/compose.rhai",
            ],
            Some("let web = container(#{ image: \"nginx:1\" });\n"),
        )
        .expect_success();
    let deployed = cluster
        .admin(&["deploy", "/tmp/my-app", "--pubkey", new])
        .expect_success();
    assert!(deployed.contains("Deployed my-app"), "{deployed}");

    let nodes = cluster.admin(&["nodes"]).expect_success();
    assert!(nodes.contains(&node1) && nodes.contains(&node2), "{nodes}");
    // Both nodes follow the new key.
    for n in [1, 2] {
        e2e::eventually(&format!("node{n} lists both nodes"), || {
            let listed = cluster.node(n, &["nodes", "--local"]);
            listed.success && listed.stdout.contains(&node1) && listed.stdout.contains(&node2)
        });
    }
}
