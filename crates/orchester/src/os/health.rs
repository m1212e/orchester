//! `orchester os healthy`: whether a new version of the system may stay
//! (D19.7). systemd asks only while systemd-boot still counts the starts.

use anyhow::Context;
use orchester_config::AppConfig;
use std::path::Path;
use std::time::{Duration, Instant};

use helper::{HelperRequest, HelperResponse};
use types::{Liveness, NodeStatusEntry};

const ASK_AGAIN: Duration = Duration::from_secs(5);

/// Waits until this node works. If it does not within `patience`, the machine
/// restarts, and after the third time it is back on the version before.
pub async fn wait(config: &AppConfig, patience: Duration) -> anyhow::Result<()> {
    let started = Instant::now();
    loop {
        let Err(e) = check(config).await else {
            println!("This version works");
            return Ok(());
        };
        if started.elapsed() >= patience {
            return Err(e.context("This version does not work"));
        }
        tracing::info!("not healthy yet: {e:#}");
        tokio::time::sleep(ASK_AGAIN).await;
    }
}

async fn check(config: &AppConfig) -> anyhow::Result<()> {
    let socket = config.control_socket_path();
    let own = daemon::control::node_info(&socket)
        .await
        .context("The daemon does not answer")?;
    ask_helper(&HelperRequest::Version)
        .await
        .context("The helper does not answer")?;
    ask_helper(&HelperRequest::List)
        .await
        .context("containerd does not answer")?;
    let nodes = daemon::control::node_status(&socket).await?;
    anyhow::ensure!(
        reaches_a_member(own.node_id.as_bytes(), &nodes),
        "No other member is reachable"
    );
    Ok(())
}

async fn ask_helper(request: &HelperRequest) -> anyhow::Result<()> {
    match helper::request(Path::new(helper::SOCKET), request).await? {
        HelperResponse::Error { message } => Err(anyhow::Error::msg(message)),
        _ => Ok(()),
    }
}

/// Whether another member is alive, or there is no other.
fn reaches_a_member(own: &[u8; 32], nodes: &[NodeStatusEntry]) -> bool {
    let mut others = nodes
        .iter()
        .filter(|node| node.entry.node_id != *own)
        .peekable();
    others.peek().is_none() || others.any(|node| node.liveness == Liveness::Alive)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: u8, liveness: Liveness) -> NodeStatusEntry {
        NodeStatusEntry {
            entry: types::NodeRegistryEntry {
                node_id: [id; 32],
                capabilities: Vec::new(),
                addrs: Vec::new(),
            },
            name: None,
            liveness,
            state: types::NodeState::Active,
        }
    }

    #[test]
    fn a_node_without_the_cluster_is_not_healthy() {
        let own = node(1, Liveness::Alive);
        let healthy = |others: &[NodeStatusEntry]| {
            let nodes = [std::slice::from_ref(&own), others].concat();
            reaches_a_member(&[1; 32], &nodes)
        };
        assert!(!healthy(&[
            node(2, Liveness::Suspect),
            node(3, Liveness::Dead)
        ]));
        assert!(healthy(&[
            node(2, Liveness::Dead),
            node(3, Liveness::Alive)
        ]));
        // The only node of a cluster has nobody to reach.
        assert!(healthy(&[]));
    }
}
