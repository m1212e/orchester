//! A node a command asks, however it is reached: the daemon on this
//! machine, a node over SSH, or one over iroh. A command written against
//! this works the same over all three.

use anyhow::Context;
use daemon::client::IrohClient;
use daemon::control;
use orchester_config::AppConfig;
use std::path::PathBuf;
use types::{ControlRequest, ControlResponse};

use crate::iroh_client;
use crate::known_nodes::{self, KnownNodes};
use crate::remote::{Remote, TargetArgs, on_any_node};
use crate::root_key::RootKeyArgs;

pub(crate) enum Connection {
    Local(PathBuf),
    Ssh(Remote),
    Iroh(Box<IrohClient>),
}

impl Connection {
    /// The node `target` names, else the first of the cluster file that
    /// answers.
    pub(crate) async fn open(
        target: &TargetArgs,
        root_key: &RootKeyArgs,
        config: &AppConfig,
    ) -> anyhow::Result<Self> {
        if target.local {
            return Ok(Self::Local(config.control_socket_path()));
        }
        let (_, known) = known_nodes::load_in_use(config)?;
        if target.iroh {
            let signer = root_key.resolve(config)?;
            let client = iroh_client::connect_any(config, &known, None, &signer).await?;
            return Ok(Self::Iroh(Box::new(client)));
        }
        let name = on_any_node(target, &known, None, |remote| {
            remote.ask(&ControlRequest::NodeInfo)?;
            Ok(remote.target().to_owned())
        })?;
        Ok(Self::Ssh(Remote::new(&name, &target.remote)?))
    }

    /// The node with the id `node`, reached the way `target` says.
    pub(crate) async fn open_node(
        node: &[u8; 32],
        target: &TargetArgs,
        root_key: &RootKeyArgs,
        config: &AppConfig,
    ) -> anyhow::Result<Self> {
        let node = iroh::PublicKey::from_bytes(node)?;
        if target.local {
            let socket = config.control_socket_path();
            let here = control::node_info(&socket).await?.node_id;
            anyhow::ensure!(
                here == node,
                "That is on node {node}, not on this one. Run the command there."
            );
            return Ok(Self::Local(socket));
        }
        let (_, known) = known_nodes::load_in_use(config)?;
        let entry = known_node(&known, &node.to_string())?;
        if target.iroh {
            let cluster_id = known.cluster_id()?.context(
                "The cluster file names no cluster. Add a node with `orchester discover`.",
            )?;
            let signer = root_key.resolve(config)?;
            let client = iroh_client::connect(config, entry, cluster_id, &signer).await?;
            return Ok(Self::Iroh(Box::new(client)));
        }
        let ssh = entry.ssh.as_deref().with_context(|| {
            format!(
                "The cluster file has no SSH target for node {node}. Use --iroh, or run this command with --local on that node."
            )
        })?;
        Ok(Self::Ssh(Remote::new(ssh, &target.remote)?))
    }

    /// Sends a request; the node's `Error` becomes an error.
    pub(crate) async fn ask(&self, request: &ControlRequest) -> anyhow::Result<ControlResponse> {
        let response = match self {
            Self::Local(socket) => control::request(socket, request).await?,
            Self::Ssh(remote) => remote.ask(request)?,
            Self::Iroh(client) => client.request(request).await?,
        };
        match response {
            ControlResponse::Error { message } => Err(anyhow::anyhow!(message)),
            response => Ok(response),
        }
    }

    pub(crate) async fn close(self) {
        if let Self::Iroh(client) = self {
            client.close().await;
        }
    }
}

/// The node of the cluster file with this id.
pub(crate) fn known_node<'a>(
    known: &'a KnownNodes,
    node: &str,
) -> anyhow::Result<&'a known_nodes::KnownNode> {
    known
        .nodes
        .iter()
        .find(|known| known.node_id == node)
        .with_context(|| {
            format!("Node {node} is not in the cluster file. Add it with `orchester discover`.")
        })
}

/// An answer to another question than the one asked.
pub(crate) fn unexpected<T>(response: ControlResponse) -> anyhow::Result<T> {
    anyhow::bail!("Unexpected answer from the node: {response:?}")
}
