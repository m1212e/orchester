//! Giving up a node that runs orchester-os (D19.10): an admin's signed
//! request makes it destroy its data once it was removed from the cluster.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use helper::{HelperRequest, HelperResponse};
use iroh::PublicKey;

use crate::cluster_id::ClusterId;
use crate::gossip::{Topic, messages::HealthMessage};
use crate::node::Node;
use crate::power::wake::ensure_current;
use crate::signed::{ResetClaims, Statement};
use crate::upgrade::now_secs;

/// Until when, in unix seconds, this node resets itself if it is removed.
#[derive(Debug, Clone, Default)]
pub(crate) struct PendingReset(Arc<Mutex<Option<u64>>>);

impl PendingReset {
    fn accept(&self, expires_at: u64) {
        *self.0.lock().expect("reset lock is not poisoned") = Some(expires_at);
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.is_pending_at(now_secs())
    }

    fn is_pending_at(&self, now: u64) -> bool {
        let expires_at = *self.0.lock().expect("reset lock is not poisoned");
        expires_at.is_some_and(|expires_at| now <= expires_at)
    }

    /// Notes a reset request, unless [`verify`] refuses it. Returns whether
    /// it did.
    fn request(&self, statement: &[u8], check: &ResetCheck<'_>) -> bool {
        match verify(statement, check) {
            Ok(claims) => {
                tracing::warn!("an admin gives this node up: it resets itself once it is removed");
                self.accept(claims.expires_at);
                true
            }
            Err(e) => {
                tracing::debug!(error = %e, "ignoring a reset request");
                false
            }
        }
    }
}

/// What a reset request is checked against.
struct ResetCheck<'a> {
    root: &'a ssh_key::PublicKey,
    revoked: &'a BTreeSet<Vec<u8>>,
    cluster_id: ClusterId,
    own: PublicKey,
    now: u64,
}

/// The claims of a reset request for this node: signed by the root key or
/// endorsed by a key with the `remove-node` right, and valid for at most 5
/// more minutes.
fn verify(statement: &[u8], check: &ResetCheck<'_>) -> anyhow::Result<ResetClaims> {
    let statement: Statement<ResetClaims> =
        postcard::from_bytes(statement).map_err(|_| anyhow::anyhow!("not a reset request"))?;
    let claims = statement.verify(
        std::slice::from_ref(check.root),
        "remove-node",
        check.revoked,
    )?;
    anyhow::ensure!(
        claims.cluster_id == check.cluster_id,
        "it is for another cluster"
    );
    anyhow::ensure!(
        claims.node == *check.own.as_bytes(),
        "it is for another node"
    );
    ensure_current(claims.expires_at, check.now)?;
    Ok(claims)
}

/// Passes a reset request on to the members and notes it if it names this
/// node.
pub(crate) async fn request(node: &Node, statement: Vec<u8>) {
    note(node, &statement);
    let message = HealthMessage::Reset { statement };
    if let Err(e) = node
        .topics
        .broadcast(Topic::Health, message.to_bytes())
        .await
    {
        tracing::debug!(error = %e, "could not pass the reset request on");
    }
}

/// Notes a reset request that names this node.
pub(crate) fn note(node: &Node, statement: &[u8]) {
    let snapshot = node.state.snapshot();
    node.reset.request(
        statement,
        &ResetCheck {
            root: &node.registry.root_key(),
            revoked: &snapshot.revoked_ids,
            cluster_id: node.cluster_id,
            own: node.endpoint.id(),
            now: now_secs(),
        },
    );
}

/// Destroys this node's data and powers it off, if an admin asked for that.
/// Only for a node that was just removed.
pub(crate) async fn after_removal(pending: &PendingReset) {
    if !pending.is_pending() {
        return;
    }
    tracing::warn!("destroying this node's data");
    match helper::request(Path::new(helper::SOCKET), &HelperRequest::ResetSystem).await {
        Ok(HelperResponse::Done) => {}
        Ok(other) => tracing::error!(answer = ?other, "could not reset this node"),
        Err(e) => tracing::error!(error = %e, "could not reset this node"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signed::{Endorsed, Signed, test_root_key, tests::delegated};

    const NOW: u64 = 2_000_000_000;

    #[test]
    fn a_reset_without_a_valid_statement_is_ignored() {
        let root = test_root_key();
        let id = || iroh::SecretKey::generate().public();
        let (own, other) = (id(), id());
        let cluster_id = ClusterId::founded_by(other);
        let claims = |node: PublicKey, expires_at| ResetClaims {
            cluster_id,
            node: *node.as_bytes(),
            expires_at,
        };
        let encode = |statement: &Statement<ResetClaims>| postcard::to_stdvec(statement).unwrap();
        let signed = |claims: &ResetClaims| encode(&Statement::Root(Signed::sign(&root, claims)));
        let endorsed = |right: &str| {
            let code = format!("right(\"{right}\");\nall_spaces(true);");
            let (key, token) = delegated(&root, &code);
            let claims = claims(own, NOW + 60);
            encode(&Statement::Endorsed(Endorsed::sign(&key, token, &claims)))
        };
        let revoked = BTreeSet::new();
        let check = ResetCheck {
            root: root.public_key(),
            revoked: &revoked,
            cluster_id,
            own,
            now: NOW,
        };

        let other_cluster = ResetClaims {
            cluster_id: ClusterId::founded_by(own),
            ..claims(own, NOW + 60)
        };
        let by_another_root = Signed::sign(&test_root_key(), &claims(own, NOW + 60));
        for (what, statement) in [
            ("not a statement", b"nonsense".to_vec()),
            ("another right", endorsed("nodes")),
            ("another root", encode(&Statement::Root(by_another_root))),
            ("another cluster", signed(&other_cluster)),
            ("another node", signed(&claims(other, NOW + 60))),
            ("expired", signed(&claims(own, NOW - 1))),
            ("too far ahead", signed(&claims(own, NOW + 600))),
        ] {
            let pending = PendingReset::default();
            assert!(!pending.request(&statement, &check), "{what}");
            assert!(!pending.is_pending_at(NOW), "{what}");
        }

        for statement in [signed(&claims(own, NOW + 60)), endorsed("remove-node")] {
            let pending = PendingReset::default();
            assert!(pending.request(&statement, &check));
            assert!(pending.is_pending_at(NOW + 60));
            // The admin did not go through with it.
            assert!(!pending.is_pending_at(NOW + 61));
        }
    }
}
