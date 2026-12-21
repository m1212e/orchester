use daemon::cluster_id::ClusterId;
use daemon::node_info::NodeInfo;
use daemon::{control, node_identity};
use db::Db;
use orchester_config::AppConfig;
use std::time::Duration;

const ATTEMPTS: u32 = 10;
const RETRY_DELAY: Duration = Duration::from_millis(200);

pub async fn handle(config: &AppConfig) -> anyhow::Result<()> {
    print!("{}", node_info(config).await?.render());
    Ok(())
}

/// Finds this node's id: from the running daemon, or from the database if
/// no daemon holds it. A machine that is not in a cluster yet gets its node
/// key here, so a join token can be bound to it.
async fn node_info(config: &AppConfig) -> anyhow::Result<NodeInfo> {
    // A daemon that is just starting already holds the database but does
    // not listen yet, so try both a few times.
    let socket_path = config.control_socket_path();
    let mut db_error = None;
    for _ in 0..ATTEMPTS {
        if let Ok(info) = control::node_info(&socket_path).await {
            return Ok(info);
        }

        match Db::open(config) {
            Ok(db) => {
                return Ok(NodeInfo {
                    node_id: node_identity::load_or_create(&db)?.public(),
                    iroh_port: config.iroh_port,
                    cluster_id: ClusterId::load(&db)?,
                });
            }
            Err(e) => db_error = Some(e),
        }

        tokio::time::sleep(RETRY_DELAY).await;
    }

    Err(db_error
        .expect("at least one attempt was made")
        .context("Could not reach the daemon, and could not read the database instead"))
}
