//! A node a command asks, however it is reached: the daemon on this
//! machine, a node over SSH, or one over iroh. A command written against
//! this works the same over all three.

use anyhow::Context;
use daemon::client::IrohClient;
use daemon::control;
use orchester_config::AppConfig;
use std::path::PathBuf;
use tokio::io::{AsyncRead, AsyncWrite};
use types::{ControlRequest, ControlResponse, SessionRequest};
use volume::wire;

use crate::iroh_client;
use crate::known_nodes::{self, KnownNodes};
use crate::remote::{Remote, TargetArgs, on_any_node};
use crate::root_key::{RootKeyArgs, SigningKey};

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
        // Only --iroh needs a key.
        let signer = target.iroh.then(|| root_key.resolve(config)).transpose()?;
        Self::open_as(target, signer.as_ref(), config).await
    }

    /// [`open`](Self::open) with a key that is already picked, which --iroh
    /// needs.
    pub(crate) async fn open_as(
        target: &TargetArgs,
        signer: Option<&SigningKey>,
        config: &AppConfig,
    ) -> anyhow::Result<Self> {
        if target.local {
            return Ok(Self::Local(config.control_socket_path()));
        }
        let (_, known) = known_nodes::load_in_use(config)?;
        if target.iroh {
            let signer = signer.context("--iroh needs a key to sign with")?;
            let client = iroh_client::connect_any(config, &known, None, signer).await?;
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
            let signer = root_key.resolve(config)?;
            let client =
                iroh_client::connect(config, entry, known_cluster(&known)?, &signer).await?;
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

/// A session with a container, on whatever carries it.
pub(crate) struct Session {
    pub(crate) from: Box<dyn AsyncRead + Send + Unpin>,
    pub(crate) to: Box<dyn AsyncWrite + Send + Unpin>,
    carrier: Carrier,
}

/// What has to live as long as the session.
enum Carrier {
    Socket,
    Ssh { _process: tokio::process::Child },
    Iroh(Box<IrohClient>),
}

impl Session {
    /// Opens a session with a replica on `node`, the node it runs on.
    pub(crate) async fn open(
        node: &[u8; 32],
        request: &SessionRequest,
        target: &TargetArgs,
        root_key: &RootKeyArgs,
        config: &AppConfig,
    ) -> anyhow::Result<Self> {
        if target.iroh {
            let (_, known) = known_nodes::load_in_use(config)?;
            let id = iroh::PublicKey::from_bytes(node)?.to_string();
            let signer = root_key.resolve(config)?;
            let entry = known_node(&known, &id)?;
            let client =
                iroh_client::connect_for_sessions(config, entry, known_cluster(&known)?, &signer)
                    .await?;
            let (to, from) = client.open_session(request).await?;
            return Ok(Self {
                from: Box::new(from),
                to: Box::new(to),
                carrier: Carrier::Iroh(Box::new(client)),
            });
        }
        let mut session = match Connection::open_node(node, target, root_key, config).await? {
            Connection::Ssh(remote) => {
                let mut process = remote
                    .session_command()
                    .spawn()
                    .context("Failed to run ssh")?;
                Self {
                    from: Box::new(process.stdout.take().context("ssh has no output")?),
                    to: Box::new(process.stdin.take().context("ssh has no input")?),
                    carrier: Carrier::Ssh { _process: process },
                }
            }
            _ => {
                let (from, to) = connect_here(config).await?.into_split();
                Self {
                    from: Box::new(from),
                    to: Box::new(to),
                    carrier: Carrier::Socket,
                }
            }
        };
        wire::send(&mut session.to, request).await?;
        Ok(session)
    }

    pub(crate) async fn close(self) {
        if let Carrier::Iroh(client) = self.carrier {
            client.close().await;
        }
    }
}

/// Connects to the daemon on this machine for a session.
pub(crate) async fn connect_here(config: &AppConfig) -> anyhow::Result<tokio::net::UnixStream> {
    let socket = config.session_socket_path();
    tokio::net::UnixStream::connect(&socket)
        .await
        .with_context(|| {
            format!(
                "Could not reach the orchester daemon at {}. Is it running?",
                socket.display()
            )
        })
}

fn known_cluster(known: &KnownNodes) -> anyhow::Result<daemon::cluster_id::ClusterId> {
    known
        .cluster_id()?
        .context("The cluster file names no cluster. Add a node with `orchester discover`.")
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
