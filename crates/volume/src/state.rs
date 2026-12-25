//! Who has the data of a volume, and how that changes. Pure.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub type NodeId = [u8; 32];

/// A point in the writes of a volume: the `seq`-th write of the primary of
/// `epoch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub epoch: u64,
    pub seq: u64,
}

/// What the members agree on about a volume.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct VolumeState {
    /// Counts the changes.
    pub version: u64,
    /// Counts the primaries.
    pub epoch: u64,
    /// The node that serves the volume, or served it last if it did not
    /// let go of it.
    pub primary: Option<NodeId>,
    /// The nodes that have everything a flush covered. Empty before the
    /// volume is made and after it was deleted.
    pub in_sync: BTreeSet<NodeId>,
    /// Set once a primary let go: where all in sync stopped, so that they
    /// hold the same.
    pub released: Option<Position>,
    /// Where all in sync stood when this epoch began, if they held the same.
    pub base: Option<Position>,
    /// Whether there is a file system on it.
    pub formatted: bool,
    pub size_bytes: u64,
}

/// A change a node asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    /// `node` wants to serve the volume. `previous_gone`: it knows that the
    /// primary does not, as it is dead or no member any more.
    Attach {
        node: NodeId,
        previous_gone: bool,
        size_bytes: u64,
    },
    /// The primary of `epoch` filled `node`, which answers its flushes now.
    Add { epoch: u64, node: NodeId },
    /// The primary of `epoch` goes on without `node`.
    Drop { epoch: u64, node: NodeId },
    /// The primary of `epoch` stopped, with all in sync at `position`.
    Release { epoch: u64, position: Position },
    /// The primary of `epoch` made a file system.
    Formatted { epoch: u64 },
    /// The primary of `epoch` ended without a word: it writes no more, but
    /// the copies may differ in what no flush covered.
    GiveUp { epoch: u64 },
    /// The data is not needed any more. `previous_gone` as for `Attach`.
    Delete { previous_gone: bool },
}

/// Why a change is not possible as things are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    /// Another node serves the volume.
    InUse { primary: NodeId },
    /// The node lacks some of the data; these have it all.
    Stale { in_sync: BTreeSet<NodeId> },
    /// There is a newer primary.
    Superseded { epoch: u64 },
    /// It is as it should be already.
    Nothing,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InUse { .. } => write!(f, "another node uses it"),
            Self::Stale { .. } => write!(f, "this node does not have all of its data"),
            Self::Superseded { .. } => write!(f, "another node took it over"),
            Self::Nothing => write!(f, "there is nothing to change"),
        }
    }
}

impl Change {
    /// The state after the change.
    pub fn apply(&self, current: Option<&VolumeState>) -> Result<VolumeState, Refusal> {
        let current = current.cloned().unwrap_or_default();
        match self {
            Self::Attach {
                node,
                previous_gone,
                size_bytes,
            } => current.attached(*node, *previous_gone, *size_bytes),
            Self::Add { epoch, node } => {
                let mut next = current.next_of(*epoch)?;
                match next.in_sync.insert(*node) {
                    true => Ok(next),
                    false => Err(Refusal::Nothing),
                }
            }
            Self::Drop { epoch, node } => {
                let mut next = current.next_of(*epoch)?;
                match next.primary != Some(*node) && next.in_sync.remove(node) {
                    true => Ok(next),
                    false => Err(Refusal::Nothing),
                }
            }
            Self::Formatted { epoch } => {
                let mut next = current.next_of(*epoch)?;
                match std::mem::replace(&mut next.formatted, true) {
                    false => Ok(next),
                    true => Err(Refusal::Nothing),
                }
            }
            Self::Release { epoch, position } => {
                if current.epoch == *epoch && current.primary.is_none() {
                    return Err(Refusal::Nothing);
                }
                let mut next = current.next_of(*epoch)?;
                next.primary = None;
                next.released = Some(*position);
                Ok(next)
            }
            Self::GiveUp { epoch } => {
                let mut next = current.next_of(*epoch)?;
                next.primary = None;
                Ok(next)
            }
            Self::Delete { previous_gone } => match current.primary {
                Some(primary) if !previous_gone => Err(Refusal::InUse { primary }),
                _ if current.in_sync.is_empty() => Err(Refusal::Nothing),
                _ => Ok(VolumeState {
                    version: current.version + 1,
                    epoch: current.epoch + 1,
                    ..VolumeState::default()
                }),
            },
        }
    }
}

impl VolumeState {
    /// The state with `node` as the primary of the next epoch.
    fn attached(
        &self,
        node: NodeId,
        previous_gone: bool,
        size_bytes: u64,
    ) -> Result<Self, Refusal> {
        if let Some(primary) = self.primary
            && primary != node
            && !previous_gone
        {
            return Err(Refusal::InUse { primary });
        }
        // Without its first data there is nothing a node could lack.
        let is_new = !self.formatted || self.in_sync.is_empty();
        if !is_new && !self.in_sync.contains(&node) {
            return Err(Refusal::Stale {
                in_sync: self.in_sync.clone(),
            });
        }
        // After a clean end all hold the same. Else they may differ in what
        // no flush covered.
        let released = self.released.filter(|_| !is_new);
        let in_sync = match released {
            Some(_) => self.in_sync.clone(),
            None => BTreeSet::from([node]),
        };
        Ok(Self {
            version: self.version + 1,
            epoch: self.epoch + 1,
            primary: Some(node),
            in_sync,
            released: None,
            base: released,
            formatted: self.formatted,
            // A volume can grow, not shrink.
            size_bytes: self.size_bytes.max(size_bytes),
        })
    }

    /// The state to change for the primary of `epoch`.
    fn next_of(&self, epoch: u64) -> Result<Self, Refusal> {
        if self.epoch != epoch || self.primary.is_none() {
            return Err(Refusal::Superseded { epoch: self.epoch });
        }
        Ok(Self {
            version: self.version + 1,
            ..self.clone()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn node(n: u8) -> NodeId {
        [n; 32]
    }

    fn attach(n: u8, previous_gone: bool) -> Change {
        Change::Attach {
            node: node(n),
            previous_gone,
            size_bytes: GB,
        }
    }

    /// Applies changes that have to be possible.
    fn after(changes: &[Change]) -> VolumeState {
        changes
            .iter()
            .fold(VolumeState::default(), |state, change| {
                change
                    .apply(Some(&state))
                    .unwrap_or_else(|e| panic!("{change:?}: {e:?}"))
            })
    }

    #[test]
    fn a_new_volume_belongs_to_the_node_that_attaches_it_first() {
        let state = attach(1, false).apply(None).unwrap();

        assert_eq!(state.primary, Some(node(1)));
        assert_eq!(state.in_sync, BTreeSet::from([node(1)]));
        assert!(!state.formatted);
        assert_eq!(
            attach(2, false).apply(Some(&state)),
            Err(Refusal::InUse { primary: node(1) })
        );
    }

    #[test]
    fn any_node_may_start_over_with_a_volume_that_never_got_its_first_data() {
        let state = attach(1, false).apply(None).unwrap();

        let taken = attach(2, true).apply(Some(&state)).unwrap();

        assert_eq!(taken.in_sync, BTreeSet::from([node(2)]));
        assert_eq!((taken.epoch, taken.base), (2, None));
    }

    #[test]
    fn only_a_node_in_sync_takes_over_and_the_one_before_changes_nothing_more() {
        let state = after(&[
            attach(1, false),
            Change::Formatted { epoch: 1 },
            Change::Add {
                epoch: 1,
                node: node(2),
            },
        ]);

        assert!(matches!(
            attach(3, true).apply(Some(&state)),
            Err(Refusal::Stale { .. })
        ));
        let taken = attach(2, true).apply(Some(&state)).unwrap();
        assert_eq!(taken.epoch, 2);
        assert_eq!(
            taken.in_sync,
            BTreeSet::from([node(2)]),
            "the others may differ in what no flush covered"
        );
        let drop = Change::Drop {
            epoch: 1,
            node: node(2),
        };
        assert_eq!(
            drop.apply(Some(&taken)),
            Err(Refusal::Superseded { epoch: 2 })
        );
    }

    #[test]
    fn a_clean_end_keeps_all_in_sync_for_the_next_primary_only() {
        let end = Position { epoch: 1, seq: 9 };
        let changes = [
            attach(1, false),
            Change::Formatted { epoch: 1 },
            Change::Add {
                epoch: 1,
                node: node(2),
            },
            Change::Release {
                epoch: 1,
                position: end,
            },
            attach(2, false),
        ];

        let state = after(&changes);
        assert_eq!(state.in_sync, BTreeSet::from([node(1), node(2)]));
        assert_eq!(state.base, Some(end));

        // It ended without letting go: it may have written.
        let again = attach(2, false).apply(Some(&state)).unwrap();
        assert_eq!(again.in_sync, BTreeSet::from([node(2)]));
        assert_eq!(again.base, None);
    }

    #[test]
    fn a_deleted_volume_starts_empty_with_later_numbers() {
        let mut changes = vec![
            attach(1, false),
            Change::Formatted { epoch: 1 },
            Change::Release {
                epoch: 1,
                position: Position { epoch: 1, seq: 0 },
            },
            Change::Delete {
                previous_gone: false,
            },
        ];
        let deleted = after(&changes);
        assert!(deleted.in_sync.is_empty());

        changes.push(attach(3, false));
        let state = after(&changes);
        assert!(state.version > deleted.version && state.epoch > 1);
        assert!(!state.formatted);
        assert!(matches!(
            Change::Delete {
                previous_gone: false
            }
            .apply(Some(&state)),
            Err(Refusal::InUse { .. })
        ));
        // Its node restarted: the next primary may be any in sync.
        let given_up = Change::GiveUp { epoch: state.epoch }
            .apply(Some(&state))
            .unwrap();
        assert_eq!(given_up.primary, None);
        assert_eq!(given_up.released, None);
    }
}
