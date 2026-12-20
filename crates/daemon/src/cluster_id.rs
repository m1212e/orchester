use db::Db;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

const FOUNDER_CONTEXT: &str = "orchester 2026-11 cluster id from founding node id";

/// Tells clusters apart. Derived from the node id of the node the cluster
/// was initialized on, so two clusters with the same root key still have
/// different ids.
///
/// It also makes the founding node a member: it has no join token, but the
/// root key signs join tokens for this cluster id, which names the founder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterId([u8; 16]);

impl ClusterId {
    /// The id of the cluster initialized on the given node.
    pub fn founded_by(node_id: iroh::PublicKey) -> Self {
        let hash = blake3::derive_key(FOUNDER_CONTEXT, node_id.as_bytes());
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&hash[..16]);
        Self(bytes)
    }

    pub fn is_founder(&self, node_id: iroh::PublicKey) -> bool {
        Self::founded_by(node_id) == *self
    }

    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// The id of the cluster this node belongs to, if it belongs to one.
    pub fn load(db: &Db) -> anyhow::Result<Option<Self>> {
        Ok(db.cluster_id().get()?.map(Self))
    }
}

impl fmt::Display for ClusterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl FromStr for ClusterId {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        let invalid = || anyhow::anyhow!("Invalid cluster id `{text}`");
        if text.len() != 32 || !text.is_ascii() {
            return Err(invalid());
        }

        let mut bytes = [0u8; 16];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).map_err(|_| invalid())?;
        }
        Ok(Self(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::ClusterId;

    use iroh::SecretKey;

    fn node(byte: u8) -> iroh::PublicKey {
        SecretKey::from_bytes(&[byte; 32]).public()
    }

    #[test]
    fn display_then_parse_round_trips() {
        let id = ClusterId::founded_by(node(1));
        assert_eq!(id.to_string().parse::<ClusterId>().unwrap(), id);
    }

    #[test]
    fn clusters_of_different_founders_differ() {
        assert_ne!(
            ClusterId::founded_by(node(1)),
            ClusterId::founded_by(node(2))
        );
    }

    #[test]
    fn only_the_founder_is_the_founder() {
        let id = ClusterId::founded_by(node(1));

        assert!(id.is_founder(node(1)));
        assert!(!id.is_founder(node(2)));
    }

    #[test]
    fn parse_rejects_invalid_text() {
        assert!("abc".parse::<ClusterId>().is_err());
        assert!("zz".repeat(16).parse::<ClusterId>().is_err());
    }
}
