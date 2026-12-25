//! What a primary and the nodes with the other copies say to each other: a
//! length in 4 bytes, then the message in postcard.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::Position;

/// The part of a disk that is compared and copied at once.
pub const CHUNK: u64 = 1 << 20;
/// The largest message: a chunk and what is around it.
const MAX_MESSAGE: usize = (CHUNK as usize) + 4096;

/// A primary to a node with a copy. Only grows at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToReplica {
    Hello {
        epoch: u64,
        size_bytes: u64,
    },
    /// The copy continues where it is.
    Continue,
    /// The copy becomes what the primary has: every part is compared.
    Fill,
    Write {
        seq: u64,
        offset: u64,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    /// Whether the part is the same; `Want` if not.
    Compare {
        offset: u64,
        len: u64,
        hash: [u8; 32],
    },
    /// The part is empty.
    Zero {
        offset: u64,
        len: u64,
    },
    /// The contents of a part the copy wanted.
    Data {
        offset: u64,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    /// Everything up to `seq` has to be on disk.
    Flush {
        seq: u64,
    },
}

/// The answers. Only grows at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromReplica {
    /// Where the copy stands, if it is whole.
    Welcome {
        position: Option<Position>,
    },
    /// There is a later primary.
    Refused {
        epoch: u64,
    },
    Same {
        offset: u64,
    },
    Want {
        offset: u64,
    },
    Flushed {
        seq: u64,
    },
}

pub async fn send(
    to: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> anyhow::Result<()> {
    let mut bytes = vec![0; 4];
    bytes = postcard::to_extend(message, bytes)?;
    let len = u32::try_from(bytes.len() - 4)?;
    bytes[..4].copy_from_slice(&len.to_le_bytes());
    to.write_all(&bytes).await?;
    Ok(())
}

pub async fn receive<T: DeserializeOwned>(
    from: &mut (impl AsyncRead + Unpin),
) -> anyhow::Result<T> {
    let len = from.read_u32_le().await? as usize;
    anyhow::ensure!(len <= MAX_MESSAGE, "a message of {len} bytes is too long");
    let mut bytes = vec![0; len];
    from.read_exact(&mut bytes).await?;
    Ok(postcard::from_bytes(&bytes)?)
}
