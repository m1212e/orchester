use clap::Args;
use orchester_config::AppConfig;
use types::NodeRegistryEntry;

use crate::iroh_client;
use crate::known_nodes;
use crate::node_api::{ControlSocket, NodeApi};
use crate::remote::{TargetArgs, on_any_node};
use crate::root_key::RootKeyArgs;

#[derive(Args, Debug)]
pub struct NodesArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Signs the session with --iroh.
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &NodesArgs, config: &AppConfig) -> anyhow::Result<()> {
    if args.target.local {
        let nodes = ControlSocket(config.control_socket_path()).nodes().await?;
        print!("{}", render(&nodes));
        return Ok(());
    }
    if args.target.iroh {
        let (_, known) = known_nodes::load_in_use(config)?;
        let signer = args.root_key.resolve(config)?;
        let client = iroh_client::connect_any(config, &known, None, &signer).await?;
        let nodes = client.nodes().await;
        client.close().await;
        print!("{}", render(&nodes?));
        return Ok(());
    }

    let (_, known) = known_nodes::load_in_use(config)?;
    let table = on_any_node(&args.target, &known, None, |remote| remote.nodes())?;
    print!("{table}");
    Ok(())
}

/// The nodes as a table, sorted by node id.
fn render(nodes: &[NodeRegistryEntry]) -> String {
    let list = |items: Vec<String>| {
        if items.is_empty() {
            "-".to_owned()
        } else {
            items.join(",")
        }
    };
    let mut rows: Vec<(String, String, String)> = nodes
        .iter()
        .map(|node| {
            let id = iroh::PublicKey::from_bytes(&node.node_id)
                .map_or_else(|_| "(invalid node id)".to_owned(), |id| id.to_string());
            let addrs = node.addrs.iter().map(ToString::to_string).collect();
            (id, list(addrs), list(node.capabilities.clone()))
        })
        .collect();
    rows.sort();

    let mut table = format!("{:<64}  {:<30}  CAPABILITIES\n", "NODE ID", "ADDRESSES");
    for (id, addrs, capabilities) in rows {
        table.push_str(&format!("{id:<64}  {addrs:<30}  {capabilities}\n"));
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(seed: u8, capabilities: &[&str], addrs: &[&str]) -> NodeRegistryEntry {
        NodeRegistryEntry {
            node_id: *iroh::SecretKey::from_bytes(&[seed; 32]).public().as_bytes(),
            capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
            addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
        }
    }

    #[test]
    fn render_lists_nodes_sorted_by_id() {
        let first = entry(1, &["containerd", "wireguard"], &["10.0.0.1:11204"]);
        let second = entry(2, &[], &[]);
        let mut ids = [first.node_id, second.node_id]
            .map(|id| iroh::PublicKey::from_bytes(&id).unwrap().to_string());
        ids.sort();

        let table = render(&[second.clone(), first.clone()]);
        let lines: Vec<&str> = table.lines().collect();

        assert!(lines[0].starts_with("NODE ID") && lines[0].ends_with("CAPABILITIES"));
        assert!(lines[1].starts_with(&ids[0]));
        assert!(lines[2].starts_with(&ids[1]));
        assert!(table.contains("10.0.0.1:11204"));
        assert!(table.contains("containerd,wireguard"));
        assert!(lines.iter().any(|line| line.ends_with("  -")));
    }

    #[test]
    fn render_without_nodes_is_only_the_header() {
        assert_eq!(render(&[]).lines().count(), 1);
    }
}
