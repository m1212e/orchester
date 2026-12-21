//! End-to-end tests of management without SSH (D0): a CI runner that holds
//! a delegated key file, its token and the cluster file, and reaches the
//! nodes over iroh.

use e2e::Cluster;

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_ci_client_deploys_over_iroh_with_a_key_file() {
    let cluster = Cluster::start("client-ci", 1);
    cluster.init();

    // The CI key is a file, never in an agent.
    cluster
        .exec(
            "admin",
            &[
                "sh",
                "-c",
                "mkdir -p /tmp/ci && ssh-keygen -q -t ed25519 -N '' -C ci -f /tmp/ci/ci_key",
            ],
            None,
        )
        .expect_success();
    cluster
        .admin(&[
            "keys",
            "add",
            "ci",
            "--pubkey",
            "/tmp/ci/ci_key.pub",
            "--allow",
            "deploy",
            "--space",
            "my-app",
            "--out",
            "/tmp/ci/ci.biscuit",
        ])
        .expect_success();
    cluster
        .exec(
            "admin",
            &[
                "sh",
                "-c",
                "cp /root/.orchester/cluster.toml /tmp/ci/cluster.toml \
                 && mkdir -p /tmp/my-app && cat > /tmp/my-app/compose.rhai",
            ],
            Some("let web = container(#{ image: \"nginx:1\" });\n"),
        )
        .expect_success();

    // No SSH, and no agent.
    let deployed = cluster
        .exec(
            "admin",
            &[
                "sh",
                "-c",
                "cd /tmp/ci && env -u SSH_AUTH_SOCK ORCHESTER_SSH=/bin/false \
                 orchester deploy /tmp/my-app --iroh --identity ci_key --token ci.biscuit \
                 --cluster-file cluster.toml",
            ],
            None,
        )
        .expect_success();
    assert!(deployed.contains("Deployed my-app"), "{deployed}");

    let listed = cluster
        .admin(&["deployments", "--via", "node1"])
        .expect_success();
    assert!(listed.contains("my-app"), "{listed}");
}
