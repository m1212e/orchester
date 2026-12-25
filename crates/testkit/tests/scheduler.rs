use daemon::control;
use state::{Hlc, Operation, sign_with};
use std::collections::BTreeSet;
use testkit::{Call, TestCluster, eventually};
use types::{Container, ContainerId, ContainerSpec, ContainerStatus, HealthCheck, Restart};

fn deploy(replicas: u32) -> Operation {
    deploy_image("registry:5000/orchester-test:1", replicas, 1)
}

fn deploy_image(image: &str, replicas: u32, seq: u64) -> Operation {
    deploy_spec(
        ContainerSpec {
            replicas,
            ..ContainerSpec::new(image)
        },
        seq,
    )
}

fn deploy_spec(spec: ContainerSpec, seq: u64) -> Operation {
    Operation::Deploy {
        root: "my-app".parse().unwrap(),
        containers: vec![Container {
            space: "my-app".parse().unwrap(),
            name: "web".to_owned(),
            spec,
        }],
        seq,
    }
}

/// Signs `operation` and hands it to the cluster's first node.
async fn submit(cluster: &TestCluster, operation: &Operation) {
    let signed = sign_with(&cluster.root_key, operation, Vec::new(), Hlc::now(None));
    let socket = cluster.nodes[0].socket();
    // The control socket answers before the node opened the state document.
    eventually(|| async { control::submit_operation(&socket, &signed).await.is_ok() }).await;
}

fn replica(number: u32) -> ContainerId {
    ContainerId(format!("my-app/web/{number}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_version_that_does_not_work_replaces_only_the_first_replica() {
    let cluster = TestCluster::start(1).await.unwrap();
    let runtime = &cluster.nodes[0].runtime;
    let checked = |image: &str| ContainerSpec {
        replicas: 3,
        share_node: true,
        health_check: Some(HealthCheck {
            path: None,
            port: None,
            command: Some(vec!["works".to_owned()]),
            interval_seconds: 1,
            timeout_seconds: 1,
            retries: 1,
            start_seconds: 0,
            restart: true,
        }),
        ..ContainerSpec::new(image)
    };
    let images = || {
        (0..3)
            .map(|n| runtime.image_of(&replica(n)).unwrap_or_default())
            .collect::<Vec<_>>()
    };
    runtime.break_image("bad:1");

    submit(&cluster, &deploy_spec(checked("good:1"), 1)).await;
    eventually(|| async { images() == ["good:1"; 3] }).await;
    // One that has not passed its check yet would be replaced at once.
    let socket = cluster.nodes[0].socket();
    eventually(|| async {
        let entries = control::containers(&socket, None).await.unwrap_or_default();
        entries.len() == 3
            && entries
                .iter()
                .all(|entry| entry.status == Some(ContainerStatus::Running))
    })
    .await;
    submit(&cluster, &deploy_spec(checked("bad:1"), 2)).await;
    // It is started again, as it does not work.
    let starts = |runtime: &testkit::MockContainerRuntime| {
        let start = Call::Start(replica(0));
        runtime.calls().iter().filter(|c| **c == start).count()
    };
    eventually(|| async { starts(runtime) >= 4 }).await;
    assert_eq!(images(), ["bad:1", "good:1", "good:1"]);

    submit(&cluster, &deploy_spec(checked("good:2"), 3)).await;
    eventually(|| async { images() == ["good:2"; 3] }).await;
    let order: Vec<ContainerId> = runtime
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Create(id, spec) if spec.image == "good:2" => Some(id),
            _ => None,
        })
        .collect();
    assert_eq!(order, [replica(0), replica(1), replica(2)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_did_its_work_stays_ended() {
    let cluster = TestCluster::start(1).await.unwrap();
    let runtime = &cluster.nodes[0].runtime;
    let job = ContainerSpec {
        restart: Restart::OnFailure,
        ..ContainerSpec::new("job:1")
    };
    let starts = || {
        let start = Call::Start(replica(0));
        runtime.calls().iter().filter(|c| **c == start).count()
    };
    let looks = || runtime.calls().iter().filter(|c| **c == Call::List).count();
    let looked_again = async || {
        let before = looks();
        eventually(|| async { looks() >= before + 2 }).await;
    };
    submit(&cluster, &deploy_spec(job, 1)).await;
    eventually(|| async { starts() == 1 }).await;
    looked_again().await;

    runtime.exit(&replica(0), ContainerStatus::Failed);
    eventually(|| async { starts() == 2 }).await;
    looked_again().await;
    runtime.exit(&replica(0), ContainerStatus::Stopped);
    looked_again().await;
    looked_again().await;

    assert_eq!(starts(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn more_replicas_leave_the_others_running() {
    let cluster = TestCluster::start(1).await.unwrap();
    let runtime = &cluster.nodes[0].runtime;
    let sharing = |replicas| ContainerSpec {
        replicas,
        share_node: true,
        ..ContainerSpec::new("web:1")
    };
    submit(&cluster, &deploy_spec(sharing(1), 1)).await;
    let started = |n| runtime.calls().contains(&Call::Start(replica(n)));
    eventually(|| async { started(0) }).await;

    submit(&cluster, &deploy_spec(sharing(2), 2)).await;
    eventually(|| async { started(1) }).await;

    assert!(!runtime.calls().contains(&Call::Stop(replica(0))));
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
