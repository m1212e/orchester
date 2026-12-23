//! `orchester node pending` and `node approve` (D19.4): the machines that
//! started from a node image and wait to become members.

use anyhow::Context;
use orchester_config::AppConfig;
use std::time::{Duration, Instant};
use types::{Liveness, NodeStatusEntry, PendingEntry};

use crate::iroh_client;
use crate::known_nodes::{KnownNode, KnownNodes};
use crate::node_api::{ControlSocket, NodeApi};
use crate::remote::{TargetArgs, on_any_node};
use crate::root_key::RootKeyArgs;
use crate::token::{self, TokenArgs};
use daemon::client::IrohClient;
use daemon::cluster_id::ClusterId;

/// How long the join token of an approved machine counts. It fetches it
/// within seconds if it is running.
const TOKEN_VALIDITY: Duration = Duration::from_secs(24 * 60 * 60);
/// How long `approve` waits for the machine to come up as a member.
const COME_UP: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_secs(2);
/// The shortest start of a node id that names a machine.
const MIN_ID_PREFIX: usize = 8;

/// A cluster and the way its nodes are asked.
struct Cluster<'a> {
    cluster_id: ClusterId,
    /// The nodes in the cluster file; none with `--local`.
    known: KnownNodes,
    via: Via<'a>,
}

enum Via<'a> {
    Local(ControlSocket),
    Iroh(Box<IrohClient>),
    Ssh(&'a TargetArgs),
}

impl<'a> Cluster<'a> {
    async fn open(
        target: &'a TargetArgs,
        root_key: &RootKeyArgs,
        config: &AppConfig,
    ) -> anyhow::Result<Self> {
        if target.local {
            let socket = config.control_socket_path();
            let cluster_id = daemon::control::node_info(&socket)
                .await
                .context("Could not reach the daemon on this machine")?
                .cluster_id
                .context("This node is not part of a cluster.")?;
            return Ok(Self {
                cluster_id,
                known: KnownNodes::default(),
                via: Via::Local(ControlSocket(socket)),
            });
        }
        let (known, cluster_id) = token::known_cluster(config)?;
        let via = if target.iroh {
            let signer = root_key.resolve(config)?;
            let client = iroh_client::connect_any(config, &known, None, &signer).await?;
            Via::Iroh(Box::new(client))
        } else {
            Via::Ssh(target)
        };
        Ok(Self {
            cluster_id,
            known,
            via,
        })
    }

    async fn pending(&self) -> anyhow::Result<Vec<PendingEntry>> {
        match &self.via {
            Via::Local(node) => node.pending_nodes().await,
            Via::Iroh(node) => node.pending_nodes().await,
            Via::Ssh(target) => {
                on_any_node(target, &self.known, None, |remote| remote.pending_nodes())
            }
        }
    }

    async fn admit(&self, token: &str) -> anyhow::Result<()> {
        match &self.via {
            Via::Local(node) => node.admit_node(token.to_owned()).await,
            Via::Iroh(node) => node.admit_node(token.to_owned()).await,
            Via::Ssh(target) => {
                on_any_node(target, &self.known, None, |remote| remote.admit_node(token))
            }
        }
    }

    async fn status(&self) -> anyhow::Result<Vec<NodeStatusEntry>> {
        match &self.via {
            Via::Local(node) => node.node_status().await,
            Via::Iroh(node) => node.node_status().await,
            Via::Ssh(target) => {
                on_any_node(target, &self.known, None, |remote| remote.node_status())
            }
        }
    }

    async fn close(self) {
        if let Via::Iroh(client) = self.via {
            client.close().await;
        }
    }

    /// Signs a join token for the machine and makes it a member, then waits
    /// for it to come up and adds it to the cluster file.
    async fn approve(
        &self,
        entry: &PendingEntry,
        root_key: &RootKeyArgs,
        config: &AppConfig,
    ) -> anyhow::Result<()> {
        let node_id = iroh::PublicKey::from_bytes(&entry.node_id)?;
        let signer = root_key.resolve(config)?;
        let root = root_key.cluster_root(&signer)?;
        daemon::enroll::check_entry(entry, self.cluster_id, &root)
            .with_context(|| format!("Not approving {}", entry.name))?;
        println!("Approving {} with node id {node_id}", entry.name);
        let validity = TokenArgs {
            expires: TOKEN_VALIDITY,
        };
        let token = token::sign(&validity, root_key, config, self.cluster_id, node_id)?;
        self.admit(&token.encode()?).await?;

        let start = Instant::now();
        while start.elapsed() < COME_UP {
            if let Some(addr) = address_of(&self.status().await?, &entry.node_id) {
                println!("{} is a member of the cluster", entry.name);
                return self.remember(node_id, addr, config);
            }
            tokio::time::sleep(POLL).await;
        }
        eprintln!(
            "{} is approved, but did not come up yet; it joins once it is running. `orchester nodes` shows it.",
            entry.name
        );
        Ok(())
    }

    /// Adds the node to the cluster file. It has no SSH server, so later
    /// commands reach it over iroh only.
    fn remember(
        &self,
        node_id: iroh::PublicKey,
        addr: std::net::SocketAddr,
        config: &AppConfig,
    ) -> anyhow::Result<()> {
        if matches!(self.via, Via::Local(_)) {
            return Ok(());
        }
        let path = config.cluster_file_path();
        let mut known = KnownNodes::load(&path)?;
        known.add(
            self.cluster_id,
            KnownNode {
                node_id: node_id.to_string(),
                host: addr.ip().to_string(),
                iroh_port: addr.port(),
                ssh: None,
            },
        )?;
        known.save(&path)
    }
}

/// `orchester node pending`.
pub(crate) async fn pending(
    target: &TargetArgs,
    root_key: &RootKeyArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let cluster = Cluster::open(target, root_key, config).await?;
    let entries = cluster.pending().await;
    cluster.close().await;
    print!("{}", render(&entries?, crate::node::now_secs()));
    Ok(())
}

/// `orchester node approve`.
pub(crate) async fn approve(
    machine: &str,
    target: &TargetArgs,
    root_key: &RootKeyArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let cluster = Cluster::open(target, root_key, config).await?;
    let approved = async {
        let entries = cluster.pending().await?;
        cluster
            .approve(choose(&entries, machine)?, root_key, config)
            .await
    }
    .await;
    cluster.close().await;
    approved
}

/// Waits for the machine whose image holds `enrol_key` and approves it
/// (`orchester image write --wait`).
pub(crate) async fn approve_image(
    enrol_key: iroh::PublicKey,
    expires_at: u64,
    target: &TargetArgs,
    root_key: &RootKeyArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let cluster = Cluster::open(target, root_key, config).await?;
    let approved = async {
        loop {
            let entries = cluster.pending().await?;
            if let Some(entry) = of_image(&entries, enrol_key.as_bytes())? {
                return cluster.approve(entry, root_key, config).await;
            }
            anyhow::ensure!(
                crate::node::now_secs() <= expires_at,
                "The machine did not ask to join in time; write a new image"
            );
            tokio::time::sleep(POLL).await;
        }
    }
    .await;
    cluster.close().await;
    approved
}

fn conflict(name: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "Two machines used the image for {name}, so one of them is a copy. Write a new image"
    )
}

/// The machine that waits with the image's enrolment key.
fn of_image<'a>(
    entries: &'a [PendingEntry],
    enrol_key: &[u8; 32],
) -> anyhow::Result<Option<&'a PendingEntry>> {
    let entry = entries.iter().find(|entry| entry.enrol_key == *enrol_key);
    match entry {
        Some(entry) if entry.conflict => Err(conflict(&entry.name)),
        entry => Ok(entry),
    }
}

/// The one waiting machine `machine` names: by its name, or by the start of
/// its node id.
pub(crate) fn choose<'a>(
    entries: &'a [PendingEntry],
    machine: &str,
) -> anyhow::Result<&'a PendingEntry> {
    let by_id = |entry: &PendingEntry| {
        machine.len() >= MIN_ID_PREFIX && node_id(entry).starts_with(machine)
    };
    let matches: Vec<&PendingEntry> = entries
        .iter()
        .filter(|entry| entry.name == machine || by_id(entry))
        .collect();
    match matches.as_slice() {
        [] => anyhow::bail!(
            "No machine `{machine}` waits for approval. `orchester node pending` lists those that do"
        ),
        entries if entries.iter().any(|entry| entry.conflict) => Err(conflict(&entries[0].name)),
        [entry] => Ok(entry),
        _ => anyhow::bail!(
            "Several machines are called {machine}. Name one by its node id:\n{}",
            matches
                .iter()
                .map(|entry| format!("  {}\n", node_id(entry)))
                .collect::<String>()
        ),
    }
}

fn node_id(entry: &PendingEntry) -> String {
    data_encoding::HEXLOWER.encode(&entry.node_id)
}

/// Where a member that is up can be reached, by its own report.
fn address_of(nodes: &[NodeStatusEntry], node_id: &[u8; 32]) -> Option<std::net::SocketAddr> {
    nodes
        .iter()
        .find(|node| node.entry.node_id == *node_id && node.liveness == Liveness::Alive)
        .and_then(|node| node.entry.addrs.first().copied())
}

fn render(entries: &[PendingEntry], now: u64) -> String {
    if entries.is_empty() {
        return "No machine waits for approval.\n".to_owned();
    }
    let width = entries
        .iter()
        .map(|entry| entry.name.len())
        .chain([4])
        .max()
        .unwrap_or_default();
    let mut table = format!(
        "{:width$}  {:64}  {:7}  EXPIRES\n",
        "NAME", "NODE ID", "WAITING"
    );
    for entry in entries {
        let note = if entry.conflict {
            "  conflict: two machines used this image"
        } else {
            ""
        };
        table.push_str(&format!(
            "{:width$}  {}  {:7}  {}{note}\n",
            entry.name,
            node_id(entry),
            span(now.saturating_sub(entry.since)),
            span(entry.expires_at.saturating_sub(now)),
        ));
    }
    table
}

/// A length of time in its largest unit.
fn span(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..172_800 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u8, name: &str) -> PendingEntry {
        PendingEntry {
            node_id: [id; 32],
            name: name.to_owned(),
            enrol_key: [id; 32],
            since: 1000,
            expires_at: 90_000,
            conflict: false,
            statement: Vec::new(),
            proof: Vec::new(),
        }
    }

    #[test]
    fn an_empty_list_says_so() {
        assert_eq!(render(&[], 0), "No machine waits for approval.\n");
    }

    #[test]
    fn the_table_marks_conflicts() {
        let mut copy = entry(2, "web2");
        copy.conflict = true;
        let table = render(&[entry(1, "web1"), copy], 1090);
        let rows: Vec<&str> = table.lines().collect();
        assert!(rows[0].starts_with("NAME  NODE ID"));
        assert!(rows[1].contains(&"01".repeat(32)));
        assert!(rows[1].ends_with("1m       24h"), "{}", rows[1]);
        assert!(rows[2].contains("conflict"));
    }

    #[test]
    fn waiting_for_an_image_stops_at_a_conflict() {
        let mut entries = vec![entry(1, "web1"), entry(2, "web2")];
        assert!(of_image(&entries, &[3; 32]).unwrap().is_none());
        assert_eq!(of_image(&entries, &[2; 32]).unwrap(), Some(&entries[1]));
        entries[1].conflict = true;
        assert!(of_image(&entries, &[2; 32]).is_err());
    }
}
