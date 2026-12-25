//! What the UI shows, and the tasks that find it out.

use orchester_config::AppConfig;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use types::{
    ContainerEntry, ContainerPath, ContainerStatus, Liveness, NodeState, NodeStatusEntry, SpacePath,
};

use super::StatusArgs;
use crate::connection::Connection;
use crate::logs::{self, LogsArgs};
use crate::node_api::NodeApi;

/// How often a node is asked.
const REFRESH: Duration = Duration::from_secs(2);
/// A replica the user only passes on the way to another needs no logs.
const SETTLED: Duration = Duration::from_millis(250);
/// The lines of a log that are kept.
const LOG_LINES: usize = 2000;
/// The lines of a log that are shown at first.
const FIRST_LINES: u32 = 200;

pub type ChosenReplica = (ContainerPath, u32);

/// The cluster as a node last described it.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub nodes: Vec<NodeStatusEntry>,
    pub containers: Vec<ContainerEntry>,
    /// Why there is nothing newer, and since when.
    pub lost: Option<(String, Instant)>,
}

/// How something is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    Good,
    /// It is on its way, or not meant to run.
    Waiting,
    Bad,
}

pub fn node_health(node: &NodeStatusEntry) -> Health {
    match (node.liveness, node.state) {
        (Liveness::Dead, _) => Health::Bad,
        (Liveness::Suspect, _) | (_, NodeState::Cordoned | NodeState::Draining) => Health::Waiting,
        (Liveness::Alive, NodeState::Active) => Health::Good,
    }
}

pub fn replica_health(replica: &ContainerEntry) -> Health {
    match (replica.node, replica.status) {
        (None, _) | (_, Some(ContainerStatus::Failed | ContainerStatus::Unhealthy)) => Health::Bad,
        (_, Some(ContainerStatus::Running)) => Health::Good,
        _ => Health::Waiting,
    }
}

pub fn node_name(node: &NodeStatusEntry) -> String {
    node.name
        .clone()
        .unwrap_or_else(|| crate::output::hex(&node.entry.node_id[..8]))
}

impl View {
    /// The spaces with containers of their own, and those containers.
    pub fn spaces(&self) -> BTreeMap<&SpacePath, Vec<&ContainerEntry>> {
        let mut spaces: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for replica in &self.containers {
            spaces
                .entry(&replica.container.space)
                .or_default()
                .push(replica);
        }
        spaces
    }

    pub fn on_node(&self, node: &NodeStatusEntry) -> Vec<&ContainerEntry> {
        self.containers
            .iter()
            .filter(|replica| replica.node == Some(node.entry.node_id))
            .collect()
    }

    /// What needs somebody's attention.
    pub fn alerts(&self) -> Vec<String> {
        let nodes = self
            .nodes
            .iter()
            .filter(|node| node_health(node) == Health::Bad)
            .map(|node| format!("{} is dead", node_name(node)));
        let replicas = self
            .containers
            .iter()
            .filter(|replica| replica_health(replica) == Health::Bad)
            .map(|replica| {
                let what = match (replica.node, replica.status) {
                    (None, _) => "has no node",
                    (_, Some(ContainerStatus::Unhealthy)) => "is unhealthy",
                    _ => "failed",
                };
                let mut alert = format!("{}/{} {what}", replica.container, replica.replica);
                if let Some(message) = &replica.message {
                    alert.push_str(&format!(": {message}"));
                }
                alert
            });
        nodes.chain(replicas).collect()
    }
}

/// Asks a node how the cluster is.
pub(crate) async fn ask(node: &impl NodeApi) -> anyhow::Result<View> {
    let mut nodes = node.node_status().await?;
    nodes.sort_by_key(node_name);
    Ok(View {
        nodes,
        containers: node.containers(None).await?,
        lost: None,
    })
}

/// Keeps the view up to date while somebody looks at it.
pub(crate) async fn watch_cluster(connection: Connection, views: watch::Sender<View>) {
    while !views.is_closed() {
        tokio::time::sleep(REFRESH).await;
        match ask(&connection).await {
            Ok(view) => {
                views.send_replace(view);
            }
            Err(e) => views.send_modify(|view| {
                let since = view
                    .lost
                    .as_ref()
                    .map_or_else(Instant::now, |(_, since)| *since);
                view.lost = Some((format!("{e:#}"), since));
            }),
        }
    }
    connection.close().await;
}

/// The end of the log of a replica.
#[derive(Debug, Default)]
pub struct LogView {
    pub of: Option<ChosenReplica>,
    pub lines: VecDeque<String>,
    /// The last line, without an end yet.
    begun: Vec<u8>,
}

impl LogView {
    fn write(&mut self, bytes: &[u8]) {
        self.begun.extend_from_slice(bytes);
        let end = self.begun.iter().rposition(|b| *b == b'\n');
        let whole: Vec<u8> = self.begun.drain(..end.map_or(0, |n| n + 1)).collect();
        for line in whole.split_inclusive(|b| *b == b'\n') {
            self.push(plain(&String::from_utf8_lossy(line)));
        }
    }

    fn push(&mut self, line: String) {
        if self.lines.len() == LOG_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }
}

/// A line without what would move the cursor or color the terminal.
fn plain(line: &str) -> String {
    let mut plain = String::with_capacity(line.len());
    let mut chars = line.trim_end().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' if chars.peek() == Some(&'[') => {
                chars.next();
                // Up to the letter that says what the sequence does.
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            '\t' => plain.push_str("    "),
            c if c.is_control() => {}
            c => plain.push(c),
        }
    }
    plain
}

/// Follows the logs of the replica the user chose last.
pub(crate) async fn watch_logs(
    args: StatusArgs,
    config: AppConfig,
    mut choice: watch::Receiver<Option<ChosenReplica>>,
    logs: watch::Sender<LogView>,
) {
    loop {
        let chosen = choice.borrow_and_update().clone();
        logs.send_replace(LogView {
            of: chosen.clone(),
            ..LogView::default()
        });
        let following = async {
            tokio::time::sleep(SETTLED).await;
            if let Some(replica) = chosen {
                follow(&args, &config, replica, &logs).await;
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = following => {}
            changed = choice.changed() => if changed.is_err() {
                return;
            },
        }
    }
}

async fn follow(
    args: &StatusArgs,
    config: &AppConfig,
    (container, replica): ChosenReplica,
    logs: &watch::Sender<LogView>,
) {
    let args = LogsArgs {
        container,
        replica: Some(replica),
        lines: FIRST_LINES,
        follow: true,
        target: args.target.clone(),
        root_key: args.root_key.clone(),
    };
    let (print, mut printed) = mpsc::channel::<Vec<u8>>(64);
    let show = async {
        while let Some(bytes) = printed.recv().await {
            logs.send_modify(|log| log.write(&bytes));
        }
    };
    let (followed, ()) = tokio::join!(logs::follow_all(&args, config, print), show);
    if let Err(e) = followed {
        logs.send_modify(|log| log.push(format!("No logs: {e:#}")));
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use types::NodeRegistryEntry;

    /// Three nodes, the last one dead, with an application of three
    /// replicas and one that has no node.
    pub(in crate::status) fn view() -> View {
        let node = |n: u8, liveness| NodeStatusEntry {
            entry: NodeRegistryEntry {
                node_id: [n; 32],
                addrs: Vec::new(),
                capabilities: Vec::new(),
            },
            name: Some(format!("node-{n}")),
            liveness,
            state: NodeState::Active,
        };
        let replica = |path: &str, replica, node: Option<u8>, status| ContainerEntry {
            container: path.parse().unwrap(),
            replica,
            node: node.map(|n| [n; 32]),
            node_name: node.map(|n| format!("node-{n}")),
            status,
            message: None,
            address: None,
            address_v6: None,
        };
        let running = Some(ContainerStatus::Running);
        let mut lonely = replica("shop/db", 0, None, None);
        lonely.message = Some("not enough nodes".to_owned());
        View {
            nodes: vec![
                node(1, Liveness::Alive),
                node(2, Liveness::Alive),
                node(3, Liveness::Dead),
            ],
            containers: vec![
                replica("my-app/web", 0, Some(1), running),
                replica("my-app/web", 1, Some(2), running),
                replica("my-app/web", 2, Some(2), Some(ContainerStatus::Starting)),
                lonely,
            ],
            lost: None,
        }
    }

    #[test]
    fn alerts_name_dead_nodes_and_replicas_that_do_not_run() {
        assert_eq!(
            view().alerts(),
            ["node-3 is dead", "shop/db/0 has no node: not enough nodes"]
        );
    }

    #[test]
    fn a_log_keeps_its_last_lines_without_control_characters() {
        let mut log = LogView::default();
        log.write(b"\x1b[31mred\x1b[0m\tline\r\nbeg");
        assert_eq!(log.lines, ["red    line"]);
        log.write(b"un\n");
        assert_eq!(log.lines, ["red    line", "begun"]);

        for n in 0..LOG_LINES {
            log.write(format!("{n}\n").as_bytes());
        }
        assert_eq!(log.lines.len(), LOG_LINES);
        assert_eq!(log.lines[0], "0");
    }
}
