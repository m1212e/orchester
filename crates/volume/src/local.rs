//! What the process that serves a volume and its node's daemon say to each
//! other, over a Unix socket that belongs to the daemon's user. The process
//! outlives the daemon, also one that is replaced by a newer version, so
//! the messages only grow at their ends.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use crate::primary::{Cluster, Copies};
use crate::state::Refusal;
use crate::{Change, NodeId, VolumeState, wire};

/// `<space>/<container>/<replica>/<name>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct VolumeId(pub String);

/// The first message of each connection to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToDaemon {
    /// The process serves the volume, or is about to, as long as the
    /// connection lasts. Answered with `Serve`s; the process then sends its
    /// `Copies` from time to time.
    Serving { volume: VolumeId },
    /// Answered with `Connected`; what follows is for the copy on `node`.
    Connect { volume: VolumeId, node: NodeId },
    /// Answered with `Changed`. The daemon says itself which node it is and
    /// whether the last primary is gone.
    Change { volume: VolumeId, change: Change },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromDaemon {
    /// The nodes that should have a copy. Sent again when that changes.
    Serve {
        node: NodeId,
        wanted: BTreeSet<NodeId>,
    },
    Connected,
    Changed(Result<VolumeState, Refusal>),
    Failed {
        message: String,
    },
}

/// The cluster by way of the daemon that listens on `socket`.
pub struct Daemon {
    pub socket: PathBuf,
    pub volume: VolumeId,
}

impl Daemon {
    /// Opens a connection with `first` and returns the first answer.
    async fn ask(&self, first: &ToDaemon) -> anyhow::Result<(FromDaemon, UnixStream)> {
        let mut stream = connect(&self.socket).await?;
        wire::send(&mut stream, first).await?;
        match wire::receive(&mut stream).await? {
            FromDaemon::Failed { message } => anyhow::bail!(message),
            answer => Ok((answer, stream)),
        }
    }

    /// Tells the daemon that this process serves the volume.
    pub async fn serving(&self) -> anyhow::Result<Serving> {
        let first = ToDaemon::Serving {
            volume: self.volume.clone(),
        };
        match self.ask(&first).await? {
            (FromDaemon::Serve { node, wanted }, stream) => Ok(Serving {
                node,
                wanted,
                stream,
            }),
            (other, _) => anyhow::bail!("unexpected answer: {other:?}"),
        }
    }
}

async fn connect(socket: &Path) -> anyhow::Result<UnixStream> {
    use anyhow::Context;
    tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(socket))
        .await?
        .with_context(|| format!("The daemon does not listen on {}", socket.display()))
}

/// The connection of a process that serves a volume.
pub struct Serving {
    pub node: NodeId,
    pub wanted: BTreeSet<NodeId>,
    stream: UnixStream,
}

impl Serving {
    /// Passes what the daemon says to `wanted`, and `copies` to the daemon
    /// when they change, until the connection breaks.
    pub async fn run(
        self,
        mut wanted: impl FnMut(BTreeSet<NodeId>),
        copies: impl Fn() -> Copies,
    ) -> anyhow::Result<()> {
        wanted(self.wanted);
        let (mut read, mut write) = self.stream.into_split();
        let receive = async {
            loop {
                match wire::receive(&mut read).await? {
                    FromDaemon::Serve { wanted: nodes, .. } => wanted(nodes),
                    other => anyhow::bail!("unexpected answer: {other:?}"),
                }
            }
        };
        let report = async {
            let mut reported = None;
            loop {
                let now = copies();
                if reported.as_ref() != Some(&now) {
                    wire::send(&mut write, &now).await?;
                    reported = Some(now);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        tokio::select! {
            result = receive => result,
            result = report => result,
        }
    }
}

impl Cluster for Daemon {
    type Read = OwnedReadHalf;
    type Write = OwnedWriteHalf;

    async fn connect(&self, node: NodeId) -> anyhow::Result<(Self::Read, Self::Write)> {
        let first = ToDaemon::Connect {
            volume: self.volume.clone(),
            node,
        };
        match self.ask(&first).await? {
            (FromDaemon::Connected, stream) => Ok(stream.into_split()),
            (other, _) => anyhow::bail!("unexpected answer: {other:?}"),
        }
    }

    async fn change(&self, change: Change) -> anyhow::Result<Result<VolumeState, Refusal>> {
        let first = ToDaemon::Change {
            volume: self.volume.clone(),
            change,
        };
        match self.ask(&first).await? {
            (FromDaemon::Changed(result), _) => Ok(result),
            (other, _) => anyhow::bail!("unexpected answer: {other:?}"),
        }
    }
}

/// Passes bytes between two connections until one of them ends.
pub async fn join(
    one: (impl AsyncRead + Unpin, impl AsyncWrite + Unpin),
    other: (impl AsyncRead + Unpin, impl AsyncWrite + Unpin),
) {
    let ((mut one_read, mut one_write), (mut other_read, mut other_write)) = (one, other);
    tokio::select! {
        _ = tokio::io::copy(&mut one_read, &mut other_write) => {}
        _ = tokio::io::copy(&mut other_read, &mut one_write) => {}
    }
}
