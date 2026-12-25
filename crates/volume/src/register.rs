//! A value that a majority of the members agrees on, without a leader:
//! Paxos over one register, whose accepted value each round may change
//! (CASPaxos). Two changes at the same time never both count on top of the
//! same value.
//!
//! Whose majority it takes is part of what is agreed on, as nodes join and
//! leave: the [`Accepted::voters`]. While they change, it takes a majority
//! of those before as well, until a round knows that the change counts.

use serde::{Deserialize, Serialize};

use std::collections::{BTreeMap, BTreeSet};

use crate::NodeId;

/// A round, and the node that runs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct Ballot {
    pub round: u64,
    pub node: NodeId,
}

/// What a member remembers of a register. It has to be on disk before the
/// member answers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Acceptor {
    promised: Ballot,
    accepted: Option<Accepted>,
}

/// A value, the round it was accepted in, and whose majority counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accepted {
    pub ballot: Ballot,
    pub voters: BTreeSet<NodeId>,
    /// Those before. The same, unless they are being replaced.
    pub voters_before: BTreeSet<NodeId>,
    pub value: Vec<u8>,
}

/// What a round asks a member. Only grows at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ask {
    /// Take part in no earlier round, and say what was accepted.
    Prepare { ballot: Ballot },
    /// Accept the value.
    Accept(Accepted),
}

/// A member's answer. Only grows at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    Promised {
        accepted: Option<Accepted>,
    },
    Accepted,
    /// It takes part in a later round.
    Refused {
        promised: Ballot,
    },
}

impl Acceptor {
    /// What it accepted last. It may not count.
    pub fn accepted(&self) -> Option<&Accepted> {
        self.accepted.as_ref()
    }

    pub fn answer(&mut self, ask: Ask) -> Answer {
        let refused = Answer::Refused {
            promised: self.promised,
        };
        match ask {
            Ask::Prepare { ballot } if ballot > self.promised => {
                self.promised = ballot;
                Answer::Promised {
                    accepted: self.accepted.clone(),
                }
            }
            Ask::Accept(value) if value.ballot >= self.promised => {
                self.promised = value.ballot;
                self.accepted = Some(value);
                Answer::Accepted
            }
            Ask::Prepare { .. } | Ask::Accept(_) => refused,
        }
    }
}

/// What a node that runs a round knows of the answers to `Prepare`.
#[derive(Debug, Default)]
pub struct Promises(BTreeMap<NodeId, Option<Accepted>>);

impl Promises {
    pub fn add(&mut self, node: NodeId, accepted: Option<Accepted>) {
        self.0.insert(node, accepted);
    }

    /// What was accepted last, once enough nodes answered to be sure. For a
    /// register that nobody knows the majority of `members` counts.
    pub fn latest(&self, members: &BTreeSet<NodeId>) -> Option<Option<Accepted>> {
        let latest = self.0.values().flatten().max_by_key(|a| a.ballot);
        let sure = |voters| is_majority(voters, |node| self.0.contains_key(node));
        let enough = match latest {
            Some(latest) => sure(&latest.voters) && sure(&latest.voters_before),
            None => sure(members),
        };
        enough.then(|| latest.cloned())
    }
}

impl Accepted {
    /// What to propose after `latest`, with `value`. `chosen` is the last
    /// round that this node knows to count.
    pub fn after(
        latest: Option<&Self>,
        chosen: Option<Ballot>,
        ballot: Ballot,
        members: &BTreeSet<NodeId>,
        value: Vec<u8>,
    ) -> Self {
        let (voters, voters_before) = match latest {
            None => (members, members),
            Some(latest) if latest.voters == latest.voters_before => (members, &latest.voters),
            // Whoever asks a majority of those before sees the change now.
            Some(latest) if chosen == Some(latest.ballot) => (&latest.voters, &latest.voters),
            Some(latest) => (&latest.voters, &latest.voters_before),
        };
        Self {
            ballot,
            voters: voters.clone(),
            voters_before: voters_before.clone(),
            value,
        }
    }

    /// Whether the value counts now that `nodes` accepted it.
    pub fn is_chosen(&self, nodes: &BTreeSet<NodeId>) -> bool {
        [&self.voters, &self.voters_before]
            .into_iter()
            .all(|voters| is_majority(voters, |node| nodes.contains(node)))
    }
}

fn is_majority(voters: &BTreeSet<NodeId>, has: impl Fn(&NodeId) -> bool) -> bool {
    voters.iter().filter(|node| has(node)).count() > voters.len() / 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    /// One node that appends to the value, step by step.
    struct Proposer {
        ballot: Ballot,
        /// What it thinks the members are.
        members: BTreeSet<NodeId>,
        promises: Promises,
        /// What it asks to accept.
        proposed: Option<Accepted>,
        accepted: BTreeSet<NodeId>,
        chosen: Option<Ballot>,
        pending: Vec<NodeId>,
    }

    impl Proposer {
        fn begin(&mut self, everyone: &[NodeId]) {
            self.ballot.round += 1;
            self.promises = Promises::default();
            self.proposed = None;
            self.accepted.clear();
            self.pending = everyone.to_vec();
        }
    }

    /// Random orders, lost messages, rounds that are given up, and members
    /// that come and go: each value that counted is part of all that count
    /// later.
    #[test]
    fn no_change_that_counted_is_ever_lost() {
        let (mut counted, mut changed_voters) = (0, 0);
        for seed in 0..2000 {
            let mut random = StdRng::seed_from_u64(seed);
            let everyone: Vec<NodeId> = (1..=6).map(|n| [n; 32]).collect();
            let first: BTreeSet<NodeId> = everyone[..random.random_range(1..=4)]
                .iter()
                .copied()
                .collect();
            let mut acceptors: BTreeMap<NodeId, Acceptor> = everyone
                .iter()
                .map(|node| (*node, Acceptor::default()))
                .collect();
            let mut proposers: Vec<Proposer> = (1..=3)
                .map(|n| {
                    let mut proposer = Proposer {
                        ballot: Ballot {
                            round: 0,
                            node: [n; 32],
                        },
                        members: first.clone(),
                        promises: Promises::default(),
                        proposed: None,
                        accepted: BTreeSet::new(),
                        chosen: None,
                        pending: Vec::new(),
                    };
                    proposer.begin(&everyone);
                    proposer
                })
                .collect();
            let mut history: Vec<Accepted> = Vec::new();
            for step in 0..800u32 {
                let chosen = random.random_range(0..proposers.len());
                let proposer = &mut proposers[chosen];
                if proposer.pending.is_empty() || random.random_bool(0.02) {
                    proposer.begin(&everyone);
                    continue;
                }
                // Only a register that exists follows the members.
                if !history.is_empty() && random.random_bool(0.02) {
                    proposer.members = everyone
                        .iter()
                        .filter(|_| random.random_bool(0.6))
                        .copied()
                        .collect();
                    if proposer.members.is_empty() {
                        proposer.members = first.clone();
                    }
                }
                let next = random.random_range(0..proposer.pending.len());
                let node = proposer.pending.swap_remove(next);
                if random.random_bool(0.1) {
                    continue; // The message is lost.
                }
                let ask = match &proposer.proposed {
                    None => Ask::Prepare {
                        ballot: proposer.ballot,
                    },
                    Some(proposed) => Ask::Accept(proposed.clone()),
                };
                let answer = acceptors.get_mut(&node).unwrap().answer(ask);
                match answer {
                    Answer::Promised { accepted } => {
                        proposer.promises.add(node, accepted);
                        if let Some(latest) = proposer.promises.latest(&proposer.members)
                            && (latest.is_some() || history.is_empty())
                        {
                            let mut value = latest.as_ref().map_or(Vec::new(), |l| l.value.clone());
                            value.extend(step.to_le_bytes());
                            let proposed = Accepted::after(
                                latest.as_ref(),
                                proposer.chosen,
                                proposer.ballot,
                                &proposer.members,
                                value,
                            );
                            proposer.proposed = Some(proposed);
                            proposer.pending = everyone.clone();
                        }
                    }
                    Answer::Accepted => {
                        proposer.accepted.insert(node);
                        let proposed = proposer.proposed.as_ref().unwrap();
                        if proposed.is_chosen(&proposer.accepted) {
                            history.push(proposed.clone());
                            proposer.chosen = Some(proposed.ballot);
                            proposer.begin(&everyone);
                        }
                    }
                    Answer::Refused { promised } => {
                        proposer.ballot.round = proposer.ballot.round.max(promised.round);
                        proposer.begin(&everyone);
                    }
                }
            }
            counted += history.len();
            history.sort_by_key(|accepted| accepted.ballot);
            for pair in history.windows(2) {
                let (one, other) = (&pair[0], &pair[1]);
                changed_voters += usize::from(one.voters != other.voters);
                assert!(
                    other.value.starts_with(&one.value),
                    "seed {seed}: {other:?} does not follow {one:?}"
                );
            }
        }
        assert!(
            counted > 5000 && changed_voters > 1000,
            "the test tests little: {counted}, {changed_voters}"
        );
    }
}
