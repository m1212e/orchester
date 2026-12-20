use daemon::control;
use daemon::removal::{NodeRemoval, RemovalClaims};
use std::time::Duration;
use testkit::{TestCluster, eventually};

#[tokio::test(flavor = "multi_thread")]
async fn a_joined_node_runs() {
    let cluster = TestCluster::start(2).await.unwrap();

    for node in &cluster.nodes {
        let info = control::node_info(&node.socket()).await.unwrap();
        assert_eq!(info.cluster_id, Some(cluster.cluster_id));
        assert_eq!(info.node_id, node.info.node_id);
    }
    assert_ne!(cluster.nodes[0].info.node_id, cluster.nodes[1].info.node_id);
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_see_each_other() {
    let cluster = TestCluster::start(3).await.unwrap();

    for node in &cluster.nodes {
        eventually(|| async {
            control::nodes(&node.socket())
                .await
                .is_ok_and(|nodes| nodes.len() == 3)
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_node_stops() {
    let mut cluster = TestCluster::start(2).await.unwrap();
    let node1 = cluster.nodes.remove(0);
    let node2 = cluster.nodes.remove(0);
    // The control socket answers before a node finished joining.
    eventually(|| async {
        control::nodes(&node1.socket())
            .await
            .is_ok_and(|nodes| nodes.len() == 2)
    })
    .await;
    let removal = NodeRemoval::sign(
        &cluster.root_key,
        &RemovalClaims::new(cluster.cluster_id, node2.info.node_id),
    );

    control::remove_node(&node1.socket(), &removal)
        .await
        .unwrap();

    let error = tokio::time::timeout(Duration::from_secs(20), node2.stopped())
        .await
        .expect("the removed node stops")
        .unwrap_err();
    assert!(error.to_string().contains("removed from the cluster"));
    node1.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_stops_when_asked() {
    let cluster = TestCluster::start(1).await.unwrap();

    let node = cluster.nodes.into_iter().next().unwrap();

    node.stop().await.unwrap();
}
