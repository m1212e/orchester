use daemon::control;
use state::{Hlc, Operation, sign_with};
use testkit::{TestCluster, eventually};
use types::{Container, ContainerSpec};

fn deploy() -> Operation {
    Operation::Deploy {
        root: "my-app".parse().unwrap(),
        containers: vec![Container {
            space: "my-app".parse().unwrap(),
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

#[tokio::test(flavor = "multi_thread")]
async fn an_operation_submitted_to_one_node_is_applied_on_all() {
    let cluster = TestCluster::start(3).await.unwrap();
    let operation = sign_with(&cluster.root_key, &deploy(), Vec::new(), Hlc::now(None));

    // The control socket answers before the node opened the state document.
    let socket = cluster.nodes[0].socket();
    eventually(|| async { control::submit_operation(&socket, &operation).await.is_ok() }).await;

    for node in &cluster.nodes {
        eventually(|| async {
            control::deployments(&node.socket())
                .await
                .is_ok_and(|deployments| {
                    deployments.len() == 1 && deployments[0].root.as_str() == "my-app"
                })
        })
        .await;
    }
}
