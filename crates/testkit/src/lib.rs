//! A cluster of real daemons in one process, each with its own data
//! directory and on its own thread. For integration tests (`crates/*/tests/`)
//! across daemons that Docker is too slow or too coarse for; tests across
//! machines are in `crates/e2e`.
//!
//! Only use it from integration tests: a unit test inside `daemon` or `db`
//! that pulls it in gets a second copy of its own crate.

mod power;
mod runtime;

pub use power::{FakePower, FakeWaker, PowerCall};
pub use runtime::{Call, MockContainerRuntime};

use anyhow::Context;
use daemon::cluster_id::ClusterId;
use daemon::join::{JoinClaims, JoinToken, join_cluster};
use daemon::node_info::NodeInfo;
use daemon::signed::test_root_key;
use daemon::{control, node_identity};
use db::Db;
use iroh::{EndpointAddr, TransportAddr};
use orchester_config::AppConfig;
use std::future::Future;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::oneshot;

/// How long a daemon may take to start answering.
const START_TIMEOUT: Duration = Duration::from_secs(10);

pub struct TestCluster {
    pub root_key: ssh_key::PrivateKey,
    pub cluster_id: ClusterId,
    pub nodes: Vec<TestNode>,
}

pub struct TestNode {
    /// The node id and the port it really bound.
    pub info: NodeInfo,
    pub config: AppConfig,
    /// The container runtime the daemon runs containers with.
    pub runtime: MockContainerRuntime,
    _dir: tempfile::TempDir,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl TestCluster {
    /// Starts a cluster of `count` nodes (at least one): the first founds
    /// it, the others join through it.
    pub async fn start(count: usize) -> anyhow::Result<Self> {
        anyhow::ensure!(count > 0, "a cluster needs at least one node");
        let root_key = test_root_key();

        let dir = tempfile::tempdir()?;
        let config = node_config(&dir);
        let db = Db::open(&config)?;
        let node_id = node_identity::load_or_create(&db)?.public();
        let cluster_id = ClusterId::founded_by(node_id);
        db.enter_cluster(root_key.public_key(), cluster_id.as_bytes(), None)?;
        let first = TestNode::start(dir, config, db).await?;

        let mut cluster = Self {
            root_key,
            cluster_id,
            nodes: vec![first],
        };
        for _ in 1..count {
            cluster.add_node().await?;
        }
        Ok(cluster)
    }

    /// Starts another node and joins it to the cluster through the first.
    pub async fn add_node(&mut self) -> anyhow::Result<&TestNode> {
        let first = self.nodes.first().context("the cluster has no nodes")?;
        let peer = EndpointAddr::from_parts(
            first.info.node_id,
            [TransportAddr::Ip(
                (Ipv4Addr::LOCALHOST, first.info.iroh_port).into(),
            )],
        );

        let dir = tempfile::tempdir()?;
        let config = node_config(&dir);
        let db = Db::open(&config)?;
        let node_id = node_identity::load_or_create(&db)?.public();
        let token = JoinToken::sign(
            &self.root_key,
            &JoinClaims::new(self.cluster_id, node_id, Duration::from_secs(60)),
        );
        join_cluster(&db, &config, &token.into(), &[peer]).await?;

        self.nodes.push(TestNode::start(dir, config, db).await?);
        Ok(self.nodes.last().expect("a node was just added"))
    }
}

fn node_config(dir: &tempfile::TempDir) -> AppConfig {
    AppConfig {
        data_dir: dir.path().join("data").to_string_lossy().into_owned(),
        iroh_port: 0,
        n0_services: false,
        ..Default::default()
    }
}

impl TestNode {
    /// Runs the daemon of a database that is already part of a cluster, and
    /// waits until it answers on its control socket.
    async fn start(dir: tempfile::TempDir, config: AppConfig, db: Db) -> anyhow::Result<Self> {
        let (shutdown, stop) = oneshot::channel::<()>();
        // The daemon future is not `Send`, so it cannot be spawned on the
        // test's runtime: it gets a runtime and a thread of its own.
        let daemon_config = config.clone();
        let runtime = MockContainerRuntime::default();
        let daemon_runtime = runtime.clone();
        let task = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(daemon::run_until_with(
                    &db,
                    &daemon_config,
                    Arc::new(daemon_runtime),
                    async {
                        let _ = stop.await;
                    },
                ))
        });

        let socket = config.control_socket_path();
        let started = tokio::time::timeout(START_TIMEOUT, async {
            loop {
                if task.is_finished() {
                    return None;
                }
                if let Ok(info) = control::node_info(&socket).await {
                    return Some(info);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .ok()
        .flatten();

        let Some(info) = started else {
            // Either the daemon stopped with an error, or it never answered.
            drop(shutdown);
            let outcome = tokio::task::spawn_blocking(move || task.join()).await?;
            return match outcome {
                Ok(Err(e)) => Err(e.context("The daemon of the test node stopped")),
                _ => Err(anyhow::anyhow!("The daemon of the test node did not start")),
            };
        };

        Ok(Self {
            info,
            config,
            runtime,
            _dir: dir,
            shutdown: Some(shutdown),
            task,
        })
    }

    /// The control socket of this node's daemon.
    pub fn socket(&self) -> PathBuf {
        self.config.control_socket_path()
    }

    /// Stops the daemon and returns how it ended.
    pub async fn stop(mut self) -> anyhow::Result<()> {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.stopped().await
    }

    /// Waits for the daemon to stop on its own, for example because the
    /// node was removed, and returns how it ended.
    pub async fn stopped(self) -> anyhow::Result<()> {
        // Dropping the sender would stop the daemon, so it lives until the
        // daemon ended.
        let Self { task, shutdown, .. } = self;
        let outcome = tokio::task::spawn_blocking(move || task.join()).await?;
        drop(shutdown);
        outcome.map_err(|_| anyhow::anyhow!("The daemon of the test node panicked"))?
    }
}

/// Polls `check` every 100 ms until it holds. Panics after 10 seconds.
pub async fn eventually<F, Fut>(check: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !check().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the condition did not hold within 10 seconds"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
