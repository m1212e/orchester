use daemon::control;
use daemon::rotation::{RootRotation, RootRotationClaims};
use daemon::signed::{Signed, test_root_key};
use state::{Hlc, OpHash, Operation, sign_with};
use testkit::{TestCluster, eventually};
use types::{Container, ContainerSpec, OperationStatus};

fn deploy(root: &str) -> Operation {
    Operation::Deploy {
        root: root.parse().unwrap(),
        containers: vec![Container {
            space: root.parse().unwrap(),
            name: "web".to_owned(),
            spec: ContainerSpec {
                image: "nginx".to_owned(),
                replicas: 1,
                volumes: Vec::new(),
                env: Default::default(),
                ports: Vec::new(),
                resources: None,
                pin: None,
                proxy: None,
                backend: None,
                command: None,
                power: None,
                egress: Default::default(),
            },
        }],
        seq: 1,
    }
}

/// Waits until every node reports the operation's outcome as `expected`.
async fn everywhere(cluster: &TestCluster, hash: OpHash, expected: OperationStatus) {
    for node in &cluster.nodes {
        eventually(|| async {
            control::operation_status(&node.socket(), hash)
                .await
                .is_ok_and(|status| status == expected)
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rotate_root_key_keeps_the_cluster_running() {
    let cluster = TestCluster::start(2).await.unwrap();
    let socket = cluster.nodes[0].socket();
    let first = sign_with(
        &cluster.root_key,
        &deploy("first"),
        Vec::new(),
        Hlc::now(None),
    );
    // The control socket answers before the node opened the state document.
    eventually(|| async { control::submit_operation(&socket, &first).await.is_ok() }).await;
    everywhere(&cluster, first.hash(), OperationStatus::Applied).await;

    let new_key = test_root_key();
    let claims = RootRotationClaims {
        cluster_id: cluster.cluster_id,
        sequence: 1,
        new_key: new_key.public_key().to_openssh().unwrap(),
        members: cluster
            .nodes
            .iter()
            .map(|node| *node.info.node_id.as_bytes())
            .collect(),
        keep: vec![first.hash().0],
    };
    let rotation = RootRotation {
        by_old: Signed::sign(&cluster.root_key, &claims),
        by_new: Signed::sign(&new_key, &claims),
    };
    assert_eq!(control::rotate_root(&socket, &rotation).await.unwrap(), 1);

    let by_old = sign_with(
        &cluster.root_key,
        &deploy("old"),
        Vec::new(),
        Hlc::now(None),
    );
    let by_new = sign_with(&new_key, &deploy("new"), Vec::new(), Hlc::now(None));
    // The second node learns of the rotation by sync: submit there.
    let second = cluster.nodes[1].socket();
    control::submit_operation(&second, &by_old).await.unwrap();
    control::submit_operation(&second, &by_new).await.unwrap();

    everywhere(&cluster, first.hash(), OperationStatus::Applied).await;
    everywhere(
        &cluster,
        by_old.hash(),
        OperationStatus::Invalid {
            reason: "signed with a retired root key".to_owned(),
        },
    )
    .await;
    everywhere(&cluster, by_new.hash(), OperationStatus::Applied).await;
    for node in &cluster.nodes {
        let nodes = control::nodes(&node.socket()).await.unwrap();
        assert_eq!(nodes.len(), 2, "both nodes stay members");
    }
}
