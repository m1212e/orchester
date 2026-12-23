//! Root key rotation (orchester.md §6, Q6, D4.5): a statement signed by the
//! current root key and countersigned by the new one moves the cluster to
//! the new key. Every node follows the chain of rotations from the root key
//! it was set up with.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use ssh_key::PublicKey;
use state::OpHash;
use std::collections::BTreeSet;

use crate::cluster_id::ClusterId;
use crate::signed::{Claims, Signed};

/// What the old and the new root key both sign.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RootRotationClaims {
    pub cluster_id: ClusterId,
    pub sequence: u64,
    /// The new root key, in OpenSSH format.
    pub new_key: String,
    /// The node ids that stay members.
    pub members: Vec<[u8; 32]>,
    /// The hashes of the operations signed by the old key that stay valid.
    pub keep: Vec<[u8; 32]>,
}

impl Claims for RootRotationClaims {
    const NAMESPACE: &'static str = "orchester-root-rotation";
}

/// The same claims, signed by the old key and by the new key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RootRotation {
    pub by_old: Signed<RootRotationClaims>,
    pub by_new: Signed<RootRotationClaims>,
}

impl RootRotation {
    /// Checks that `current` signed the rotation for this cluster and the new
    /// key it names countersigned the same claims, and returns them.
    pub fn verify(
        &self,
        current: &PublicKey,
        cluster_id: ClusterId,
    ) -> anyhow::Result<RootRotationClaims> {
        let claims = self
            .by_old
            .verify(current)
            .context("The rotation is not signed by the current root key")?;
        if claims.cluster_id != cluster_id {
            anyhow::bail!("The rotation is for another cluster");
        }
        if self.by_old.claim_bytes() != self.by_new.claim_bytes() {
            anyhow::bail!("The two signatures of the rotation sign different claims");
        }
        let new_key = claims.new_key()?;
        self.by_new
            .verify(&new_key)
            .context("The rotation is not countersigned by the new root key")?;
        Ok(claims)
    }

    pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        Ok(postcard::to_stdvec(self)?)
    }

    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        postcard::from_bytes(bytes).context("Not a valid root rotation")
    }

    /// The rotation as one line of text, to pass it over SSH.
    pub fn encode(&self) -> anyhow::Result<String> {
        Ok(data_encoding::BASE64URL_NOPAD.encode(&self.to_bytes()?))
    }

    pub fn decode(text: &str) -> anyhow::Result<Self> {
        let bytes = data_encoding::BASE64URL_NOPAD
            .decode(text.trim().as_bytes())
            .context("Not a valid root rotation")?;
        Self::from_bytes(&bytes)
    }
}

impl RootRotationClaims {
    pub fn new_key(&self) -> anyhow::Result<PublicKey> {
        PublicKey::from_openssh(&self.new_key).context("The rotation names no valid new key")
    }
}

/// A root key that a rotation replaced, with what it signed that stays
/// valid and the members it handed over.
pub type Retired = (PublicKey, BTreeSet<OpHash>, Vec<[u8; 32]>);

/// The root key a node trusts now, and the keys before it.
#[derive(Debug, Clone, PartialEq)]
pub struct RootChain {
    pub current: PublicKey,
    /// Oldest first.
    pub retired: Vec<Retired>,
    /// The sequence of the last rotation followed; 0 without one.
    pub sequence: u64,
    /// The rotations followed, oldest first.
    pub followed: Vec<RootRotation>,
}

impl RootChain {
    /// The members the newest rotation lists, if there was one.
    pub fn members(&self) -> Option<&[[u8; 32]]> {
        self.retired
            .last()
            .map(|(_, _, members)| members.as_slice())
    }

    /// The current key and every retired one.
    pub fn all_keys(&self) -> Vec<PublicKey> {
        let mut keys = vec![self.current.clone()];
        keys.extend(self.retired.iter().map(|(key, _, _)| key.clone()));
        keys
    }
}

/// Follows the rotations from `original`: repeatedly takes the valid
/// rotation from the current key with the lowest sequence above the last one
/// used, until none is left. Invalid rotations are skipped. The lowest, not
/// the highest: once a key was rotated away, a rotation it signs later (with
/// a higher sequence) must not count, or whoever holds a retired key could
/// take the cluster back. Two valid rotations with the same sequence: the
/// one whose encoding sorts first wins, so every node picks the same.
pub fn current_root(
    original: &PublicKey,
    cluster_id: ClusterId,
    rotations: &[RootRotation],
) -> RootChain {
    current_root_after(original, cluster_id, &[], rotations)
}

/// [`current_root`] for a node that followed the rotations `followed`
/// before: it takes these first, and goes on from there. Whoever still
/// holds a key it was led away from could otherwise sign another rotation
/// with the same or a lower sequence and take the node back.
pub fn current_root_after(
    original: &PublicKey,
    cluster_id: ClusterId,
    followed: &[RootRotation],
    rotations: &[RootRotation],
) -> RootChain {
    let mut followed = followed.iter();
    let mut chain = RootChain {
        current: original.clone(),
        retired: Vec::new(),
        sequence: 0,
        followed: Vec::new(),
    };
    loop {
        let candidates = match followed.next() {
            Some(rotation) => std::slice::from_ref(rotation),
            None => rotations,
        };
        let next = candidates
            .iter()
            .filter_map(|rotation| {
                let claims = rotation.verify(&chain.current, cluster_id).ok()?;
                let bytes = rotation.to_bytes().ok()?;
                Some((
                    claims.sequence,
                    bytes,
                    claims.new_key().ok()?,
                    claims,
                    rotation,
                ))
            })
            .filter(|(sequence, ..)| *sequence > chain.sequence)
            .min_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let Some((_, _, new_key, claims, rotation)) = next else {
            return chain;
        };
        let keep = claims.keep.iter().copied().map(OpHash).collect();
        let old = std::mem::replace(&mut chain.current, new_key);
        chain.retired.push((old, keep, claims.members));
        chain.sequence = claims.sequence;
        chain.followed.push(rotation.clone());
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::signed::tests::root_key;
    use ssh_key::PrivateKey;

    pub(crate) fn cluster() -> ClusterId {
        ClusterId::founded_by(iroh::SecretKey::from_bytes(&[3; 32]).public())
    }

    pub(crate) fn claims(
        sequence: u64,
        new: &PrivateKey,
        members: Vec<[u8; 32]>,
        keep: Vec<[u8; 32]>,
    ) -> RootRotationClaims {
        RootRotationClaims {
            cluster_id: cluster(),
            sequence,
            new_key: new.public_key().to_openssh().unwrap(),
            members,
            keep,
        }
    }

    pub(crate) fn rotation(
        old: &PrivateKey,
        new: &PrivateKey,
        claims: &RootRotationClaims,
    ) -> RootRotation {
        RootRotation {
            by_old: Signed::sign(old, claims),
            by_new: Signed::sign(new, claims),
        }
    }

    #[test]
    fn a_rotation_signed_by_both_keys_moves_the_root() {
        let original = root_key();
        let k2 = root_key();
        let rotated = rotation(
            &original,
            &k2,
            &claims(1, &k2, vec![[1; 32]], vec![[9; 32]]),
        );

        let chain = current_root(original.public_key(), cluster(), &[rotated]);

        assert_eq!(chain.current.key_data(), k2.public_key().key_data());
        assert_eq!(chain.retired.len(), 1);
        let (old, keep, members) = &chain.retired[0];
        assert_eq!(old.key_data(), original.public_key().key_data());
        assert_eq!(keep, &BTreeSet::from([OpHash([9; 32])]));
        assert_eq!(members, &vec![[1; 32]]);
        assert_eq!(chain.sequence, 1);
    }

    #[test]
    fn a_rotation_without_the_new_keys_signature_is_ignored() {
        let original = root_key();
        let k2 = root_key();
        let claims = claims(1, &k2, vec![], vec![]);
        // Countersigned by a third key instead of the new one.
        let unsigned = rotation(&original, &root_key(), &claims);
        let other_claims = RootRotation {
            by_old: Signed::sign(&original, &claims),
            by_new: Signed::sign(
                &k2,
                &RootRotationClaims {
                    sequence: 2,
                    ..claims.clone()
                },
            ),
        };

        let chain = current_root(original.public_key(), cluster(), &[unsigned, other_claims]);

        assert_eq!(chain.current.key_data(), original.public_key().key_data());
        assert!(chain.retired.is_empty());
    }

    #[test]
    fn a_rotation_from_a_retired_key_is_ignored() {
        let original = root_key();
        let k2 = root_key();
        let k3 = root_key();
        let to_k2 = rotation(&original, &k2, &claims(1, &k2, vec![], vec![]));
        // Signed later by the retired original key, with a higher sequence.
        let to_k3 = rotation(&original, &k3, &claims(2, &k3, vec![], vec![]));

        let chain = current_root(original.public_key(), cluster(), &[to_k3, to_k2]);

        assert_eq!(chain.current.key_data(), k2.public_key().key_data());
        assert_eq!(chain.retired.len(), 1);
    }

    #[test]
    fn a_followed_rotation_beats_one_that_would_have_won() {
        let original = root_key();
        let k2 = root_key();
        let thief = root_key();
        let good = rotation(&original, &k2, &claims(2, &k2, vec![], vec![]));
        // The holder of the retired key signs another one that comes first.
        let bad = rotation(&original, &thief, &claims(1, &thief, vec![], vec![]));
        let stored = [bad, good.clone()];
        let fresh = current_root(original.public_key(), cluster(), &stored);
        assert_eq!(fresh.current.key_data(), thief.public_key().key_data());

        let chain = current_root_after(
            original.public_key(),
            cluster(),
            std::slice::from_ref(&good),
            &stored,
        );

        assert_eq!(chain.current.key_data(), k2.public_key().key_data());
        assert_eq!(chain.followed, *std::slice::from_ref(&good));
        // It goes on from there.
        let k3 = root_key();
        let next = rotation(&k2, &k3, &claims(3, &k3, vec![], vec![]));
        let chain = current_root_after(
            original.public_key(),
            cluster(),
            std::slice::from_ref(&good),
            &[stored[0].clone(), next.clone()],
        );
        assert_eq!(chain.followed, [good, next]);
    }

    #[test]
    fn two_rotations_chain() {
        let original = root_key();
        let k2 = root_key();
        let k3 = root_key();
        let to_k2 = rotation(&original, &k2, &claims(1, &k2, vec![], vec![]));
        let to_k3 = rotation(&k2, &k3, &claims(2, &k3, vec![[5; 32]], vec![]));

        let chain = current_root(original.public_key(), cluster(), &[to_k3, to_k2]);

        assert_eq!(chain.current.key_data(), k3.public_key().key_data());
        let retired: Vec<_> = chain
            .retired
            .iter()
            .map(|(key, _, _)| key.key_data().clone())
            .collect();
        assert_eq!(
            retired,
            [
                original.public_key().key_data().clone(),
                k2.public_key().key_data().clone()
            ]
        );
        assert_eq!(chain.members(), Some(&[[5; 32]][..]));
        assert_eq!(chain.sequence, 2);
    }
}
