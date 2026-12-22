use daemon::control;
use state::{Hlc, Operation, sign_with};
use std::collections::BTreeSet;
use testkit::{Call, TestCluster, eventually};
use types::{Container, ContainerId, ContainerSpec};

fn deploy(replicas: u32) -> Operation {
    Operation::Deploy {
        root: "my-app".parse().unwrap(),
        containers: vec![Container {
            space: "my-app".parse().unwrap(),
            name: "web".to_owned(),
            spec: ContainerSpec {
                image: "registry:5000/orchester-test:1".to_owned(),
                replicas,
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

/// The replicas of `my-app/web` a node's runtime was asked to create and
/// then start.
fn started(calls: &[Call]) -> BTreeSet<u32> {
    (0..4)
        .filter(|replica| {
            let id = ContainerId(format!("my-app/web/{replica}"));
            let created = calls
                .iter()
                .position(|call| matches!(call, Call::Create(created, _) if *created == id));
            let started = calls
                .iter()
                .rposition(|call| matches!(call, Call::Start(started) if *started == id));
            matches!((created, started), (Some(c), Some(s)) if c < s)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deployed_container_starts_on_two_nodes() {
    let cluster = TestCluster::start(3).await.unwrap();
    let operation = sign_with(&cluster.root_key, &deploy(2), Vec::new(), Hlc::now(None));
    // The control socket answers before the node opened the state document.
    let socket = cluster.nodes[0].socket();
    eventually(|| async { control::submit_operation(&socket, &operation).await.is_ok() }).await;

    eventually(|| async {
        let per_node: Vec<BTreeSet<u32>> = cluster
            .nodes
            .iter()
            .map(|node| started(&node.runtime.calls()))
            .collect();
        let hosting = per_node
            .iter()
            .filter(|replicas| !replicas.is_empty())
            .count();
        let replicas: BTreeSet<u32> = per_node.iter().flatten().copied().collect();
        hosting == 2
            && per_node.iter().all(|replicas| replicas.len() <= 1)
            && replicas == BTreeSet::from([0, 1])
    })
    .await;
}
