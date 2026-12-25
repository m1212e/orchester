//! The helper's socket: who may connect, and how requests are read and
//! answered.

use crate::config::HelperConfig;
use crate::protocol::{HelperContainerId, HelperRequest, HelperResponse, MAX_MESSAGE_BYTES};
use anyhow::Context;
use std::future::Future;
use std::io::ErrorKind;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

/// How long a client may take to send its request.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Answers the requests of the configured user: sends one response, or
/// several (`Logs`), on `responses`. A send fails once the client is gone.
pub trait Handler: Clone + Send + Sync + 'static {
    fn handle(
        &self,
        request: HelperRequest,
        responses: mpsc::Sender<HelperResponse>,
    ) -> impl Future<Output = ()> + Send;

    /// The daemon's end of the socket of a new session.
    fn session(
        &self,
        id: HelperContainerId,
        kind: types::SessionKind,
    ) -> impl Future<Output = anyhow::Result<UnixStream>> + Send {
        let _ = kind;
        async move { anyhow::bail!("there are no sessions with {id} here") }
    }
}

/// Listens on `socket` until the task is dropped or accepting fails.
///
/// Creates the socket's directory (0755) and the socket (0660); as root,
/// the socket belongs to root and the configured user's primary group.
/// Connections from any uid but the configured one are closed unanswered.
pub async fn serve(
    socket: &Path,
    config: HelperConfig,
    handler: impl Handler,
) -> anyhow::Result<()> {
    let listener = listen(socket, &config)?;
    tracing::info!(socket = %socket.display(), user = %config.user, "helper listening");
    loop {
        let (stream, _) = listener.accept().await?;
        let handler = handler.clone();
        let uid = config.uid;
        tokio::spawn(async move {
            if let Err(e) = connection(stream, uid, &handler).await {
                tracing::warn!(error = %e, "helper request failed");
            }
        });
    }
}

fn listen(socket: &Path, config: &HelperConfig) -> anyhow::Result<UnixListener> {
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create {}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    }
    // A leftover socket from a helper that did not shut down cleanly.
    match std::fs::remove_file(socket) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let listener = UnixListener::bind(socket)
        .with_context(|| format!("Failed to listen on {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o660))?;
    if crate::running_as_root() {
        let group = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(config.uid))?
            .with_context(|| format!("There is no user with uid {}", config.uid))?
            .gid;
        std::os::unix::fs::chown(socket, Some(0), Some(group.as_raw()))?;
    }
    Ok(listener)
}

async fn connection(
    mut stream: UnixStream,
    uid: u32,
    handler: &impl Handler,
) -> anyhow::Result<()> {
    let peer = nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::PeerCredentials)?;
    if peer.uid() != uid {
        tracing::warn!(
            uid = peer.uid(),
            pid = peer.pid(),
            "refused a helper connection from another user"
        );
        return Ok(());
    }

    let mut bytes = Vec::new();
    tokio::time::timeout(
        READ_TIMEOUT,
        (&mut stream)
            .take(MAX_MESSAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes),
    )
    .await
    .map_err(|_| anyhow::anyhow!("helper request timed out"))??;
    let request = if bytes.len() > MAX_MESSAGE_BYTES {
        Err("helper request larger than 1 MiB".to_string())
    } else {
        // A request this helper does not know comes from a newer daemon.
        postcard::from_bytes(&bytes).map_err(|e| {
            format!("The helper does not understand this request ({e}); upgrade it with `sudo orchester helper install`")
        })
    };
    let request = match request {
        Ok(request) => request,
        Err(message) => return send(&mut stream, &HelperResponse::Error { message }).await,
    };
    // The socket travels next to the response, which a handler's channel
    // cannot carry (D11.2).
    if let HelperRequest::BindPort {
        address,
        port,
        protocol,
    } = request
    {
        return match crate::net::bind_port(address, port, protocol) {
            Ok(socket) => {
                tracing::info!(%address, port, ?protocol, "bound a port for the daemon");
                send_with_fd(&stream, &HelperResponse::Socket, socket.as_fd()).await
            }
            Err(e) => {
                let message = format!("{e:#}");
                send(&mut stream, &HelperResponse::Error { message }).await
            }
        };
    }

    if let HelperRequest::Session { id, kind } = request {
        return match handler.session(id, kind).await {
            Ok(session) => send_with_fd(&stream, &HelperResponse::Socket, session.as_fd()).await,
            Err(e) => {
                let message = format!("{e:#}");
                send(&mut stream, &HelperResponse::Error { message }).await
            }
        };
    }

    let (responses, mut outgoing) = mpsc::channel(16);
    let writer = async {
        while let Some(response) = outgoing.recv().await {
            send(&mut stream, &response).await?;
        }
        anyhow::Ok(())
    };
    // When the writer fails (the client left), `outgoing` is dropped and the
    // handler's next send fails.
    let ((), written) = tokio::join!(handler.handle(request, responses), writer);
    written
}

/// Writes one framed response.
pub(crate) async fn send(stream: &mut UnixStream, response: &HelperResponse) -> anyhow::Result<()> {
    let bytes = postcard::to_allocvec(response)?;
    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

/// Writes one framed response with `fd` attached (`SCM_RIGHTS`).
pub(crate) async fn send_with_fd(
    stream: &UnixStream,
    response: &HelperResponse,
    fd: std::os::fd::BorrowedFd<'_>,
) -> anyhow::Result<()> {
    use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};
    use std::os::fd::AsRawFd;
    let bytes = postcard::to_allocvec(response)?;
    let mut frame = (bytes.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&bytes);
    let fds = [fd.as_raw_fd()];
    loop {
        stream.writable().await?;
        let sent = stream.try_io(tokio::io::Interest::WRITABLE, || {
            sendmsg::<()>(
                stream.as_raw_fd(),
                &[std::io::IoSlice::new(&frame)],
                &[ControlMessage::ScmRights(&fds)],
                MsgFlags::empty(),
                None,
            )
            .map_err(std::io::Error::from)
        });
        match sent {
            Ok(written) => {
                anyhow::ensure!(
                    written == frame.len(),
                    "the helper's response was cut short"
                );
                return Ok(());
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::request;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::net::UnixStream;

    #[derive(Clone)]
    struct VersionOnly;

    impl Handler for VersionOnly {
        async fn handle(&self, request: HelperRequest, responses: mpsc::Sender<HelperResponse>) {
            let response = match request {
                HelperRequest::Version => HelperResponse::Version {
                    version: crate::VERSION.into(),
                },
                _ => HelperResponse::Error {
                    message: "not here".into(),
                },
            };
            let _ = responses.send(response).await;
        }
    }

    fn config(uid: u32) -> HelperConfig {
        HelperConfig {
            user: "test".into(),
            uid,
            root_key: String::new(),
            ip: None,
            nft: None,
            mkfs_ext4: None,
            resize2fs: None,
            host_paths: Vec::new(),
            journalctl: None,
        }
    }

    fn my_uid() -> u32 {
        nix::unistd::geteuid().as_raw()
    }

    /// Starts the helper on a socket in a fresh directory below `dir`.
    async fn start(dir: &Path, uid: u32) -> std::path::PathBuf {
        let socket = dir.join("run").join("helper.sock");
        let path = socket.clone();
        tokio::spawn(async move { serve(&path, config(uid), VersionOnly).await });
        for _ in 0..100 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        socket
    }

    #[tokio::test]
    async fn answers_version_to_the_configured_uid() {
        let dir = tempfile::tempdir().unwrap();
        let socket = start(dir.path(), my_uid()).await;

        let response = request(&socket, &HelperRequest::Version).await.unwrap();

        assert_eq!(
            response,
            HelperResponse::Version {
                version: env!("CARGO_PKG_VERSION").into()
            }
        );
    }

    #[tokio::test]
    async fn refuses_a_peer_with_another_uid() {
        let dir = tempfile::tempdir().unwrap();
        let socket = start(dir.path(), my_uid() + 1).await;

        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let mut bytes = Vec::new();
        // The helper closes the connection without reading the request.
        let read = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut bytes))
            .await
            .expect("the helper closes the connection");
        assert!(
            read.is_err() || bytes.is_empty(),
            "got a response: {bytes:?}"
        );
        assert!(request(&socket, &HelperRequest::Version).await.is_err());
    }
}
