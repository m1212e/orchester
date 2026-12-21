//! The signed envelope of every gossip message (Q9, D2.2).

use anyhow::Context;
use iroh::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};

use super::Topic;

/// The largest encoded envelope a node sends or reads.
pub(crate) const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// How old a message may be when it arrives.
const MAX_AGE_MS: u64 = 5 * 60 * 1000;
/// How far ahead of the receiver's clock a message may be.
const MAX_AHEAD_MS: u64 = 60 * 1000;

/// A gossip message signed by its sender's node key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct GossipEnvelope {
    pub sender: [u8; 32],
    pub sent_at_ms: u64,
    pub payload: Vec<u8>,
    #[serde(with = "serde_bytes_64")]
    pub signature: [u8; 64],
}

/// What the sender signs: the topic's name, the time and the payload,
/// hashed under orchester's own context.
fn signed_digest(topic: Topic, sent_at_ms: u64, payload: &[u8]) -> [u8; 32] {
    let material = postcard::to_stdvec(&(topic.name(), sent_at_ms, payload))
        .expect("a tuple of a string, a number and bytes encodes");
    blake3::derive_key("orchester gossip v0", &material)
}

// `seal` and `to_bytes` are used by `Topics::broadcast`, from D2.4 on.
#[cfg_attr(not(test), allow(dead_code))]
impl GossipEnvelope {
    pub(crate) fn seal(key: &SecretKey, topic: Topic, payload: Vec<u8>, now_ms: u64) -> Self {
        let signature = key.sign(&signed_digest(topic, now_ms, &payload));
        Self {
            sender: *key.public().as_bytes(),
            sent_at_ms: now_ms,
            payload,
            signature: signature.to_bytes(),
        }
    }

    /// The sender, if the signature is valid for this topic and the message
    /// is fresh.
    pub(crate) fn open(&self, topic: Topic, now_ms: u64) -> anyhow::Result<PublicKey> {
        let sender = PublicKey::from_bytes(&self.sender).context("bad signature")?;
        sender
            .verify(
                &signed_digest(topic, self.sent_at_ms, &self.payload),
                &Signature::from_bytes(&self.signature),
            )
            .map_err(|_| anyhow::anyhow!("bad signature"))?;
        if now_ms.saturating_sub(self.sent_at_ms) > MAX_AGE_MS {
            anyhow::bail!("too old");
        }
        if self.sent_at_ms.saturating_sub(now_ms) > MAX_AHEAD_MS {
            anyhow::bail!("from the future");
        }
        Ok(sender)
    }

    /// Postcard, at most [`MAX_MESSAGE_BYTES`].
    pub(crate) fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        let bytes = postcard::to_stdvec(self)?;
        anyhow::ensure!(
            bytes.len() <= MAX_MESSAGE_BYTES,
            "a gossip message is at most 64 KiB"
        );
        Ok(bytes)
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        anyhow::ensure!(
            bytes.len() <= MAX_MESSAGE_BYTES,
            "a gossip message is at most 64 KiB"
        );
        postcard::from_bytes(bytes).context("not a gossip envelope")
    }
}

/// serde supports arrays up to 32 elements; the signature is 64 bytes.
mod serde_bytes_64 {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(bytes)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
        let bytes: Vec<u8> = Deserialize::deserialize(d)?;
        bytes
            .try_into()
            .map_err(|_| D::Error::custom("a signature is 64 bytes"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster_id::ClusterId;

    const NOW: u64 = 1_800_000_000_000;

    fn key() -> SecretKey {
        SecretKey::from_bytes(&[4; 32])
    }

    #[test]
    fn a_sealed_message_opens_and_names_its_sender() {
        let sealed = GossipEnvelope::seal(&key(), Topic::Health, b"alive".to_vec(), NOW);
        let received = GossipEnvelope::from_bytes(&sealed.to_bytes().unwrap()).unwrap();

        assert_eq!(received.open(Topic::Health, NOW).unwrap(), key().public());
        assert_eq!(received.payload, b"alive");

        let mut tampered = received.clone();
        tampered.payload = b"dead".to_vec();
        assert_eq!(
            tampered.open(Topic::Health, NOW).unwrap_err().to_string(),
            "bad signature"
        );
        let mut forged = received;
        forged.sender = *SecretKey::from_bytes(&[5; 32]).public().as_bytes();
        assert!(forged.open(Topic::Health, NOW).is_err());
    }

    #[test]
    fn a_message_for_another_topic_does_not_open() {
        let sealed = GossipEnvelope::seal(&key(), Topic::Health, b"alive".to_vec(), NOW);

        assert_eq!(
            sealed.open(Topic::Ops, NOW).unwrap_err().to_string(),
            "bad signature"
        );
    }

    #[test]
    fn a_stale_or_future_message_does_not_open() {
        let sealed = GossipEnvelope::seal(&key(), Topic::Dns, Vec::new(), NOW);

        assert!(sealed.open(Topic::Dns, NOW + MAX_AGE_MS).is_ok());
        assert_eq!(
            sealed
                .open(Topic::Dns, NOW + MAX_AGE_MS + 1)
                .unwrap_err()
                .to_string(),
            "too old"
        );
        assert!(sealed.open(Topic::Dns, NOW - MAX_AHEAD_MS).is_ok());
        assert_eq!(
            sealed
                .open(Topic::Dns, NOW - MAX_AHEAD_MS - 1)
                .unwrap_err()
                .to_string(),
            "from the future"
        );
    }

    #[test]
    fn topic_ids_differ_between_clusters() {
        let one = ClusterId::from_bytes([1; 16]);
        let two = ClusterId::from_bytes([2; 16]);

        assert_ne!(Topic::Health.id(one), Topic::Health.id(two));
        assert_eq!(Topic::Health.id(one), Topic::Health.id(one));
        let ids: std::collections::BTreeSet<_> =
            Topic::ALL.iter().map(|topic| topic.id(one)).collect();
        assert_eq!(ids.len(), Topic::ALL.len());
        assert_eq!(Topic::Ops.name(), "orchester/ops");
    }

    #[test]
    fn a_message_larger_than_64_kib_is_refused() {
        let sealed = GossipEnvelope::seal(&key(), Topic::Dns, vec![0; MAX_MESSAGE_BYTES], NOW);

        assert!(sealed.to_bytes().is_err());
        assert!(GossipEnvelope::from_bytes(&vec![0; MAX_MESSAGE_BYTES + 1]).is_err());
    }
}
