//! Which node owns which /24 of the overlay (D6.1, Q13): every node claims
//! one in its `net/<id>` report; on a collision the earlier claim wins.

use super::NetReport;
use iroh::PublicKey;
use std::collections::{BTreeMap, BTreeSet};

/// The subnet each member owns: only members' claims count; of two claims
/// of one /24 the earlier `claimed_at_ms` wins, a tie goes to the lower
/// node id, and the loser gets nothing (it must claim again).
pub(crate) fn assign(claims: &[NetReport], members: &[PublicKey]) -> BTreeMap<PublicKey, [u8; 3]> {
    let members: BTreeSet<&PublicKey> = members.iter().collect();
    // Per subnet the winning claim: (claimed_at_ms, node id).
    let mut winners: BTreeMap<[u8; 3], (u64, PublicKey)> = BTreeMap::new();
    for claim in claims {
        let Ok(node) = PublicKey::from_bytes(&claim.node_id) else {
            continue;
        };
        if !members.contains(&node) || !in_overlay(claim.subnet) {
            continue;
        }
        let candidate = (claim.claimed_at_ms, node);
        winners
            .entry(claim.subnet)
            .and_modify(|best| {
                if candidate < *best {
                    *best = candidate;
                }
            })
            .or_insert(candidate);
    }
    winners
        .into_iter()
        .map(|(subnet, (_, node))| (node, subnet))
        .collect()
}

/// Whether a claimed /24 lies in the overlay prefix and is not its `.0`.
pub(crate) fn in_overlay(subnet: [u8; 3]) -> bool {
    let prefix = super::OVERLAY_PREFIX.0.octets();
    subnet[..2] == prefix[..2] && subnet[2] != 0
}

/// The next /24 `own` claims: it probes `10.213.(blake3(node id ‖ i)[0])`
/// for `i = 0..`, skipping `.0` and the taken ones; `None` when all 255 are
/// taken.
pub(crate) fn next_claim(own: PublicKey, taken: &BTreeSet<[u8; 3]>) -> Option<[u8; 3]> {
    let prefix = super::OVERLAY_PREFIX.0.octets();
    let subnet = |third: u8| [prefix[0], prefix[1], third];
    if (1..=255).all(|third| taken.contains(&subnet(third))) {
        return None;
    }
    // At least one is free, so the probe ends (after 255 probes on average
    // when only one is left).
    (0u64..)
        .map(|i| {
            let hash = blake3::Hasher::new()
                .update(own.as_bytes())
                .update(&i.to_le_bytes())
                .finalize();
            subnet(hash.as_bytes()[0])
        })
        .find(|candidate| candidate[2] != 0 && !taken.contains(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> PublicKey {
        iroh::SecretKey::from_bytes(&[seed; 32]).public()
    }

    fn claim(node: PublicKey, third: u8, at: u64) -> NetReport {
        NetReport {
            node_id: *node.as_bytes(),
            subnet: [10, 213, third],
            claimed_at_ms: at,
            wg_public: [0; 32],
            wg_port: 51820,
        }
    }

    #[test]
    fn the_earlier_claim_wins_a_collision() {
        let (a, b, c) = (key(1), key(2), key(3));
        let claims = [claim(a, 7, 2_000), claim(b, 7, 1_000), claim(c, 9, 5_000)];

        let assigned = assign(&claims, &[a, b, c]);

        assert_eq!(assigned.get(&b), Some(&[10, 213, 7]));
        assert_eq!(assigned.get(&a), None, "the later claim loses");
        assert_eq!(assigned.get(&c), Some(&[10, 213, 9]));

        // A tie goes to the lower node id.
        let (low, high) = if a < b { (a, b) } else { (b, a) };
        let tied = assign(&[claim(high, 4, 10), claim(low, 4, 10)], &[a, b]);
        assert_eq!(tied.get(&low), Some(&[10, 213, 4]));
        assert_eq!(tied.get(&high), None);
    }

    #[test]
    fn next_claim_skips_taken_subnets_and_is_stable_per_node() {
        let own = key(1);
        let first = next_claim(own, &BTreeSet::new()).expect("a subnet is free");
        assert_eq!(first[..2], [10, 213]);
        assert_ne!(first[2], 0, ".0 is never claimed");
        assert_eq!(next_claim(own, &BTreeSet::new()), Some(first), "stable");
        let expected = blake3::Hasher::new()
            .update(own.as_bytes())
            .update(&0u64.to_le_bytes())
            .finalize()
            .as_bytes()[0];
        if expected != 0 {
            assert_eq!(first[2], expected, "the first probe is i = 0");
        }

        let taken = BTreeSet::from([first]);
        let second = next_claim(own, &taken).expect("another subnet is free");
        assert_ne!(second, first);
        assert_ne!(second[2], 0);

        let mut all: BTreeSet<[u8; 3]> = (1..=255).map(|x| [10, 213, x]).collect();
        let last = [10, 213, 77];
        all.remove(&last);
        assert_eq!(
            next_claim(own, &all),
            Some(last),
            "the last free one is found"
        );
        all.insert(last);
        assert_eq!(next_claim(own, &all), None, "all 255 are taken");
    }

    #[test]
    fn claims_of_non_members_are_ignored() {
        let (member, stranger) = (key(1), key(2));
        // The stranger claims the subnet earlier, but is no member.
        let claims = [claim(stranger, 7, 1), claim(member, 7, 100)];

        let assigned = assign(&claims, &[member]);

        assert_eq!(assigned.get(&member), Some(&[10, 213, 7]));
        assert!(!assigned.contains_key(&stranger));
        assert_eq!(assigned.len(), 1);
    }
}
