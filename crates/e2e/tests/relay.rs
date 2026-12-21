//! End-to-end tests of member relays (D2.5): nodes behind NAT reach each
//! other through the relay of a member that is reachable from outside,
//! without number 0's services (`ORCHESTER_N0_SERVICES=false`).

use e2e::{Cluster, eventually};

/// Whether the daemon on the machine `nodeN` has the node as a gossip
/// neighbour: a connection between the two, direct or relayed.
fn has_neighbour(cluster: &Cluster, n: usize, node_id: &str) -> bool {
    cluster
        .daemon_log(n)
        .lines()
        .any(|line| line.contains("gossip neighbour up") && line.contains(node_id))
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn two_nodes_behind_nat_connect_through_a_member_relay() {
    let cluster = Cluster::start_behind_nat("relay");
    let node1 = cluster.init();
    cluster.eventually_logs(1, "running a relay for the members");
    let node2 = cluster.join(2);
    let node3 = cluster.join(3);

    // The NAT is real: node2 cannot open a connection to node3's address.
    cluster
        .exec(
            "node2",
            &["timeout", "3", "bash", "-c", "</dev/tcp/10.30.0.13/22"],
            None,
        )
        .expect_failure();

    for (n, other) in [(2, &node3), (3, &node2)] {
        cluster.eventually_lists(n, other);
        cluster.eventually_lists(n, &node1);
    }
    eventually("node2 and node3 are connected", || {
        has_neighbour(&cluster, 2, &node3) && has_neighbour(&cluster, 3, &node2)
    });
    // Both use node1's relay, which serves members only.
    let relay_url = "https://10.10.0.11:11204";
    for n in [2, 3] {
        cluster.eventually_logs(n, relay_url);
    }
}
