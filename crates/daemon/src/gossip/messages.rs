//! Payloads of the gossip topics. Each is a postcard enum that only grows at
//! the end (Q9).

use serde::{Deserialize, Serialize};

/// What goes on `orchester/ops` (D2.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum OpsMessage {
    /// This node wrote the operation with this hash into the state document.
    Announce { hash: [u8; 32] },
}

impl OpsMessage {
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("an ops message encodes")
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }
}
