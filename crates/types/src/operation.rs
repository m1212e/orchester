use serde::{Deserialize, Serialize};

/// An earlier form of the envelope in orchester.md §7 for cluster-state mutations. This is
/// a fields-only stub — signing and verification are not implemented (see
/// orchester.md §23, phase D4) and nothing in this module produces or checks one yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedOperation {
    pub schema_version: u16,
    pub payload: Vec<u8>,
    pub key_fingerprint: String,
    pub signature: Vec<u8>,
    pub timestamp: u64,
}
