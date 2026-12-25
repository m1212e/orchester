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

/// What goes on `orchester/topology`. Member relays (D2.5) come first;
/// the topology measurements of later phases append their variants.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum TopologyMessage {
    /// The sender runs a relay at `url` and asks the members to confirm
    /// that they reach it.
    RelayProbe {
        url: String,
        quic_port: u16,
        cert_fingerprint: [u8; 32],
    },
    /// The sender reached the relay of `node` at `url`.
    RelayReachable { node: [u8; 32], url: String },
    /// The members the sender reaches directly on the overlay's iroh
    /// path, sent every 10 s (D6.8).
    Reachable { peers: Vec<[u8; 32]> },
}

impl TopologyMessage {
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("a topology message encodes")
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// What goes on `orchester/health` (D9.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum HealthMessage {
    /// The sender is up; its capacity rides along for placement (D8).
    Heartbeat {
        sequence: u64,
        free_memory_mb: u64,
        free_cpu_millicores: u32,
        containers: u32,
    },
    /// Wake the node (D14.5): a member on its subnet sends the magic
    /// packet, or runs its wake hook.
    Wake { node: [u8; 32] },
    /// An admin's signed request that a node sleeps (D14.5): a postcard
    /// `Statement<SleepClaims>`, checked by the node it names.
    Sleep { statement: Vec<u8> },
    /// An admin's signed request that a node destroys its data once it is
    /// removed (D19.10): a postcard `Statement<ResetClaims>`.
    Reset { statement: Vec<u8> },
}

impl HealthMessage {
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("a health message encodes")
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// What goes on `orchester/dns` (D11.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum DnsMessage {
    /// The replicas the sender runs that have an overlay address, sent
    /// every 10 s and on change; replaces the sender's earlier records.
    Records {
        records: Vec<(types::ContainerPath, u32, std::net::Ipv4Addr)>,
    },
}

impl DnsMessage {
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("a dns message encodes")
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }
}
