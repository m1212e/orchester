//! Asking the helper.

use crate::protocol::{HelperRequest, HelperResponse, MAX_MESSAGE_BYTES};
use anyhow::Context;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// Sends one request to the helper listening on `socket` and returns its
/// (first) response.
pub async fn request(socket: &Path, request: &HelperRequest) -> anyhow::Result<HelperResponse> {
    let mut responses = Responses::open(socket, request).await?;
    responses
        .next()
        .await?
        .context("The helper closed the connection without answering")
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
