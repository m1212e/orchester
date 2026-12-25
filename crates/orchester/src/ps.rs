//! `orchester ps [<space>]` (D8.6): where the replicas of the live
//! deployments run, and how they are.

use clap::Args;
use orchester_config::AppConfig;
use types::{ContainerEntry, ContainerStatus, SpacePath};

use crate::connection::Connection;
use crate::node_api::NodeApi;
use crate::output;
use crate::remote::TargetArgs;
use crate::root_key::RootKeyArgs;

#[derive(Args, Debug)]
pub struct PsArgs {
    #[arg(help = "Only the containers in this space and the spaces below it")]
    pub space: Option<SpacePath>,
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(long, help = "Show the full node ids instead of their names")]
    pub ids: bool,
    /// Shows each replica's IPv6 address next to its IPv4 one.
    #[arg(long)]
    pub wide: bool,
    #[arg(long, help = output::JSON_HELP)]
    pub json: bool,
    /// Signs the session with --iroh.
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &PsArgs, config: &AppConfig) -> anyhow::Result<()> {
    let connection = Connection::open(&args.target, &args.root_key, config).await?;
    let containers = connection.containers(args.space.clone()).await;
    connection.close().await;
    let containers = containers?;
    if args.json {
        return output::json(&containers.iter().map(Row::new).collect::<Vec<_>>());
    }
    print!("{}", render_table(&containers, args.ids, args.wide));
    Ok(())
}

/// A replica in the output of `--json`. Fields are only added.
#[derive(serde::Serialize)]
struct Row {
    container: String,
    replica: u32,
    node: Option<String>,
    node_id: Option<String>,
    status: &'static str,
    message: Option<String>,
    address: Option<std::net::Ipv4Addr>,
    address_v6: Option<std::net::Ipv6Addr>,
}

impl Row {
    fn new(entry: &ContainerEntry) -> Self {
        Self {
            container: entry.container.to_string(),
            replica: entry.replica,
            node: entry.node_name.clone(),
            node_id: entry.node.map(|node| output::hex(&node)),
            status: match (entry.node, entry.status) {
                (None, _) => "unplaced",
                (_, None) => "pending",
                (_, Some(status)) => status_name(status),
            },
            message: entry.message.clone(),
            address: entry.address,
            address_v6: entry.address_v6,
        }
    }
}

/// The replicas as a table, sorted by container path and replica.
#[cfg(test)]
fn render(containers: &[ContainerEntry]) -> String {
    render_with(containers, false)
}

/// [`render`], with the full node id instead of the name if `ids`.
/// The ADDRESS column (D6.4) comes last, and only once some replica has
/// an address.
#[cfg(test)]
fn render_with(containers: &[ContainerEntry], ids: bool) -> String {
    render_table(containers, ids, false)
}

/// [`render_with`]; with `wide` the ADDRESS column holds the IPv6 address
/// too, after a space (D6.9).
fn render_table(containers: &[ContainerEntry], ids: bool, wide: bool) -> String {
    let mut rows: Vec<&ContainerEntry> = containers.iter().collect();
    rows.sort_by(|a, b| (&a.container, a.replica).cmp(&(&b.container, b.replica)));
    let addresses = rows.iter().any(|entry| entry.address.is_some());
    let statuses: Vec<String> = rows.iter().map(|entry| status_column(entry)).collect();
    let width = statuses.iter().map(String::len).max().unwrap_or(0).max(6);

    let mut table = format!("{:<32}  {:>7}  {:<16}  ", "CONTAINER", "REPLICA", "NODE");
    if addresses {
        table.push_str(&format!("{:<width$}  ADDRESS\n", "STATUS"));
    } else {
        table.push_str("STATUS\n");
    }
    for (entry, status) in rows.into_iter().zip(statuses) {
        let node = node_column(entry, ids);
        table.push_str(&format!(
            "{:<32}  {:>7}  {:<16}  ",
            entry.container.to_string(),
            entry.replica,
            node,
        ));
        if addresses {
            let mut address = entry
                .address
                .map_or_else(|| "-".to_owned(), |address| address.to_string());
            if wide && let Some(address_v6) = entry.address_v6 {
                address = format!("{address} {address_v6}");
            }
            table.push_str(&format!("{status:<width$}  {address}\n"));
        } else {
            table.push_str(&format!("{status}\n"));
        }
    }
    table
}

/// The node's name, else the start of its id; `-` while unplaced.
fn node_column(entry: &ContainerEntry, ids: bool) -> String {
    let Some(node) = entry.node else {
        return "-".to_owned();
    };
    let id = iroh::PublicKey::from_bytes(&node)
        .map_or_else(|_| "(invalid node id)".to_owned(), |id| id.to_string());
    match &entry.node_name {
        Some(name) if !ids => name.clone(),
        _ if ids => id,
        _ => id.chars().take(16).collect(),
    }
}

/// The runtime status (with its message), `pending` without a report,
/// `unplaced: <reason>` without a node.
fn status_column(entry: &ContainerEntry) -> String {
    let message = entry.message.as_deref();
    if entry.node.is_none() {
        return format!("unplaced: {}", message.unwrap_or("unknown reason"));
    }
    let Some(status) = entry.status else {
        return "pending".to_owned();
    };
    let status = status_name(status);
    match message {
        Some(message) => format!("{status}: {message}"),
        None => status.to_owned(),
    }
}

pub(crate) fn status_name(status: ContainerStatus) -> &'static str {
    match status {
        ContainerStatus::Running => "Running",
        ContainerStatus::Stopped => "Stopped",
        ContainerStatus::Failed => "Failed",
        ContainerStatus::Unknown => "Unknown",
        ContainerStatus::Starting => "Starting",
        ContainerStatus::Unhealthy => "Unhealthy",
        ContainerStatus::Stopping => "Stopping",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        path: &str,
        replica: u32,
        node: Option<(u8, &str)>,
        status: Option<ContainerStatus>,
        message: Option<&str>,
    ) -> ContainerEntry {
        ContainerEntry {
            container: path.parse().unwrap(),
            replica,
            node: node
                .map(|(seed, _)| *iroh::SecretKey::from_bytes(&[seed; 32]).public().as_bytes()),
            node_name: node.map(|(_, name)| name.to_owned()),
            status,
            message: message.map(str::to_owned),
            address: None,
            address_v6: None,
        }
    }

    #[test]
    fn render_lists_containers_sorted_by_path_and_replica() {
        let table = render(&[
            entry("zeta/db", 0, None, None, Some("not enough nodes")),
            entry(
                "alpha/web",
                1,
                Some((2, "node2")),
                Some(ContainerStatus::Running),
                None,
            ),
            entry("alpha/web", 0, Some((1, "node1")), None, None),
            entry(
                "alpha/api",
                0,
                Some((3, "node3")),
                Some(ContainerStatus::Failed),
                Some("pull failed"),
            ),
        ]);
        let lines: Vec<Vec<&str>> = table
            .lines()
            .map(|line| line.split_whitespace().collect())
            .collect();

        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], ["CONTAINER", "REPLICA", "NODE", "STATUS"]);
        assert_eq!(
            lines[1],
            ["alpha/api", "0", "node3", "Failed:", "pull", "failed"]
        );
        assert_eq!(lines[2], ["alpha/web", "0", "node1", "pending"]);
        assert_eq!(lines[3], ["alpha/web", "1", "node2", "Running"]);
        assert_eq!(
            lines[4],
            ["zeta/db", "0", "-", "unplaced:", "not", "enough", "nodes"]
        );
    }

    #[test]
    fn the_address_column_comes_last_once_a_replica_has_an_address() {
        let mut running = entry(
            "a/web",
            0,
            Some((1, "node1")),
            Some(ContainerStatus::Running),
            None,
        );
        running.address = Some("10.213.7.2".parse().unwrap());
        let failed = entry(
            "a/web",
            1,
            Some((2, "node2")),
            Some(ContainerStatus::Failed),
            Some("pull failed"),
        );
        let table = render(&[running, failed]);
        let lines: Vec<Vec<&str>> = table
            .lines()
            .map(|line| line.split_whitespace().collect())
            .collect();

        assert_eq!(
            lines[0],
            ["CONTAINER", "REPLICA", "NODE", "STATUS", "ADDRESS"]
        );
        assert_eq!(lines[1], ["a/web", "0", "node1", "Running", "10.213.7.2"]);
        assert_eq!(
            lines[2],
            ["a/web", "1", "node2", "Failed:", "pull", "failed", "-"]
        );
    }

    #[test]
    fn wide_shows_the_ipv6_address_after_the_ipv4_one() {
        let mut running = entry(
            "a/web",
            0,
            Some((1, "node1")),
            Some(ContainerStatus::Running),
            None,
        );
        running.address = Some("10.213.7.2".parse().unwrap());
        running.address_v6 = Some("fd12:3456:789a:7::2".parse().unwrap());

        let narrow = render(std::slice::from_ref(&running));
        assert!(!narrow.contains("fd12"), "{narrow}");
        let wide = render_table(&[running], false, true);
        let row: Vec<&str> = wide.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(
            row,
            [
                "a/web",
                "0",
                "node1",
                "Running",
                "10.213.7.2",
                "fd12:3456:789a:7::2"
            ]
        );
    }

    #[test]
    fn without_a_name_the_node_shows_the_start_of_its_id() {
        let mut entry = entry("a/web", 0, Some((1, "x")), None, None);
        entry.node_name = None;
        let id = iroh::SecretKey::from_bytes(&[1; 32]).public().to_string();

        assert!(render(&[entry.clone()]).contains(&id[..16]));
        assert!(render_with(&[entry], true).contains(&id));
    }
}
