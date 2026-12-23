use daemon::cluster_id::ClusterId;
use daemon::node_info::NodeInfo;
use daemon::{control, node_identity};
use db::Db;
use orchester_config::AppConfig;
use std::time::Duration;

/// How long to wait for a daemon that holds the database but does not
/// listen yet. On a slow machine its start takes several seconds.
const PATIENCE: Duration = Duration::from_secs(30);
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
    // not listen yet, so try both until one answers.
    let socket_path = config.control_socket_path();
    let deadline = tokio::time::Instant::now() + PATIENCE;
    let db_error = loop {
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
            Err(e) if db::is_already_open(&e) && tokio::time::Instant::now() < deadline => {}
            Err(e) => break e,
        }

        tokio::time::sleep(RETRY_DELAY).await;
    };

    Err(db_error.context("Could not reach the daemon, and could not read the database instead"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon that is starting holds the database for a while before its
    /// control socket listens; on a slow machine that takes seconds.
    #[tokio::test]
    async fn node_info_waits_for_a_starting_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let config = AppConfig {
            data_dir: dir.path().join("data").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let db = Db::open(&config).unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(4));
            drop(db);
        });

        node_info(&config).await.unwrap();
        holder.join().unwrap();
    }
}
