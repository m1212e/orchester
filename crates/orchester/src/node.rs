use anyhow::Context;
use clap::{Args, Subcommand};
use daemon::control;
use daemon::removal::{NodeRemoval, RemovalClaims};
use orchester_config::AppConfig;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::remote::{TargetArgs, on_any_node};
use crate::root_key::{self, RootPubkeyArgs};
use crate::token;

#[derive(Subcommand, Debug)]
pub enum NodeCommand {
    /// remove a node from the cluster, signed with the root key in the SSH agent. It loses its connections right away and cannot join again with its current node id.
    Remove {
        #[command(flatten)]
        remove_args: RemoveArgs,
    },
    /// move the containers off a node, and keep new ones away from it.
    Drain {
        #[arg(value_name = "NODE_ID", help = "The id of the node to drain")]
        node_id: iroh::PublicKey,
        #[arg(long, help = "Let the node take containers again")]
        cancel: bool,
    },
    /// keep new containers away from a node, without moving the ones it runs.
    Cordon {
        #[arg(value_name = "NODE_ID", help = "The id of the node to cordon")]
        node_id: iroh::PublicKey,
    },
}

#[derive(Args, Debug)]
pub struct RemoveArgs {
    #[arg(value_name = "NODE_ID", help = "The id of the node to remove")]
    pub node_id: iroh::PublicKey,
    #[command(flatten)]
    pub target: TargetArgs,
    // How a removal signed on the admin's machine reaches the node over SSH.
    #[arg(long, hide = true, requires = "local")]
    pub removal_file: Option<PathBuf>,
    #[command(flatten)]
    pub root_key: RootPubkeyArgs,
}

pub async fn handle(command: &NodeCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        NodeCommand::Remove { remove_args } if remove_args.target.local => {
            remove_local(remove_args, config).await
        }
        NodeCommand::Remove { remove_args } => remove_remote(remove_args, config),
        NodeCommand::Drain { .. } => crate::not_implemented("node drain"),
        NodeCommand::Cordon { .. } => crate::not_implemented("node cordon"),
    }
}

/// Removes the node through the daemon on this machine.
async fn remove_local(args: &RemoveArgs, config: &AppConfig) -> anyhow::Result<()> {
    let socket_path = config.control_socket_path();
    let removal = match &args.removal_file {
        Some(path) => NodeRemoval::decode(&read_removal(path)?)?,
        None => {
            let info = control::node_info(&socket_path)
                .await
                .context("Could not reach the daemon on this machine")?;
            let cluster_id = info
                .cluster_id
                .ok_or_else(|| anyhow::anyhow!("This node is not part of a cluster."))?;
            root_key::sign(
                &args.root_key.args(),
                &RemovalClaims::new(cluster_id, args.node_id),
            )?
        }
    };

    let removed = control::remove_node(&socket_path, &removal)
        .await
        .context("Could not remove the node through the daemon on this machine")?;
    if removed != args.node_id {
        anyhow::bail!(
            "The removal was for node {removed}, not for node {}",
            args.node_id
        );
    }
    println!("Removed node {removed} from the cluster");
    Ok(())
}

fn read_removal(path: &Path) -> anyhow::Result<String> {
    if path == Path::new("-") {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        return Ok(text);
    }
    std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))
}

/// Removes the node through another node of the cluster, reached over SSH,
/// and forgets it in the cluster file.
fn remove_remote(args: &RemoveArgs, config: &AppConfig) -> anyhow::Result<()> {
    let (mut known, cluster_id) = token::known_cluster(config)?;
    let node_id = args.node_id.to_string();

    let removal = root_key::sign(
        &args.root_key.args(),
        &RemovalClaims::new(cluster_id, args.node_id),
    )?
    .encode()?;

    on_any_node(&args.target, &known, Some(&node_id), |remote| {
        remote.remove_node(&args.node_id, &removal)
    })
    .with_context(|| format!("Could not remove node {node_id}"))?;

    println!("Removed node {node_id} from the cluster");
    if known.remove(&node_id) {
        let path = config.cluster_file_path();
        known.save(&path)?;
        println!("Removed it from {}", path.display());
    }
    Ok(())
}
