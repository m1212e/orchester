use clap::Args;
use orchester_config::AppConfig;
use types::{Liveness, NodeRegistryEntry, NodeState, NodeStatusEntry};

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
        print!(
            "{}",
            table_of(&ControlSocket(config.control_socket_path())).await?
        );
        return Ok(());
    }
    if args.target.iroh {
        let (_, known) = known_nodes::load_in_use(config)?;
        let signer = args.root_key.resolve(config)?;
        let client = iroh_client::connect_any(config, &known, None, &signer).await?;
        let table = table_of(&client).await;
        client.close().await;
        print!("{}", table?);
        return Ok(());
    }

    let (_, known) = known_nodes::load_in_use(config)?;
    let table = on_any_node(&args.target, &known, None, |remote| remote.nodes())?;
    print!("{table}");
    Ok(())
}

/// The members with names and liveness (D9.3); from a node that does not
/// know `NodeStatus` yet, the members alone.
async fn table_of(node: &impl NodeApi) -> anyhow::Result<String> {
    match node.node_status().await {
        Ok(nodes) => Ok(render_status(&nodes)),
        Err(status_error) => match node.nodes().await {
            Ok(nodes) => Ok(render(&nodes)),
            Err(_) => Err(status_error),
        },
    }
}

/// What a row of the table shows.
trait NodeRow {
    fn entry(&self) -> &NodeRegistryEntry;
    fn name(&self) -> Option<&str>;
    /// `alive`, `suspect`, `dead`, or `-` if not known; then `, cordoned`
    /// or `, draining` (D8.8).
    fn status(&self) -> String;
}

impl NodeRow for NodeRegistryEntry {
    fn entry(&self) -> &NodeRegistryEntry {
        self
    }

    fn name(&self) -> Option<&str> {
        None
    }

    fn status(&self) -> String {
        "-".to_owned()
    }
}

impl NodeRow for NodeStatusEntry {
    fn entry(&self) -> &NodeRegistryEntry {
        &self.entry
    }

    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn status(&self) -> String {
        let liveness = match self.liveness {
            Liveness::Alive => "alive",
            Liveness::Suspect => "suspect",
            Liveness::Dead => "dead",
        };
        match self.state {
            NodeState::Active => liveness.to_owned(),
            NodeState::Cordoned => format!("{liveness}, cordoned"),
            NodeState::Draining => format!("{liveness}, draining"),
        }
    }
}

/// The nodes as a table, sorted by node id, without names or liveness.
fn render(nodes: &[NodeRegistryEntry]) -> String {
    render_rows(nodes)
}

/// The nodes with names and liveness as a table, sorted by node id.
fn render_status(nodes: &[NodeStatusEntry]) -> String {
    render_rows(nodes)
}

fn render_rows(nodes: &[impl NodeRow]) -> String {
    let list = |items: Vec<String>| {
        if items.is_empty() {
            "-".to_owned()
        } else {
            items.join(",")
        }
    };
    let mut rows: Vec<(String, String, String, String, String)> = nodes
        .iter()
        .map(|node| {
            let entry = node.entry();
            let id = iroh::PublicKey::from_bytes(&entry.node_id)
                .map_or_else(|_| "(invalid node id)".to_owned(), |id| id.to_string());
            let addrs = entry.addrs.iter().map(ToString::to_string).collect();
            (
                id,
                node.name().unwrap_or("-").to_owned(),
                node.status(),
                list(addrs),
                list(entry.capabilities.clone()),
            )
        })
        .collect();
    rows.sort();

    let mut table = format!(
        "{:<64}  {:<16}  {:<7}  {:<30}  CAPABILITIES\n",
        "NODE ID", "NAME", "STATUS", "ADDRESSES"
    );
    for (id, name, status, addrs, capabilities) in rows {
        table.push_str(&format!(
            "{id:<64}  {name:<16}  {status:<7}  {addrs:<30}  {capabilities}\n"
        ));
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

    #[test]
    fn render_shows_name_and_status() {
        let status = |seed: u8, name: Option<&str>, liveness: Liveness| NodeStatusEntry {
            entry: entry(seed, &["containerd"], &["10.0.0.1:11204"]),
            name: name.map(str::to_owned),
            liveness,
            state: NodeState::Active,
        };
        let nodes = [
            status(1, Some("node1"), Liveness::Alive),
            status(2, None, Liveness::Dead),
            status(3, Some("node3"), Liveness::Suspect),
        ];

        let table = render_status(&nodes);
        let lines: Vec<&str> = table.lines().collect();

        let header: Vec<&str> = lines[0].split_whitespace().collect();
        assert_eq!(
            header,
            ["NODE", "ID", "NAME", "STATUS", "ADDRESSES", "CAPABILITIES"]
        );
        let row = |seed: u8| {
            let id = iroh::SecretKey::from_bytes(&[seed; 32])
                .public()
                .to_string();
            let line = lines.iter().find(|line| line.starts_with(&id)).unwrap();
            line.split_whitespace().skip(1).take(2).collect::<Vec<_>>()
        };
        assert_eq!(row(1), ["node1", "alive"]);
        assert_eq!(row(2), ["-", "dead"]);
        assert_eq!(row(3), ["node3", "suspect"]);
    }

    #[test]
    fn the_status_says_whether_a_node_is_cordoned_or_draining() {
        let status = |seed: u8, state: NodeState| NodeStatusEntry {
            entry: entry(seed, &[], &[]),
            name: None,
            liveness: Liveness::Alive,
            state,
        };

        let table = render_status(&[
            status(1, NodeState::Draining),
            status(2, NodeState::Cordoned),
        ]);

        assert!(table.contains("  alive, draining  "), "{table}");
        assert!(table.contains("  alive, cordoned  "), "{table}");
    }
}
