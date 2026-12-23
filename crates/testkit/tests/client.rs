//! Requests over `orchester/client/0` to in-process daemons (D0.2).

use daemon::client::{IrohClient, Session};
use iroh::{EndpointAddr, TransportAddr};
use std::net::Ipv4Addr;
use testkit::{TestCluster, eventually};
use types::{ControlRequest, ControlResponse};

#[tokio::test]
async fn client_over_iroh_lists_nodes() {
    let cluster = TestCluster::start(2).await.unwrap();
    let node = &cluster.nodes[0];
    let addr = EndpointAddr::from_parts(
        node.info.node_id,
        [TransportAddr::Ip(
            (Ipv4Addr::LOCALHOST, node.info.iroh_port).into(),
        )],
    );

    let client = IrohClient::connect(&node.config, addr, cluster.cluster_id, |claims| {
        Ok(Session::sign(&cluster.root_key, Vec::new(), claims))
    })
    .await
    .unwrap();
    // The second node registers itself shortly after it started.
    eventually(|| async {
        match client.request(&ControlRequest::Nodes).await.unwrap() {
            ControlResponse::Nodes { nodes } => nodes.len() == 2,
            answer => panic!("unexpected answer {answer:?}"),
        }
    })
    .await;
    client.close().await;
}
