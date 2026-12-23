//! A machine that enrols at an in-process daemon (D19.3).

use daemon::enroll::{EnrolClaims, EnrolRequest, EnrolResponse, request_enrol};
use daemon::join::{AnyJoinToken, JoinClaims, JoinToken, join_cluster};
use daemon::signed::{Signed, Statement};
use daemon::{control, node_identity};
use db::Db;
use iroh::{EndpointAddr, SecretKey, TransportAddr};
use orchester_config::AppConfig;
use std::net::Ipv4Addr;
use std::time::Duration;
use testkit::TestCluster;

#[tokio::test]
async fn an_admitted_node_gets_its_token_and_joins() {
    let cluster = TestCluster::start(1).await.unwrap();
    let member = &cluster.nodes[0];
    let peer = EndpointAddr::from_parts(
        member.info.node_id,
        [TransportAddr::Ip(
            (Ipv4Addr::LOCALHOST, member.info.iroh_port).into(),
        )],
    );

    // The machine: its own node key, and the claims its image was written with.
    let dir = tempfile::tempdir().unwrap();
    let config = AppConfig {
        data_dir: dir.path().join("data").to_string_lossy().into_owned(),
        iroh_port: 0,
        n0_services: false,
        ..Default::default()
    };
    let db = Db::open(&config).unwrap();
    let node_key = node_identity::load_or_create(&db).unwrap();
    let node_id = node_key.public();
    let enrol = SecretKey::generate();
    let claims = EnrolClaims::new(
        cluster.cluster_id,
        enrol.public(),
        "web1",
        Duration::from_secs(60),
    );
    let statement = Statement::Root(Signed::sign(&cluster.root_key, &claims));
    let request = EnrolRequest::new(&statement, &enrol, cluster.cluster_id, node_id).unwrap();
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(node_key)
        .relay_mode(iroh::RelayMode::Disabled)
        .bind()
        .await
        .unwrap();

    let answer = request_enrol(&endpoint, peer.clone(), &request).await;
    assert_eq!(answer.unwrap(), EnrolResponse::Waiting);
    let pending = control::pending_nodes(&member.socket()).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].node_id, *node_id.as_bytes());

    // The admin's machine signs an ordinary join token.
    let claims = JoinClaims::new(cluster.cluster_id, node_id, Duration::from_secs(60));
    let token = JoinToken::sign(&cluster.root_key, &claims)
        .encode()
        .unwrap();
    let admitted = control::admit_node(&member.socket(), token).await.unwrap();
    assert_eq!(admitted, node_id);

    let answer = request_enrol(&endpoint, peer.clone(), &request).await;
    let EnrolResponse::Approved { token } = answer.unwrap() else {
        panic!("the machine was approved");
    };
    endpoint.close().await;
    let token = AnyJoinToken::decode(&token).unwrap();
    join_cluster(&db, &config, &token, &[peer]).await.unwrap();

    assert_eq!(
        db.cluster_id().get().unwrap().as_ref(),
        Some(cluster.cluster_id.as_bytes())
    );
    let pending = control::pending_nodes(&member.socket()).await.unwrap();
    assert!(pending.is_empty());
}
