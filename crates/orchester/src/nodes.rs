use clap::Args;
use orchester_config::AppConfig;
use types::{Liveness, NodeRegistryEntry, NodeState, NodeStatusEntry, PeerPath};

use crate::connection::Connection;
use crate::node_api::NodeApi;
use crate::output;
use crate::remote::TargetArgs;
use crate::root_key::RootKeyArgs;

#[derive(Args, Debug)]
pub struct NodesArgs {
    #[arg(long, help = output::JSON_HELP)]
    pub json: bool,
    #[command(flatten)]
    pub target: TargetArgs,
    /// Signs the session with --iroh.
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &NodesArgs, config: &AppConfig) -> anyhow::Result<()> {
    let connection = Connection::open(&args.target, &args.root_key, config).await?;
    if args.json {
        let nodes = connection.node_status().await;
        connection.close().await;
        return output::json(&nodes?.iter().map(Row::new).collect::<Vec<_>>());
    }
    let table = table_of(&connection).await;
    connection.close().await;
    print!("{}", table?);
    Ok(())
}

/// A node in the output of `--json`. Fields are only added.
#[derive(serde::Serialize)]
struct Row<'a> {
    id: String,
    name: Option<&'a str>,
    /// `alive`, `suspect` or `dead`.
    liveness: String,
    /// `active`, `cordoned` or `draining`.
    state: String,
    addresses: &'a [std::net::SocketAddr],
    capabilities: &'a [String],
}

impl<'a> Row<'a> {
    fn new(node: &'a NodeStatusEntry) -> Self {
        Self {
            id: output::hex(&node.entry.node_id),
            name: node.name.as_deref(),
            liveness: format!("{:?}", node.liveness).to_lowercase(),
            state: format!("{:?}", node.state).to_lowercase(),
            addresses: &node.entry.addrs,
            capabilities: &node.entry.capabilities,
        }
    }
}

/// The members with names and liveness (D9.3); from a node that does not
/// know `NodeStatus` yet, the members alone.
async fn table_of(node: &impl NodeApi) -> anyhow::Result<String> {
    match node.node_status().await {
        // A node without a network, or one that does not know `NetPaths`
        // yet, gets no NET column; one that does not know `PowerStates`
        // yet, or knows no power report, no POWER column (D14.5).
        Ok(nodes) => {
            let paths = match node.net_paths().await {
                Ok(paths) if !paths.0.is_empty() => Some(paths),
                _ => None,
            };
            let power = match node.power_states().await {
                Ok(reports) if !reports.is_empty() => Some(reports),
                _ => None,
            };
            // Likewise OS (D19.8).
            let os = match node.os_updates().await {
                Ok(status) if !status.nodes.is_empty() => Some(status),
                _ => None,
            };
            Ok(render_known(
                &nodes,
                paths.as_ref(),
                power.as_deref(),
                os.as_ref(),
                now_ms(),
            ))
        }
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
#[cfg(test)]
fn render_status(nodes: &[NodeStatusEntry]) -> String {
    render_rows(nodes)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// A node's POWER column (D14.5): `awake`, `asleep 2h` (how long, in its
/// largest unit), or `-` without a report.
pub(crate) fn power_text(report: Option<&types::PowerReport>, now_ms: u64) -> String {
    let Some(report) = report else {
        return "-".to_owned();
    };
    match report.state {
        types::PowerState::Awake => "awake".to_owned(),
        types::PowerState::Asleep => {
            let secs = now_ms.saturating_sub(report.since_ms) / 1000;
            let since = match secs {
                0..60 => format!("{secs}s"),
                60..3600 => format!("{}m", secs / 60),
                3600..172_800 => format!("{}h", secs / 3600),
                _ => format!("{}d", secs / 86_400),
            };
            format!("asleep {since}")
        }
    }
}

/// The nodes with a column for each thing that is known: POWER after
/// STATUS (D14.5), then NET (D6.7) and OS (D19.8) last.
fn render_known(
    nodes: &[NodeStatusEntry],
    paths: Option<&types::NetPaths>,
    reports: Option<&[types::PowerReport]>,
    os: Option<&types::OsUpdateStatus>,
    now_ms: u64,
) -> String {
    let power = reports.map(|reports| {
        move |id: &[u8; 32]| power_text(reports.iter().find(|r| r.node_id == *id), now_ms)
    });
    let net = paths.map(net_of);
    let os = os.map(|status| move |id: &[u8; 32]| crate::cluster::os_text(status, id));
    let mut last: Vec<(&str, TextOf<'_>)> = Vec::new();
    if let Some(net) = &net {
        last.push(("NET", net));
    }
    if let Some(os) = &os {
        last.push(("OS", os));
    }
    render_rows_full(
        nodes,
        &last,
        power.as_ref().map(|power| power as TextOf<'_>),
    )
}

/// [`render_known`] without the OS column.
#[cfg(test)]
fn render_with_power(
    nodes: &[NodeStatusEntry],
    paths: Option<&types::NetPaths>,
    reports: &[types::PowerReport],
    now_ms: u64,
) -> String {
    render_known(nodes, paths, Some(reports), None, now_ms)
}

/// The NET column's text for each node id (D6.7).
fn net_of(paths: &types::NetPaths) -> impl Fn(&[u8; 32]) -> String + '_ {
    let (paths, relayed) = paths;
    move |id: &[u8; 32]| -> String {
        match paths
            .iter()
            .find(|(peer, _)| peer == id)
            .map(|(_, path)| path)
        {
            None => "-".to_owned(),
            Some(PeerPath::WireGuard) => "wireguard".to_owned(),
            Some(PeerPath::Iroh) => match relayed.iter().find(|(peer, _)| peer == id) {
                None => "iroh".to_owned(),
                Some((_, false)) => "iroh (relay)".to_owned(),
                Some((_, true)) => "iroh (relay)!".to_owned(),
            },
        }
    }
}

/// [`render_status`] with a NET column last (D6.7): the path the asked
/// node's overlay traffic takes to each node.
#[cfg(test)]
fn render_with_paths(nodes: &[NodeStatusEntry], paths: &types::NetPaths) -> String {
    render_known(nodes, Some(paths), None, None, 0)
}

fn render_rows(nodes: &[impl NodeRow]) -> String {
    render_rows_full(nodes, &[], None)
}

/// A column's text for a node id.
type TextOf<'a> = &'a dyn Fn(&[u8; 32]) -> String;

/// `last`: the columns after CAPABILITIES, by header.
fn render_rows_full(
    nodes: &[impl NodeRow],
    last: &[(&str, TextOf<'_>)],
    power: Option<TextOf<'_>>,
) -> String {
    let list = |items: Vec<String>| {
        if items.is_empty() {
            "-".to_owned()
        } else {
            items.join(",")
        }
    };
    let mut rows: Vec<(String, String, String, String, Vec<String>)> = nodes
        .iter()
        .map(|node| {
            let entry = node.entry();
            let status = match power {
                Some(power) => format!("{:<7}  {:<10}", node.status(), power(&entry.node_id)),
                None => node.status(),
            };
            let id = iroh::PublicKey::from_bytes(&entry.node_id)
                .map_or_else(|_| "(invalid node id)".to_owned(), |id| id.to_string());
            let addrs = entry.addrs.iter().map(ToString::to_string).collect();
            let mut columns = vec![list(entry.capabilities.clone())];
            columns.extend(last.iter().map(|(_, text)| text(&entry.node_id)));
            (
                id,
                node.name().unwrap_or("-").to_owned(),
                status,
                list(addrs),
                columns,
            )
        })
        .collect();
    rows.sort();

    let status_header = match power {
        Some(_) => format!("{:<7}  {:<10}", "STATUS", "POWER"),
        None => "STATUS".to_owned(),
    };
    let headers: Vec<String> = std::iter::once("CAPABILITIES")
        .chain(last.iter().map(|(header, _)| *header))
        .map(str::to_owned)
        .collect();
    // Each of the last columns starts after the longest text before it.
    let widths: Vec<usize> = (0..headers.len())
        .map(|column| {
            let texts = rows.iter().map(|row| row.4[column].len());
            let least = if column == 0 {
                14
            } else {
                headers[column].len()
            };
            texts.chain([least]).max().unwrap_or(least)
        })
        .collect();
    let last_columns = |texts: &[String]| -> String {
        let padded = texts.iter().zip(&widths);
        let padded: Vec<String> = padded
            .map(|(text, width)| format!("{text:<width$}"))
            .collect();
        padded.join("  ")
    };
    let mut table = String::new();
    let mut line = |id: &str, name: &str, status: &str, addrs: &str, columns: &[String]| {
        let line = format!(
            "{id:<64}  {name:<16}  {status:<7}  {addrs:<30}  {}",
            last_columns(columns)
        );
        table.push_str(line.trim_end());
        table.push('\n');
    };
    line("NODE ID", "NAME", &status_header, "ADDRESSES", &headers);
    for (id, name, status, addrs, columns) in &rows {
        line(id, name, status, addrs, columns);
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
    fn the_power_column_shows_awake_or_how_long_asleep() {
        let report = |state, since_ms| types::PowerReport {
            node_id: [1; 32],
            state,
            since_ms,
            mac: None,
            interface: None,
            wol_armed: false,
            subnets: Vec::new(),
        };
        let now = 10_000_000_000;
        let asleep = |secs: u64| report(types::PowerState::Asleep, now - secs * 1000);
        assert_eq!(power_text(None, now), "-");
        assert_eq!(
            power_text(Some(&report(types::PowerState::Awake, 0)), now),
            "awake"
        );
        assert_eq!(power_text(Some(&asleep(30)), now), "asleep 30s");
        assert_eq!(power_text(Some(&asleep(300)), now), "asleep 5m");
        assert_eq!(power_text(Some(&asleep(2 * 3600 + 59)), now), "asleep 2h");
        assert_eq!(power_text(Some(&asleep(3 * 86_400)), now), "asleep 3d");

        let node = NodeStatusEntry {
            entry: entry(1, &[], &[]),
            name: Some("node1".into()),
            liveness: Liveness::Alive,
            state: NodeState::Active,
        };
        let mut reports = vec![asleep(7200)];
        reports[0].node_id = node.entry.node_id;
        let table = render_with_power(&[node], None, &reports, now);
        let lines: Vec<&str> = table.lines().collect();
        let header: Vec<&str> = lines[0].split_whitespace().collect();
        assert_eq!(
            header,
            [
                "NODE",
                "ID",
                "NAME",
                "STATUS",
                "POWER",
                "ADDRESSES",
                "CAPABILITIES"
            ]
        );
        assert!(lines[1].contains("alive    asleep 2h"), "{}", lines[1]);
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

    #[test]
    fn the_net_column_shows_the_path_to_each_peer() {
        let status = |seed: u8| NodeStatusEntry {
            entry: entry(seed, &["containerd"], &["10.0.0.1:11204"]),
            name: Some(format!("node{seed}")),
            liveness: Liveness::Alive,
            state: NodeState::Active,
        };
        let id = |seed: u8| *iroh::SecretKey::from_bytes(&[seed; 32]).public().as_bytes();
        let paths = (
            vec![
                (id(2), PeerPath::WireGuard),
                (id(3), PeerPath::Iroh),
                (id(4), PeerPath::Iroh),
                (id(5), PeerPath::Iroh),
            ],
            vec![(id(4), false), (id(5), true)],
        );

        let table = render_with_paths(&(1..=5).map(status).collect::<Vec<_>>(), &paths);
        let lines: Vec<&str> = table.lines().collect();

        let header = lines[0];
        assert!(header.ends_with("CAPABILITIES    NET"), "{header}");
        let net = |seed: u8| {
            let id = iroh::PublicKey::from_bytes(&id(seed)).unwrap().to_string();
            let line = lines.iter().find(|line| line.starts_with(&id)).unwrap();
            line[header.find("NET").unwrap()..].trim().to_owned()
        };
        assert_eq!(net(1), "-", "the asked node itself");
        assert_eq!(net(2), "wireguard");
        assert_eq!(net(3), "iroh");
        assert_eq!(net(4), "iroh (relay)");
        assert_eq!(net(5), "iroh (relay)!");
    }
}
