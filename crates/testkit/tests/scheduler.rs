use daemon::control;
use state::{Hlc, Operation, sign_with};
use std::collections::BTreeSet;
use testkit::{Call, TestCluster, eventually};
use types::{Container, ContainerId, ContainerSpec, ContainerStatus};

fn deploy(replicas: u32) -> Operation {
    deploy_image("registry:5000/orchester-test:1", replicas, 1)
}

fn deploy_image(image: &str, replicas: u32, seq: u64) -> Operation {
    Operation::Deploy {
        root: "my-app".parse().unwrap(),
        containers: vec![Container {
            space: "my-app".parse().unwrap(),
            name: "web".to_owned(),
            spec: ContainerSpec {
                image: image.to_owned(),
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
        seq,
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

#[tokio::test(flavor = "multi_thread")]
async fn an_exited_container_is_started_again() {
    let cluster = TestCluster::start(1).await.unwrap();
    let runtime = &cluster.nodes[0].runtime;
    let operation = sign_with(&cluster.root_key, &deploy(1), Vec::new(), Hlc::now(None));
    let socket = cluster.nodes[0].socket();
    eventually(|| async { control::submit_operation(&socket, &operation).await.is_ok() }).await;
    let id = ContainerId("my-app/web/0".to_owned());
    let running = || {
        runtime
            .containers()
            .iter()
            .any(|c| c.id == id && c.status == ContainerStatus::Running)
    };
    eventually(|| async { running() }).await;
    // It is known to run once the node looked at it after its start.
    let looks = runtime.calls().iter().filter(|c| **c == Call::List).count();
    eventually(|| async { runtime.calls().iter().filter(|c| **c == Call::List).count() > looks })
        .await;

    runtime.exit(&id, ContainerStatus::Failed);
    eventually(|| async { running() }).await;

    let calls = runtime.calls();
    let count = |wanted: &dyn Fn(&Call) -> bool| calls.iter().filter(|c| wanted(c)).count();
    assert_eq!(count(&|c| *c == Call::Start(id.clone())), 2);
    assert_eq!(
        count(&|c| matches!(c, Call::Create(..) | Call::PullImage(_))),
        2,
        "it keeps its files and needs no registry: one pull, one create"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_whose_image_is_missing_leaves_the_old_container_running() {
    let cluster = TestCluster::start(1).await.unwrap();
    let runtime = &cluster.nodes[0].runtime;
    let socket = cluster.nodes[0].socket();
    let submit = |operation: Operation| {
        let signed = sign_with(&cluster.root_key, &operation, Vec::new(), Hlc::now(None));
        let socket = socket.clone();
        async move {
            eventually(|| async { control::submit_operation(&socket, &signed).await.is_ok() })
                .await;
        }
    };
    let id = ContainerId("my-app/web/0".to_owned());
    submit(deploy(1)).await;
    eventually(|| async { runtime.calls().contains(&Call::Start(id.clone())) }).await;

    runtime.refuse_image("typo:1");
    submit(deploy_image("typo:1", 1, 2)).await;
    let pull = Call::PullImage("typo:1".to_owned());
    eventually(|| async { runtime.calls().contains(&pull) }).await;
    submit(deploy_image("fixed:1", 1, 3)).await;
    eventually(|| async {
        runtime
            .calls()
            .iter()
            .filter(|c| **c == Call::Start(id.clone()))
            .count()
            == 2
    })
    .await;

    let calls = runtime.calls();
    let position = |wanted: &Call| calls.iter().position(|call| call == wanted);
    let stopped = position(&Call::Stop(id.clone())).expect("the update replaced it");
    assert!(position(&pull) < Some(stopped));
    assert!(
        position(&Call::PullImage("fixed:1".to_owned())) < Some(stopped),
        "it ran until the image of the next version was there"
    );
}
