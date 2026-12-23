//! Which operations the state document keeps (orchester.md Part III
//! "Retention of operations", Q3). Computed from the operation set alone,
//! never from a snapshot, so every node that holds the same set keeps the
//! same operations, and deleting the others never changes the fold.

use std::collections::{BTreeMap, BTreeSet};

use crate::fold::{Candidate, Candidates, candidates};
use crate::{Authority, OpHash, Operation, SignedOperation};

/// Versions kept per object.
pub const KEPT_VERSIONS: usize = 5;

/// How long conflicting and invalid operations are kept, measured in
/// cluster time: before the newest clock of a candidate.
pub const KEPT_REFUSED_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// The operations of `ops` that the state document keeps.
pub fn retained(
    ops: &BTreeMap<OpHash, SignedOperation>,
    authority: &Authority,
) -> BTreeSet<OpHash> {
    let (objects, invalid) = candidates(ops, authority);
    classify(ops, &objects, &invalid).retained
}

/// What retention makes of an operation set.
#[derive(Debug, Default)]
pub(crate) struct Retention {
    pub(crate) retained: BTreeSet<OpHash>,
    /// Losers of a `seq` within the window, dropped for their age, with the
    /// first operation of their `seq`.
    pub(crate) winner_of: BTreeMap<OpHash, OpHash>,
}

pub(crate) fn classify(
    ops: &BTreeMap<OpHash, SignedOperation>,
    objects: &Candidates,
    invalid: &BTreeMap<OpHash, String>,
) -> Retention {
    // Only candidates move cluster time, so an invalid operation with a
    // clock far in the future cannot push the others out.
    let cluster_time = objects
        .values()
        .flatten()
        .map(|candidate| candidate.signed.clock.wall_ms)
        .max();
    let recent = |wall_ms: u64| {
        cluster_time.is_none_or(|now| wall_ms >= now.saturating_sub(KEPT_REFUSED_MS))
    };

    let mut retention = Retention::default();
    for key in invalid.keys() {
        if ops.get(key).is_some_and(|op| recent(op.clock.wall_ms)) {
            retention.retained.insert(*key);
        }
    }

    for candidates in objects.values() {
        let mut winners: Vec<&Candidate> = Vec::new();
        let mut winner_of = BTreeMap::new();
        for candidate in candidates {
            match winners.last() {
                Some(winner) if winner.seq() == candidate.seq() => {
                    winner_of.insert(candidate.hash, winner.hash);
                }
                _ => winners.push(candidate),
            }
        }
        // The highest distinct `seq` values: each has exactly one winner.
        let window: BTreeSet<u64> = winners
            .iter()
            .rev()
            .take(KEPT_VERSIONS)
            .map(|winner| winner.seq())
            .collect();
        let anchor = anchor_of(&winners);

        for candidate in candidates {
            let keep = if always_kept(&candidate.operation) || Some(candidate.hash) == anchor {
                true
            } else if !window.contains(&candidate.seq()) {
                false
            } else if let Some(winner) = winner_of.get(&candidate.hash) {
                let recent = recent(candidate.signed.clock.wall_ms);
                if !recent {
                    retention.winner_of.insert(candidate.hash, *winner);
                }
                recent
            } else {
                true
            };
            if keep {
                retention.retained.insert(candidate.hash);
            }
        }
    }
    retention
}

/// The operation an object's state rests on however old it is: for a live
/// deployment, the `Deploy` that set its containers. `winners` are the first
/// operations of each `seq` of one object, in `seq` order.
fn anchor_of(winners: &[&Candidate]) -> Option<OpHash> {
    for winner in winners.iter().rev() {
        // No `_` arm: a new variant must say whether it anchors its object.
        match &winner.operation {
            Operation::Deploy { .. } => return Some(winner.hash),
            // The deployment is gone; nothing older counts any more.
            Operation::Undeploy { .. } => return None,
            Operation::Redeploy { .. } => {}
            // Always kept anyway.
            Operation::RegisterKey { .. } | Operation::RevokeKey { .. } => return None,
            // Each pin operation sets the whole pin: the newest ones say it all.
            Operation::SetPin { .. }
            | Operation::ClearPin { .. }
            | Operation::SetNodeState { .. } => return None,
            // Each sets the whole secret; generations are always kept.
            Operation::SetSecretsKey { .. }
            | Operation::SetSecret { .. }
            | Operation::DeleteSecret { .. } => return None,
            // Each names the whole target.
            Operation::Upgrade { .. } => return None,
            // Each sets the whole config.
            Operation::ApplyClusterConfig { .. } => return None,
            // Each sets the whole policy.
            Operation::SetOsUpdates { .. } => return None,
        }
    }
    None
}

/// Operations kept whatever their age: every `RegisterKey`, `RevokeKey`,
/// `SetSecretsKey` and `Upgrade`.
fn always_kept(operation: &Operation) -> bool {
    match operation {
        Operation::Deploy { .. }
        | Operation::Undeploy { .. }
        | Operation::Redeploy { .. }
        | Operation::SetPin { .. }
        | Operation::ClearPin { .. }
        | Operation::SetNodeState { .. }
        | Operation::SetSecret { .. }
        | Operation::DeleteSecret { .. }
        | Operation::ApplyClusterConfig { .. }
        | Operation::SetOsUpdates { .. } => false,
        // Whether one is valid depends on the ones before it (a hotfix after
        // a rollback on the rollback, that on the upgrade it goes back to),
        // so dropping an old one could bring a broken version back.
        Operation::Upgrade { .. } => true,
        Operation::RegisterKey { .. } | Operation::RevokeKey { .. } => true,
        // Every generation stays readable (D10.1): secrets set long ago
        // are still encrypted to it.
        Operation::SetSecretsKey { .. } => true,
    }
}

/// The object an operation belongs to, re-exported for the tests.
#[cfg(test)]
fn object(operation: &Operation) -> crate::fold::ObjectId {
    crate::fold::object_of(operation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fold::tests::{
        Signer, delegated, deploy, redeploy, register_key, revoke_key, root, set, undeploy,
    };
    use crate::{Outcome, fold};

    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    /// Far enough from 0 that "30 days before" does not saturate.
    const START: u64 = 1000 * DAY_MS;

    fn hashes(ops: &[&SignedOperation]) -> BTreeSet<OpHash> {
        ops.iter().map(|op| op.hash()).collect()
    }

    #[test]
    fn keeps_the_last_five_versions_of_an_object() {
        let signer = Signer::new();
        let ops: Vec<SignedOperation> = (1..=8)
            .map(|seq| signer.sign(deploy("app", &format!("app:{seq}"), seq), START + seq))
            .collect();
        let other = signer.sign(deploy("other", "x", 1), START);
        let mut all: Vec<&SignedOperation> = ops.iter().collect();
        all.push(&other);

        let kept = retained(&set(&all), &signer.authority());

        let mut expected: Vec<&SignedOperation> = ops[3..].iter().collect();
        expected.push(&other);
        assert_eq!(kept, hashes(&expected));
        assert_eq!(object(&deploy("app", "x", 1)), object(&undeploy("app", 2)));
    }

    #[test]
    fn keeps_tombstones_and_root_statements() {
        let signer = Signer::new();
        let first = signer.sign(deploy("gone", "a", 1), START);
        let redeploys: Vec<SignedOperation> = (2..=6)
            .map(|seq| signer.sign(redeploy("gone", seq), START + seq))
            .collect();
        let tombstone = signer.sign(undeploy("gone", 7), START + 7);
        // Every version of a key, however many and however old (D4).
        let k = Signer::new().key;
        let mut keys: Vec<SignedOperation> = (1..=7)
            .map(|seq| signer.sign(register_key("ci", &k, seq), START + seq))
            .collect();
        keys.push(signer.sign(
            Operation::RevokeKey {
                name: "ci".to_owned(),
                revocation_ids: vec![vec![1; 64]],
                keep: BTreeSet::new(),
                seq: 8,
            },
            START + 8,
        ));
        // A year of cluster time later, on another object.
        let later = signer.sign(deploy("other", "x", 1), START + 365 * DAY_MS);
        let mut all: Vec<&SignedOperation> = vec![&first, &tombstone, &later];
        all.extend(redeploys.iter());
        all.extend(keys.iter());

        let kept = retained(&set(&all), &signer.authority());

        // The tombstone and the four versions before it: valid root-signed
        // operations never expire.
        let mut expected: Vec<&SignedOperation> = redeploys[1..].iter().collect();
        expected.extend([&tombstone, &later]);
        expected.extend(keys.iter());
        assert_eq!(kept, hashes(&expected));
        assert!(
            !kept.contains(&first.hash()),
            "the deploy of a deleted object is no anchor"
        );

        // A replayed old deploy cannot bring the object back.
        let snapshot = fold(&set(&all), &signer.authority());
        assert!(!snapshot.deployments.contains_key(&root("gone")));
        assert!(matches!(
            snapshot.outcomes[&first.hash()],
            Outcome::Conflict { current: Some(current) } if current == tombstone.hash()
        ));
    }

    #[test]
    fn a_revoked_key_cannot_push_versions_out_of_the_window() {
        let signer = Signer::new();
        let (k, token, registered) = delegated(&signer);
        let by_root: Vec<SignedOperation> = (1..=3)
            .map(|seq| signer.sign(deploy("my-app", &format!("r{seq}"), seq), START + seq))
            .collect();
        let by_k: Vec<SignedOperation> = (100..=104)
            .map(|seq| {
                crate::sign_with(
                    &k,
                    &deploy("my-app", &format!("k{seq}"), seq),
                    token.clone(),
                    crate::auth::tests::clock(START + seq),
                )
            })
            .collect();
        let revoked = signer.sign(revoke_key("ci", &token, &signer, &[], 2), START + 200);
        let mut all: Vec<&SignedOperation> = vec![&registered, &revoked];
        all.extend(by_root.iter());
        all.extend(by_k.iter());

        let kept = retained(&set(&all), &signer.authority());

        for op in &by_root {
            assert!(kept.contains(&op.hash()), "a root deploy was pushed out");
        }
        let snapshot = fold(&set(&all), &signer.authority());
        let deployment = &snapshot.deployments[&root("my-app")];
        assert_eq!(deployment.seq, 3);
        assert_eq!(deployment.containers[0].spec.image, "r3");
    }

    #[test]
    fn drops_conflicts_and_invalid_operations_after_thirty_days_of_cluster_time() {
        let signer = Signer::new();
        let first = signer.sign(deploy("app", "a", 1), START);
        let loser = signer.sign(deploy("app", "b", 1), START + 1);
        let invalid = Signer::new().sign(deploy("app", "c", 2), START);
        let base = [&first, &loser, &invalid];

        // 29 days later: both are still kept.
        let soon = signer.sign(deploy("other", "x", 1), START + 29 * DAY_MS);
        let mut ops = base.to_vec();
        ops.push(&soon);
        let kept = retained(&set(&ops), &signer.authority());
        assert!(kept.contains(&loser.hash()) && kept.contains(&invalid.hash()));

        // 31 days later: both are dropped; the deploy that applied stays.
        let late = signer.sign(deploy("other", "x", 1), START + 31 * DAY_MS);
        let mut ops = base.to_vec();
        ops.push(&late);
        let kept = retained(&set(&ops), &signer.authority());
        assert_eq!(kept, hashes(&[&first, &late]));
        let snapshot = fold(&set(&ops), &signer.authority());
        assert_eq!(snapshot.pruned, 2);
        assert_eq!(
            snapshot.outcomes[&loser.hash()],
            Outcome::Conflict {
                current: Some(first.hash())
            }
        );
        assert!(matches!(
            snapshot.outcomes[&invalid.hash()],
            Outcome::Invalid { .. }
        ));

        // An invalid operation a year ahead does not move cluster time, so a
        // conflict from yesterday is kept.
        let yesterday_first = signer.sign(deploy("app", "a", 1), START + 30 * DAY_MS);
        let yesterday_loser = signer.sign(deploy("app", "b", 1), START + 30 * DAY_MS + 1);
        let future = Signer::new().sign(deploy("future", "x", 1), START + 396 * DAY_MS);
        let today = signer.sign(deploy("other", "x", 1), START + 31 * DAY_MS);
        let ops = [&yesterday_first, &yesterday_loser, &future, &today];
        let kept = retained(&set(&ops), &signer.authority());
        assert_eq!(kept, hashes(&ops));
    }

    #[test]
    fn keeps_the_deploy_that_a_live_deployment_runs() {
        let signer = Signer::new();
        let first = signer.sign(deploy("app", "a", 1), START);
        let redeploys: Vec<SignedOperation> = (2..=8)
            .map(|seq| signer.sign(redeploy("app", seq), START + seq))
            .collect();
        let mut all: Vec<&SignedOperation> = vec![&first];
        all.extend(redeploys.iter());
        let ops = set(&all);

        let kept = retained(&ops, &signer.authority());

        let mut expected: Vec<&SignedOperation> = redeploys[2..].iter().collect();
        expected.push(&first);
        assert_eq!(kept, hashes(&expected));
        let pruned: BTreeMap<OpHash, SignedOperation> = ops
            .iter()
            .filter(|(hash, _)| kept.contains(hash))
            .map(|(hash, op)| (*hash, op.clone()))
            .collect();
        let snapshot = fold(&pruned, &signer.authority());
        let deployment = &snapshot.deployments[&root("app")];
        assert_eq!(deployment.containers[0].spec.image, "a");
        assert_eq!(deployment.restarts, 7);
    }

    #[test]
    fn retention_is_idempotent() {
        let signer = Signer::new();
        let mut ops = Vec::new();
        for seq in 1..=9 {
            ops.push(signer.sign(deploy("app", &format!("a{seq}"), seq), START + seq));
        }
        ops.push(signer.sign(deploy("app", "late", 3), START + 50 * DAY_MS));
        ops.push(signer.sign(deploy("app", "loser", 9), START + 10));
        for seq in 2..=8 {
            ops.push(signer.sign(redeploy("live", seq), START + 40 * DAY_MS + seq));
        }
        ops.push(signer.sign(deploy("live", "l", 1), START));
        ops.push(Signer::new().sign(deploy("app", "x", 10), START));
        ops.push(signer.sign(undeploy("gone", 4), START + 45 * DAY_MS));
        let all = set(&ops.iter().collect::<Vec<_>>());

        let kept = retained(&all, &signer.authority());
        let pruned: BTreeMap<OpHash, SignedOperation> = all
            .iter()
            .filter(|(hash, _)| kept.contains(hash))
            .map(|(hash, op)| (*hash, op.clone()))
            .collect();

        assert!(kept.len() < all.len());
        assert_eq!(retained(&pruned, &signer.authority()), kept);
    }
}
