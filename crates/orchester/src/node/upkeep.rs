//! Looking after a node nobody can log in to (D19.10): `orchester node
//! journal` and `orchester node reset`.

use anyhow::Context;
use clap::Args;
use iroh::{EndpointAddr, PublicKey, TransportAddr};
use orchester_config::AppConfig;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use types::OsState;

use super::{RemoveArgs, now_secs, read_removal};
use crate::cluster::os_updates;
use crate::iroh_client;
use crate::node_api::{ControlSocket, NodeApi};
use crate::op::{decode_hex, encode_hex};
use crate::remote::on_any_node;
use crate::root_key::{self, RootKeyArgs};
use crate::token;

/// How long the node may take to say that it got the request.
const ANSWER_WITHIN: Duration = Duration::from_secs(60);
const ASK_AGAIN: Duration = Duration::from_secs(2);
/// Longer than the wait and the removal together.
const VALID_SECS: u64 = 4 * 60;

#[derive(Args, Debug)]
pub struct JournalArgs {
    #[arg(
        value_name = "NODE_ID",
        required_unless_present = "local",
        help = "The node whose journal to show; it is asked over iroh"
    )]
    node_id: Option<PublicKey>,
    #[arg(long, conflicts_with = "node_id", help = "Show this machine's journal")]
    local: bool,
    #[arg(
        long,
        help = "orchester, orchester-helper, orchester-enroll, containerd or kernel; all but the kernel if not given"
    )]
    unit: Option<String>,
    #[arg(
        long,
        default_value_t = 200,
        value_parser = clap::value_parser!(u32).range(1..=1000),
        help = "How many of the last lines to show"
    )]
    lines: u32,
    #[command(flatten)]
    root_key: RootKeyArgs,
}

pub(super) async fn journal(args: &JournalArgs, config: &AppConfig) -> anyhow::Result<()> {
    let lines = match args.node_id {
        None => {
            ControlSocket(config.control_socket_path())
                .system_logs(args.unit.clone(), args.lines)
                .await?
        }
        Some(node) => {
            let client = connect_to(node, &args.root_key, config).await?;
            let lines = client.system_logs(args.unit.clone(), args.lines).await;
            client.close().await;
            lines?
        }
    };
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

/// Connects to one certain node. One that joined from an image is not in the
/// cluster file, so another member says where it is.
async fn connect_to(
    node: PublicKey,
    root_key: &RootKeyArgs,
    config: &AppConfig,
) -> anyhow::Result<daemon::client::IrohClient> {
    let (known, cluster_id) = token::known_cluster(config)?;
    let signer = root_key.resolve(config)?;
    let id = node.to_string();
    if let Some(known) = known.nodes.iter().find(|known| known.node_id == id) {
        return iroh_client::connect(config, known, cluster_id, &signer).await;
    }
    let member = iroh_client::connect_any(config, &known, None, &signer).await?;
    let nodes = member.nodes().await;
    member.close().await;
    let entry = nodes?
        .into_iter()
        .find(|entry| entry.node_id == *node.as_bytes())
        .with_context(|| format!("{node} is not a member of the cluster"))?;
    let address = EndpointAddr::from_parts(node, entry.addrs.into_iter().map(TransportAddr::Ip));
    daemon::client::IrohClient::connect(config, address, cluster_id, |claims| {
        root_key::sign_session(&signer, claims)
    })
    .await
}

#[derive(Args, Debug)]
pub struct ResetArgs {
    #[command(flatten)]
    pub(super) remove: RemoveArgs,
    #[arg(long, help = "Do not ask whether to destroy the node's data")]
    yes: bool,
    // How a request signed on the admin's machine reaches the node over SSH.
    #[arg(long, hide = true, requires = "local")]
    statement_file: Option<PathBuf>,
}

/// Asks the node to reset itself and waits until it agreed. The caller then
/// removes it, which is what sets the reset off. Returns whether to go on.
pub(super) async fn announce_reset(args: &ResetArgs, config: &AppConfig) -> anyhow::Result<bool> {
    let node = args.remove.node_id;
    if let Some(path) = &args.statement_file {
        let statement = decode_hex(&read_removal(path)?, "reset request")?;
        ControlSocket(config.control_socket_path())
            .reset_node(statement)
            .await?;
        return Ok(false);
    }
    if !args.yes && !confirm(&node)? {
        println!("Nothing was changed");
        return Ok(false);
    }

    let states = || async {
        let status = os_updates::ask(&args.remove.target, &args.remove.root_key, config).await?;
        let report = status
            .nodes
            .into_iter()
            .find(|report| report.node_id == *node.as_bytes());
        anyhow::Ok(report.map(|report| report.state))
    };
    states().await?.with_context(|| {
        format!("{node} does not run orchester-os. Remove it with `orchester node remove`")
    })?;
    send_reset(args, config).await?;
    println!("Waiting for {node} to agree");
    let started = Instant::now();
    while states().await? != Some(OsState::Resetting) {
        anyhow::ensure!(
            started.elapsed() < ANSWER_WITHIN,
            "{node} does not answer, so it was neither reset nor removed. Is it running?"
        );
        tokio::time::sleep(ASK_AGAIN).await;
    }
    Ok(true)
}

/// Signs the request and hands it to a node, which passes it on.
async fn send_reset(args: &ResetArgs, config: &AppConfig) -> anyhow::Result<()> {
    let RemoveArgs {
        node_id,
        target,
        root_key,
        ..
    } = &args.remove;
    let signer = root_key.resolve(config)?;
    let sign = |cluster_id| -> anyhow::Result<Vec<u8>> {
        let claims = daemon::signed::ResetClaims {
            cluster_id,
            node: *node_id.as_bytes(),
            expires_at: now_secs() + VALID_SECS,
        };
        let statement = root_key::sign_statement(&signer, &claims)?;
        Ok(postcard::to_stdvec(&statement)?)
    };
    if target.local {
        let socket = config.control_socket_path();
        let cluster_id = daemon::control::node_info(&socket)
            .await
            .context("Could not reach the daemon on this machine")?
            .cluster_id
            .context("This node is not part of a cluster.")?;
        return ControlSocket(socket).reset_node(sign(cluster_id)?).await;
    }
    let (known, cluster_id) = token::known_cluster(config)?;
    let statement = sign(cluster_id)?;
    if target.iroh {
        let client = iroh_client::connect_any(config, &known, None, &signer).await?;
        let sent = client.reset_node(statement).await;
        client.close().await;
        return sent;
    }
    let encoded = encode_hex(&statement);
    on_any_node(target, &known, None, |remote| {
        remote.reset_node(node_id, &encoded)
    })
}

fn confirm(node: &PublicKey) -> anyhow::Result<bool> {
    use std::io::IsTerminal;
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "This destroys all data on {node}. Confirm it with --yes"
    );
    eprint!("This destroys all data on {node}. Type `reset` to go on: ");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim() == "reset")
}
