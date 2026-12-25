//! Sessions with the containers of this node (`types::session`), for the
//! CLI on this machine over a socket next to the control socket, and for
//! admins elsewhere over iroh. The helper does the work; the daemon checks
//! who asks and passes the bytes on.

use anyhow::Context;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::task::JoinHandle;
use types::{FromSession, SessionRequest};
use volume::wire;

use crate::client::Access;
use crate::control::Cluster;

/// ALPN of sessions. A client proves itself as over `orchester/client/0`,
/// and then opens a stream for each session.
pub const ALPN: &[u8] = b"orchester/session/0";
/// How long a client may take to say what it wants.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// What a session needs over iroh. Whoever may deploy to a space can run
/// any command in it anyway.
pub(crate) fn access(request: &SessionRequest) -> Access {
    Access::Right {
        right: "deploy",
        space: Some(request.container.space.clone()),
    }
}

pub(crate) async fn receive_request(
    from: &mut (impl AsyncRead + Unpin),
) -> anyhow::Result<SessionRequest> {
    tokio::time::timeout(REQUEST_TIMEOUT, wire::receive(from))
        .await
        .context("The client did not say what it wants in time")?
}

/// Tells the client why there is no session.
pub(crate) async fn refuse(
    to: &mut (impl AsyncWrite + Unpin),
    message: String,
) -> anyhow::Result<()> {
    wire::send(to, &FromSession::Failed { message }).await
}

/// Runs a session until its end, or until the client leaves.
pub(crate) async fn run(
    cluster: &impl Cluster,
    request: &SessionRequest,
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
) -> anyhow::Result<()> {
    let mut session = match cluster.open_session(request).await {
        Ok(session) => session,
        Err(e) => return refuse(to, format!("{e:#}")).await,
    };
    let (mut output, mut input) = session.split();
    tokio::select! {
        copied = tokio::io::copy(&mut output, to) => {
            copied?;
        }
        _ = tokio::io::copy(from, &mut input) => {}
    }
    to.flush().await?;
    Ok(())
}

/// Serves sessions to the user who runs the daemon. Dropping it removes
/// the socket.
pub(crate) struct SessionServer {
    path: PathBuf,
    task: JoinHandle<()>,
}

impl SessionServer {
    pub(crate) fn start(path: &Path, cluster: impl Cluster) -> anyhow::Result<Self> {
        // Left by a daemon that did not shut down cleanly.
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)
            .with_context(|| format!("Failed to listen on {}", path.display()))?;
        std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((mut stream, _)) => {
                        let cluster = cluster.clone();
                        tokio::spawn(async move {
                            let (mut from, mut to) = stream.split();
                            let served = async {
                                let request = receive_request(&mut from).await?;
                                run(&cluster, &request, &mut from, &mut to).await
                            };
                            if let Err(e) = served.await {
                                tracing::debug!("a session ended: {e:#}");
                            }
                        });
                    }
                    Err(e) => tracing::warn!(error = %e, "session socket accept failed"),
                }
            }
        });
        Ok(Self {
            path: path.to_owned(),
            task,
        })
    }
}

impl Drop for SessionServer {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}
