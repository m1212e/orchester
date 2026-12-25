//! Asking the helper.

use crate::protocol::{HelperRequest, HelperResponse, MAX_MESSAGE_BYTES};
use anyhow::Context;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// Sends one request to the helper listening on `socket` and returns its
/// (first) response. Fails when none comes in time, as with a containerd
/// that hangs.
pub async fn request(socket: &Path, request: &HelperRequest) -> anyhow::Result<HelperResponse> {
    let limit = time_limit(request);
    let answer = async {
        let mut responses = Responses::open(socket, request).await?;
        responses
            .next()
            .await?
            .context("The helper closed the connection without answering")
    };
    tokio::time::timeout(limit, answer)
        .await
        .map_err(|_| anyhow::anyhow!("The helper did not answer within {} s", limit.as_secs()))?
}

/// How long a request may take: a pull depends on the network and the
/// image, a stop on the time the container gets.
fn time_limit(request: &HelperRequest) -> Duration {
    const USUAL: Duration = Duration::from_secs(60);
    match request {
        // Creating a container may pull the image into its namespace, and
        // copy the data of a volume that is replicated from now on.
        // A new system is about 500 MB to write.
        HelperRequest::PullImage { .. }
        | HelperRequest::PullPrivateImage { .. }
        | HelperRequest::CreateContainer { .. }
        | HelperRequest::CreateWithMounts { .. }
        | HelperRequest::InstallSystem { .. } => Duration::from_secs(30 * 60),
        HelperRequest::Stop { timeout_secs, .. } => {
            USUAL + Duration::from_secs((*timeout_secs).into())
        }
        _ => USUAL,
    }
}

/// The responses to one request, read one after the other.
pub struct Responses {
    stream: UnixStream,
}

impl Responses {
    /// Sends `request` to the helper listening on `socket`.
    pub async fn open(socket: &Path, request: &HelperRequest) -> anyhow::Result<Self> {
        let mut stream = UnixStream::connect(socket).await.with_context(|| {
            format!(
                "Could not reach the orchester helper at {}. Install it with `sudo orchester helper install --user $USER`.",
                socket.display()
            )
        })?;
        stream.write_all(&postcard::to_allocvec(request)?).await?;
        // Closing our side tells the helper the request is complete.
        stream.shutdown().await?;
        Ok(Self { stream })
    }

    /// The next response, or `None` once the helper closed the connection.
    pub async fn next(&mut self) -> anyhow::Result<Option<HelperResponse>> {
        let mut length = [0u8; 4];
        match self.stream.read_exact(&mut length).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let length = u32::from_be_bytes(length) as usize;
        anyhow::ensure!(
            length <= MAX_MESSAGE_BYTES,
            "helper response larger than 1 MiB"
        );
        let mut bytes = vec![0; length];
        self.stream.read_exact(&mut bytes).await?;
        Ok(Some(postcard::from_bytes(&bytes)?))
    }
}

/// Asks the helper on `socket` to bind `port` on `address` (D11.2) and
/// returns the socket it passed back.
pub async fn bind_port(
    socket: &Path,
    address: std::net::Ipv4Addr,
    port: u16,
    protocol: crate::protocol::Protocol,
) -> anyhow::Result<std::os::fd::OwnedFd> {
    let request = HelperRequest::BindPort {
        address,
        port,
        protocol,
    };
    request_socket(socket, &request).await
}

/// Opens a session with a container and returns the socket that carries it.
pub async fn open_session(
    socket: &Path,
    id: crate::protocol::HelperContainerId,
    kind: types::SessionKind,
) -> anyhow::Result<UnixStream> {
    let session = request_socket(socket, &HelperRequest::Session { id, kind }).await?;
    let session = std::os::unix::net::UnixStream::from(session);
    session.set_nonblocking(true)?;
    Ok(UnixStream::from_std(session)?)
}

/// Sends a request that is answered with a socket.
async fn request_socket(
    socket: &Path,
    request: &HelperRequest,
) -> anyhow::Result<std::os::fd::OwnedFd> {
    use nix::sys::socket::{ControlMessageOwned, MsgFlags, recvmsg};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    #[cfg(target_os = "linux")]
    let flags = MsgFlags::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = MsgFlags::empty();
    let Responses { stream } = Responses::open(socket, request).await?;
    let mut bytes = Vec::new();
    let mut passed: Option<OwnedFd> = None;
    let length = loop {
        if bytes.len() >= 4 {
            let length = u32::from_be_bytes(bytes[..4].try_into().expect("4 bytes")) as usize;
            anyhow::ensure!(
                length <= MAX_MESSAGE_BYTES,
                "helper response larger than 1 MiB"
            );
            if bytes.len() >= 4 + length {
                break length;
            }
        }
        stream.readable().await?;
        let mut buffer = [0u8; 4096];
        let received = stream.try_io(tokio::io::Interest::READABLE, || {
            let mut iov = [std::io::IoSliceMut::new(&mut buffer)];
            let mut space = nix::cmsg_space!([RawFd; 1]);
            let message = recvmsg::<()>(stream.as_raw_fd(), &mut iov, Some(&mut space), flags)
                .map_err(std::io::Error::from)?;
            let mut fds = Vec::new();
            for control in message.cmsgs().map_err(std::io::Error::from)? {
                if let ControlMessageOwned::ScmRights(received) = control {
                    fds.extend(received);
                }
            }
            Ok((message.bytes, fds))
        });
        match received {
            Ok((read, fds)) => {
                for fd in fds {
                    // SAFETY: the kernel just installed `fd` in this process
                    // for this message; nothing else owns it.
                    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
                    passed.get_or_insert(fd);
                }
                anyhow::ensure!(
                    read > 0,
                    "The helper closed the connection without answering"
                );
                bytes.extend_from_slice(&buffer[..read]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e.into()),
        }
    };
    match postcard::from_bytes(&bytes[4..4 + length])? {
        HelperResponse::Socket => passed.context("The helper passed no socket"),
        HelperResponse::Error { message } => Err(anyhow::anyhow!(message)),
        other => anyhow::bail!("the helper answered {other:?}"),
    }
}
