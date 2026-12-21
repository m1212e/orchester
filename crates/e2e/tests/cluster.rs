//! End-to-end tests against a cluster in Docker containers. They are ignored
//! by default since they need the images and the binary `just e2e` builds.

use e2e::{Cluster, eventually, eventually_within, peer};
use std::time::Duration;

const REMOVED: &str = "This node was removed from the cluster";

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

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn init_starts_a_cluster_and_its_daemon() {
    let cluster = Cluster::start("init", 1);
    assert_eq!(cluster.cluster_id(1), None);

    let saved = cluster.admin(&["init", "node1"]).expect_success();

    let node1 = cluster.node_id(1);
    assert!(saved.contains(&format!("Saved node {node1} (node1, port 11204)")));
    assert!(cluster.cluster_id(1).is_some());
    assert!(cluster.cluster_file().contains(&node1));
    cluster.eventually_logs(1, "listening");
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn init_refuses_a_machine_that_is_already_a_node() {
    let cluster = Cluster::start("init-twice", 1);
    let node1 = cluster.init();
    let cluster_id = cluster.cluster_id(1);

    cluster.admin(&["init", "node1"]).expect_failure();

    assert_eq!(cluster.node_id(1), node1);
    assert_eq!(cluster.cluster_id(1), cluster_id);
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn discover_remembers_a_node_in_another_cluster_file() {
    let cluster = Cluster::start("discover", 1);
    let node1 = cluster.init();

    cluster
        .admin(&["discover", "node1", "--cluster-file", "/tmp/cluster.toml"])
        .expect_success();

    let file = cluster
        .exec("admin", &["cat", "/tmp/cluster.toml"], None)
        .expect_success();
    assert!(file.contains(&format!("node_id = \"{node1}\"")));
    assert!(file.contains("host = \"node1\""));
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_machine_joins_over_ssh() {
    let cluster = Cluster::start("join", 2);
    cluster.init();

    let node2 = cluster.join(2);

    assert_eq!(cluster.cluster_id(2), cluster.cluster_id(1));
    assert!(cluster.cluster_file().contains(&node2));
    cluster.eventually_lists(1, &node2);
    cluster.eventually_logs(2, "listening");
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_machine_joins_with_a_token_through_a_node_that_joined_itself() {
    let cluster = Cluster::start("join-token", 3);
    cluster.init();
    let node2 = cluster.join(2);
    cluster.eventually_logs(2, "listening");
    let node3 = cluster.node_id(3);

    let token = cluster
        .admin(&["token", "generate", "--node", &node3])
        .expect_success();
    cluster
        .node_with_stdin(
            3,
            &["join", "--token-file", "-", "--peer", &peer(&node2, 2)],
            &token,
        )
        .expect_success();

    assert_eq!(cluster.cluster_id(3), cluster.cluster_id(1));
    cluster.eventually_lists(2, &node3);
    cluster.eventually_logs(3, "listening");
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_join_token_only_works_for_the_node_it_was_signed_for() {
    let cluster = Cluster::start("join-other-node", 3);
    let node1 = cluster.init();
    let node2 = cluster.node_id(2);

    let token = cluster
        .admin(&["token", "generate", "--node", &node2])
        .expect_success();
    let refusal = cluster
        .node_with_stdin(
            3,
            &["join", "--token-file", "-", "--peer", &peer(&node1, 1)],
            &token,
        )
        .expect_failure();

    assert!(refusal.contains(&format!("The join token is for node {node2}")));
    assert_eq!(cluster.cluster_id(3), None);
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_join_token_signed_by_another_key_is_refused() {
    let cluster = Cluster::start("join-other-key", 2);
    let node1 = cluster.init();
    let node2 = cluster.node_id(2);
    let other_key = add_other_key(&cluster);

    let token = cluster
        .admin(&["token", "generate", "--node", &node2, "--pubkey", other_key])
        .expect_success();
    let refusal = cluster
        .node_with_stdin(
            2,
            &["join", "--token-file", "-", "--peer", &peer(&node1, 1)],
            &token,
        )
        .expect_failure();

    assert!(refusal.contains("The node refused to let us join"));
    assert_eq!(cluster.cluster_id(2), None);
    cluster.eventually_logs(1, &format!("refused join request node_id={node2}"));
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_removed_node_stops_and_the_other_nodes_drop_it() {
    let cluster = Cluster::start("remove", 3);
    cluster.init();
    cluster.join(2);
    let node3 = cluster.join(3);
    cluster.eventually_logs(3, "listening");

    let removed = cluster.admin(&["node", "remove", &node3]).expect_success();

    assert!(removed.contains(&format!("Removed node {node3} from the cluster")));
    assert!(!cluster.cluster_file().contains(&node3));
    for n in [1, 2] {
        cluster.eventually_drops(n, &node3);
    }
    cluster.eventually_logs(3, REMOVED);
    // The service manager starts the daemon again, which gives up at once.
    eventually("node3 refuses to start again", || {
        cluster.daemon_log(3).matches(REMOVED).count() >= 2
    });
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_removal_signed_by_another_key_is_refused() {
    let cluster = Cluster::start("remove-other-key", 2);
    cluster.init();
    let node2 = cluster.join(2);
    cluster.eventually_logs(2, "listening");
    let other_key = add_other_key(&cluster);

    let refusal = cluster
        .admin(&["node", "remove", &node2, "--pubkey", other_key])
        .expect_failure();

    assert!(refusal.contains("The node removal is not valid"));
    assert!(cluster.cluster_file().contains(&node2));
    assert!(!cluster.daemon_log(2).contains(REMOVED));
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_restarted_node_is_still_a_node_others_join_through() {
    let cluster = Cluster::start("restart", 3);
    cluster.init();
    let node2 = cluster.join(2);
    cluster.eventually_logs(2, "listening");

    cluster.restart(2);
    eventually("node2's daemon runs again", || {
        cluster.daemon_log(2).matches("listening").count() >= 2
    });
    assert_eq!(cluster.node_id(2), node2);

    cluster
        .admin(&["join", "node3", "--peer", &peer(&node2, 2)])
        .expect_success();
    cluster.eventually_logs(2, "node joined the cluster");
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_node_does_not_join_a_second_cluster() {
    let cluster = Cluster::start("join-twice", 2);
    let node1 = cluster.init();
    cluster.join(2);

    let refusal = cluster
        .admin(&["join", "node2", "--peer", &peer(&node1, 1)])
        .expect_failure();

    assert!(refusal.contains("node2 is already part of a cluster"));
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn nodes_lists_all_members() {
    let cluster = Cluster::start("nodes", 3);
    let node1 = cluster.init();
    let node2 = cluster.join(2);
    let node3 = cluster.join(3);

    eventually("the admin sees all three nodes", || {
        let listed = cluster.admin(&["nodes"]).expect_success();
        [&node1, &node2, &node3]
            .iter()
            .all(|id| listed.contains(id.as_str()))
    });
    eventually("node3 sees all three nodes", || {
        let listed = cluster.node(3, &["nodes", "--local"]).expect_success();
        [&node1, &node2, &node3]
            .iter()
            .all(|id| listed.contains(id.as_str()))
    });
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn nodes_says_when_the_daemon_is_not_running() {
    let cluster = Cluster::start("nodes-no-daemon", 1);

    let error = cluster.node(1, &["nodes", "--local"]).expect_failure();

    assert!(error.contains("The orchester daemon is not running on this machine"));
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn init_refuses_a_root_key_that_is_not_ed25519() {
    let cluster = Cluster::start("init-rsa", 1);
    let rsa = "/root/.ssh/rsa";
    cluster
        .exec(
            "admin",
            &[
                "ssh-keygen",
                "-q",
                "-t",
                "rsa",
                "-b",
                "2048",
                "-N",
                "",
                "-f",
                rsa,
            ],
            None,
        )
        .expect_success();

    let error = cluster
        .admin(&["init", "node1", "--pubkey", "/root/.ssh/rsa.pub"])
        .expect_failure();

    assert!(
        error.contains("Only Ed25519 keys (ssh-ed25519 or sk-ssh-ed25519) can be the root key"),
        "{error}"
    );
    assert_eq!(cluster.cluster_id(1), None);
}

/// The NAME and STATUS columns `orchester nodes --via node1` shows for the
/// node, or nothing while node1 does not answer or list it.
fn name_and_status(cluster: &Cluster, node_id: &str) -> Option<(String, String)> {
    let nodes = cluster.admin(&["nodes", "--via", "node1"]);
    if !nodes.success {
        return None;
    }
    let line = nodes
        .stdout
        .lines()
        .find(|line| line.starts_with(node_id))?;
    let mut columns = line.split_whitespace().skip(1);
    Some((columns.next()?.to_owned(), columns.next()?.to_owned()))
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn nodes_shows_a_stopped_node_as_dead() {
    let cluster = Cluster::start("nodes-dead", 3);
    let ids = [cluster.init(), cluster.join(2), cluster.join(3)];
    let shows = |n: usize, status: &str| {
        name_and_status(&cluster, &ids[n - 1]) == Some((format!("node{n}"), status.to_owned()))
    };
    eventually("node1 shows every node alive", || {
        (1..=3).all(|n| shows(n, "alive"))
    });

    cluster.stop(3);

    // Suspect after 6 s without a heartbeat, dead 16 s later.
    eventually_within(Duration::from_secs(60), "node1 shows node3 dead", || {
        shows(3, "dead")
    });
    assert!(shows(1, "alive") && shows(2, "alive"));
}
