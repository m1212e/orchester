use anyhow::Context;
use orchester_config::AppConfig;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::remote::Remote;
use daemon::cluster_id::ClusterId;
use daemon::node_info::NodeInfo;

/// A node the CLI on this machine knows how to reach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnownNode {
    pub node_id: String,
    pub host: String,
    pub iroh_port: u16,
    /// How the node was reached over SSH, as `[user@]host` or an alias, so
    /// later commands can run there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<String>,
}

/// The nodes of the cluster managed from this machine, kept in the client
/// directory so commands don't need the node's id and address each time.
///
/// Only `discover` (and remote `init` and `join`) writes this. It is not
/// synced from the node registry because the addresses nodes know each other
/// by may not be reachable from this machine.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KnownNodes {
    /// The cluster all nodes in this file belong to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cluster_id: Option<String>,
    #[serde(default)]
    pub nodes: Vec<KnownNode>,
}

impl KnownNodes {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(content) => toml::from_str(&content)
                .with_context(|| format!("Failed to parse {}", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("Failed to read {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, toml::to_string_pretty(self)?)
            .with_context(|| format!("Failed to write {}", path.display()))
    }

    /// The cluster the nodes in this file belong to, if any node was added.
    pub fn cluster_id(&self) -> anyhow::Result<Option<ClusterId>> {
        self.cluster_id.as_deref().map(str::parse).transpose()
    }

    /// Adds a node of the given cluster, replacing what was known about the
    /// same node id or the same address: a node that was set up again has a
    /// new id. Fails for a node of another cluster than the ones already in
    /// the file.
    pub fn add(&mut self, cluster_id: ClusterId, node: KnownNode) -> anyhow::Result<()> {
        match self.cluster_id()? {
            Some(known) if known != cluster_id => anyhow::bail!(
                "The node belongs to cluster {cluster_id}, but this cluster file is for cluster {known}. Use another cluster file with --cluster-file."
            ),
            Some(_) => {}
            None => self.cluster_id = Some(cluster_id.to_string()),
        }

        self.nodes.retain(|known| {
            known.node_id != node.node_id
                && (known.host.as_str(), known.iroh_port) != (node.host.as_str(), node.iroh_port)
        });
        self.nodes.push(node);
        Ok(())
    }

    /// Forgets a node. Returns false if it was not known.
    pub fn remove(&mut self, node_id: &str) -> bool {
        let before = self.nodes.len();
        self.nodes.retain(|known| known.node_id != node_id);
        self.nodes.len() != before
    }
}

/// Loads the cluster file a command works with, and says which one it is,
/// and that a `cluster.toml` in the working directory is not it unless
/// passed with `--cluster-file`.
pub fn load_in_use(config: &AppConfig) -> anyhow::Result<(PathBuf, KnownNodes)> {
    let path = config.cluster_file_path();
    // A command may need the file more than once.
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        if config.ignores_working_dir_cluster_file() {
            eprintln!("Ignoring ./cluster.toml; pass --cluster-file ./cluster.toml to use it.");
        }
        eprintln!("Using cluster file {}", path.display());
    });
    let known = KnownNodes::load(&path)?;
    Ok((path, known))
}

/// Saves how to reach a node so later commands can find it.
pub fn remember(config: &AppConfig, remote: &Remote, info: &NodeInfo) -> anyhow::Result<()> {
    let cluster_id = info.cluster_id.ok_or_else(|| {
        anyhow::anyhow!(
            "The node is not part of a cluster yet. Set it up with `orchester init` or `orchester join`."
        )
    })?;

    let path = config.cluster_file_path();
    let node = KnownNode {
        node_id: info.node_id.to_string(),
        host: remote.host(),
        iroh_port: info.iroh_port,
        ssh: Some(remote.target().to_owned()),
    };

    let mut known = KnownNodes::load(&path)?;
    known.add(cluster_id, node.clone())?;
    known.save(&path)?;

    println!(
        "Saved node {} ({}, port {}) to {}",
        node.node_id,
        node.host,
        node.iroh_port,
        path.display()
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{KnownNode, KnownNodes};
    use daemon::cluster_id::ClusterId;

    const CLUSTER: ClusterId = ClusterId::from_bytes([3; 16]);

    fn node(node_id: &str, host: &str) -> KnownNode {
        KnownNode {
            node_id: node_id.into(),
            host: host.into(),
            iroh_port: 11204,
            ssh: Some(format!("admin@{host}")),
        }
    }

    #[test]
    fn load_of_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let known = KnownNodes::load(&dir.path().join("cluster.toml")).unwrap();

        assert!(known.nodes.is_empty());
        assert_eq!(known.cluster_id().unwrap(), None);
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client").join("cluster.toml");
        let mut known = KnownNodes::default();
        known.add(CLUSTER, node("a", "server1")).unwrap();
        known.add(CLUSTER, node("b", "server2")).unwrap();

        known.save(&path).unwrap();

        let loaded = KnownNodes::load(&path).unwrap();
        assert_eq!(loaded, known);
        assert_eq!(loaded.cluster_id().unwrap(), Some(CLUSTER));
    }

    #[test]
    fn add_replaces_the_same_node_id() {
        let mut known = KnownNodes::default();
        known.add(CLUSTER, node("a", "old-host")).unwrap();
        known.add(CLUSTER, node("a", "new-host")).unwrap();

        assert_eq!(known.nodes, vec![node("a", "new-host")]);
    }

    #[test]
    fn add_replaces_the_same_address() {
        let mut known = KnownNodes::default();
        known.add(CLUSTER, node("old-id", "server1")).unwrap();
        known.add(CLUSTER, node("new-id", "server1")).unwrap();

        assert_eq!(known.nodes, vec![node("new-id", "server1")]);
    }

    #[test]
    fn remove_forgets_a_node() {
        let mut known = KnownNodes::default();
        known.add(CLUSTER, node("a", "server1")).unwrap();
        known.add(CLUSTER, node("b", "server2")).unwrap();

        assert!(known.remove("a"));
        assert!(!known.remove("a"));
        assert_eq!(known.nodes, vec![node("b", "server2")]);
    }

    #[test]
    fn add_rejects_a_node_of_another_cluster() {
        let mut known = KnownNodes::default();
        known.add(CLUSTER, node("a", "server1")).unwrap();

        let error = known
            .add(ClusterId::from_bytes([4; 16]), node("b", "server2"))
            .unwrap_err();

        assert!(error.to_string().contains("another cluster file"));
        assert_eq!(known.nodes, vec![node("a", "server1")]);
    }
}
