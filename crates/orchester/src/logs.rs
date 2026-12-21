//! `orchester logs <container>` (D8.9): the last lines a replica wrote,
//! from the node it runs on. Following is deferred.

use anyhow::Context;
use clap::Args;
use orchester_config::AppConfig;
use types::ContainerPath;

use crate::iroh_client;
use crate::known_nodes::{self, KnownNodes};
use crate::node_api::{ControlSocket, NodeApi};
use crate::remote::{Remote, TargetArgs, on_any_node};
use crate::root_key::RootKeyArgs;

#[derive(Args, Debug)]
pub struct LogsArgs {
    #[arg(help = "The container whose logs to show, as <space>/<name>")]
    pub container: ContainerPath,
    #[arg(long, default_value_t = 0, help = "The replica whose logs to show")]
    pub replica: u32,
    #[arg(
        long,
        default_value_t = 100,
        help = "How many of the last lines to show"
    )]
    pub lines: u32,
    #[command(flatten)]
    pub target: TargetArgs,
    /// Signs the session with --iroh.
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &LogsArgs, config: &AppConfig) -> anyhow::Result<()> {
    let lines = if args.target.local {
        ControlSocket(config.control_socket_path())
            .logs(args.container.clone(), args.replica, args.lines)
            .await?
    } else if args.target.iroh {
        over_iroh(args, config).await?
    } else {
        return over_ssh(args, config);
    };
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

/// Finds the replica's node with `ps` data from any node, then asks that
/// node over iroh.
async fn over_iroh(args: &LogsArgs, config: &AppConfig) -> anyhow::Result<Vec<String>> {
    let (_, known) = known_nodes::load_in_use(config)?;
    let cluster_id = known.cluster_id()?.ok_or_else(|| {
        anyhow::anyhow!("The cluster file names no cluster. Add a node with `orchester discover`.")
    })?;
    let signer = args.root_key.resolve(config)?;
    let client = iroh_client::connect_any(config, &known, None, &signer).await?;
    let containers = client.containers(Some(args.container.space.clone())).await;
    client.close().await;
    let node = containers?
        .into_iter()
        .find(|entry| entry.container == args.container && entry.replica == args.replica)
        .ok_or_else(|| not_deployed(args))?
        .node
        .ok_or_else(|| not_placed(args))?;
    let node = iroh::PublicKey::from_bytes(&node)?.to_string();
    let target = known_node(&known, &node)?;
    let client = iroh_client::connect(config, target, cluster_id, &signer).await?;
    let lines = client
        .logs(args.container.clone(), args.replica, args.lines)
        .await;
    client.close().await;
    lines
}

/// Finds the replica's node with `ps --ids` from any node, then runs
/// `logs --local` on that node over SSH and prints what it prints.
fn over_ssh(args: &LogsArgs, config: &AppConfig) -> anyhow::Result<()> {
    let (_, known) = known_nodes::load_in_use(config)?;
    let table = on_any_node(&args.target, &known, None, |remote| {
        remote.ps(Some(&args.container.space), true, false)
    })?;
    let node = node_of(&table, &args.container, args.replica)
        .ok_or_else(|| not_deployed(args))?
        .ok_or_else(|| not_placed(args))?;
    let target = known_node(&known, &node)?;
    let ssh = target.ssh.as_deref().with_context(|| {
        format!(
            "The cluster file has no SSH target for node {node}. Use --iroh, or run `orchester logs --local` on that node."
        )
    })?;
    let remote = Remote::new(ssh, &args.target.remote)?;
    print!(
        "{}",
        remote.logs(&args.container, args.replica, args.lines)?
    );
    Ok(())
}

/// The node of a replica in a `ps --ids` table: `None` if the table does
/// not list it, `Some(None)` if it is unplaced.
fn node_of(table: &str, container: &ContainerPath, replica: u32) -> Option<Option<String>> {
    let container = container.to_string();
    let replica = replica.to_string();
    table.lines().skip(1).find_map(|line| {
        let columns: Vec<&str> = line.split_whitespace().collect();
        match columns.as_slice() {
            [path, r, node, ..] if *path == container && *r == replica => {
                Some((*node != "-").then(|| (*node).to_owned()))
            }
            _ => None,
        }
    })
}

fn known_node<'a>(known: &'a KnownNodes, node: &str) -> anyhow::Result<&'a known_nodes::KnownNode> {
    known
        .nodes
        .iter()
        .find(|known| known.node_id == node)
        .with_context(|| {
            format!("Node {node} is not in the cluster file. Add it with `orchester discover`.")
        })
}

fn not_deployed(args: &LogsArgs) -> anyhow::Error {
    anyhow::anyhow!(
        "No replica {} of {} is deployed",
        args.replica,
        args.container
    )
}

fn not_placed(args: &LogsArgs) -> anyhow::Error {
    anyhow::anyhow!(
        "Replica {} of {} is not placed on any node",
        args.replica,
        args.container
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_node_of_a_replica_is_read_from_ps() {
        let table = "CONTAINER  REPLICA  NODE  STATUS\n\
                     my-app/web  0  abcd  Running\n\
                     my-app/web  1  -  unplaced: not enough nodes\n";
        let web: ContainerPath = "my-app/web".parse().unwrap();

        assert_eq!(node_of(table, &web, 0), Some(Some("abcd".to_owned())));
        assert_eq!(node_of(table, &web, 1), Some(None));
        assert_eq!(node_of(table, &web, 2), None);
        assert_eq!(node_of(table, &"my-app/db".parse().unwrap(), 0), None);
    }
}
