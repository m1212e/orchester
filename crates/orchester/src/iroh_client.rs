//! Reaching the nodes of the cluster file over iroh instead of SSH (D0.2):
//! the CLI's side of `orchester/client/0`. The connection itself is
//! `daemon::client::IrohClient`, so in-process tests can use it too.

use anyhow::Context;
use daemon::client::IrohClient;
use daemon::cluster_id::ClusterId;
use iroh::{EndpointAddr, TransportAddr};
use orchester_config::AppConfig;

use crate::known_nodes::{KnownNode, KnownNodes};
use crate::root_key::{self, SigningKey};

/// Dials `known` at `host:iroh_port` and presents a session signed by
/// `signer` for 10 minutes.
pub async fn connect(
    config: &AppConfig,
    known: &KnownNode,
    cluster_id: ClusterId,
    signer: &SigningKey,
) -> anyhow::Result<IrohClient> {
    let node = address(known).await?;
    IrohClient::connect(config, node, cluster_id, |claims| {
        root_key::sign_session(signer, claims)
    })
    .await
}

/// [`connect`], for sessions with the node's containers.
pub async fn connect_for_sessions(
    config: &AppConfig,
    known: &KnownNode,
    cluster_id: ClusterId,
    signer: &SigningKey,
) -> anyhow::Result<IrohClient> {
    let node = address(known).await?;
    IrohClient::connect_for_sessions(config, node, cluster_id, |claims| {
        root_key::sign_session(signer, claims)
    })
    .await
}

async fn address(known: &KnownNode) -> anyhow::Result<EndpointAddr> {
    let node_id: iroh::PublicKey = known
        .node_id
        .parse()
        .with_context(|| format!("`{}` is not a valid node id", known.node_id))?;
    let addrs: Vec<_> = tokio::net::lookup_host((known.host.as_str(), known.iroh_port))
        .await
        .with_context(|| format!("Could not resolve {}", known.host))?
        .collect();
    Ok(EndpointAddr::from_parts(
        node_id,
        addrs.into_iter().map(TransportAddr::Ip),
    ))
}

/// Connects to the first node of the cluster file that takes the session,
/// leaving out the node id `except`: `on_any_node` over iroh.
pub async fn connect_any(
    config: &AppConfig,
    known: &KnownNodes,
    except: Option<&str>,
    signer: &SigningKey,
) -> anyhow::Result<IrohClient> {
    let cluster_id = known.cluster_id()?.ok_or_else(|| {
        anyhow::anyhow!("The cluster file names no cluster. Add a node with `orchester discover`.")
    })?;
    let nodes: Vec<&KnownNode> = known
        .nodes
        .iter()
        .filter(|node| Some(node.node_id.as_str()) != except)
        .collect();
    if nodes.is_empty() {
        anyhow::bail!("No node to ask is known. Add one with `orchester discover`.");
    }
    for node in nodes {
        match connect(config, node, cluster_id, signer).await {
            Ok(client) => return Ok(client),
            Err(e) => eprintln!(
                "Could not reach {}:{} over iroh: {e:#}",
                node.host, node.iroh_port
            ),
        }
    }
    anyhow::bail!("None of the nodes could be asked.")
}
