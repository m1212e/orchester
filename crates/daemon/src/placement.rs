//! Placement records (§13, Q11, D8.2): where each replica of a container
//! runs, written by the container's owner under
//! `placements/<space>/<name>/<replica>` in the registry document.
//!
//! Any member may write under any key, so a reader takes, per replica, the
//! entry with the highest fencing token among those a member wrote as
//! itself; a tie goes to the higher `blake3(container path ‖ written_by)`.

#![allow(dead_code)] // D8.5's reconciler and D8.6 read the rest.

use iroh::PublicKey;
use iroh_docs::AuthorId;
use n0_future::Stream;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use types::ContainerPath;

use crate::gate::Members;
use crate::node_registry::NodeRegistry;
use crate::scheduler::owner::rendezvous_hash;

pub(crate) const PREFIX: &[u8] = b"placements/";

/// What an owner rewrites a placement with: the resolved fencing token plus
/// this.
pub(crate) const FENCING_STEP: u64 = 1;

/// Where one replica of a container runs (postcard).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Placement {
    pub container: ContainerPath,
    pub replica: u32,
    /// `None`: unplaced.
    pub node: Option<[u8; 32]>,
    pub fencing: u64,
    /// Set for `Pin::Auto`: the owner keeps it on its node (Q11).
    pub sticky: bool,
    /// The node that wrote it, which must be the entry's author.
    pub written_by: [u8; 32],
}

impl Placement {
    /// The node it names, if it names a valid one.
    pub(crate) fn node_id(&self) -> Option<PublicKey> {
        self.node.and_then(|node| PublicKey::from_bytes(&node).ok())
    }
}

/// The registry key of a replica's placement.
pub(crate) fn key(container: &ContainerPath, replica: u32) -> Vec<u8> {
    let mut key = PREFIX.to_vec();
    key.extend_from_slice(format!("{container}/{replica}").as_bytes());
    key
}

/// The placement that counts among `candidates` (one replica's entries,
/// with their authors). Pure.
pub(crate) fn resolve(
    candidates: Vec<(AuthorId, Placement)>,
    is_member: impl Fn(PublicKey) -> bool,
) -> Option<Placement> {
    candidates
        .into_iter()
        .filter_map(|(author, placement)| {
            if author.as_bytes() != &placement.written_by {
                return None;
            }
            let writer = PublicKey::from_bytes(&placement.written_by).ok()?;
            is_member(writer).then_some((writer, placement))
        })
        .max_by(|(a_writer, a), (b_writer, b)| {
            let rank = |writer: &PublicKey, placement: &Placement| {
                (
                    placement.fencing,
                    rendezvous_hash(placement.container.to_string().as_bytes(), writer),
                )
            };
            rank(a_writer, a)
                .cmp(&rank(b_writer, b))
                // Only one writer's entries are left here; theirs differ
                // only if a key held two of them (a test), so any fixed
                // order does.
                .then_with(|| postcard_bytes(a).cmp(&postcard_bytes(b)))
        })
        .map(|(_, placement)| placement)
}

fn postcard_bytes(placement: &Placement) -> Vec<u8> {
    postcard::to_stdvec(placement).unwrap_or_default()
}

/// The container and replica a placement key names.
pub(crate) fn parse_key(key: &[u8]) -> Option<(ContainerPath, u32)> {
    let rest = std::str::from_utf8(key.strip_prefix(PREFIX)?).ok()?;
    let (path, replica) = rest.rsplit_once('/')?;
    let (space, name) = path.rsplit_once('/')?;
    Some((
        ContainerPath::new(space.parse().ok()?, name),
        replica.parse().ok()?,
    ))
}

/// An entry's author and content.
type RawEntry = (AuthorId, Vec<u8>);

/// Decodes the entries of one key that describe the replica the key names.
fn decode(
    container: &ContainerPath,
    replica: u32,
    entries: Vec<RawEntry>,
) -> Vec<(AuthorId, Placement)> {
    entries
        .into_iter()
        .filter_map(|(author, bytes)| match postcard::from_bytes::<Placement>(&bytes) {
            Ok(placement) if placement.container == *container && placement.replica == replica => {
                Some((author, placement))
            }
            Ok(_) => {
                tracing::debug!(%container, replica, "ignoring a placement about another replica");
                None
            }
            Err(e) => {
                tracing::debug!(%container, replica, error = %e, "skipping an invalid placement");
                None
            }
        })
        .collect()
}

/// The placements in the registry document.
#[derive(Debug, Clone)]
pub(crate) struct PlacementStore {
    registry: NodeRegistry,
}

impl PlacementStore {
    pub(crate) fn new(registry: NodeRegistry) -> Self {
        Self { registry }
    }

    /// The placement of one replica that counts.
    pub(crate) async fn get(
        &self,
        container: &ContainerPath,
        replica: u32,
    ) -> anyhow::Result<Option<Placement>> {
        let entries = self.registry.entries_at(&key(container, replica)).await?;
        let candidates = decode(container, replica, entries);
        let members = self.members_among(&candidates).await?;
        Ok(resolve(candidates, |node| members.contains(&node)))
    }

    /// Every replica's placement that counts, sorted by container and
    /// replica.
    pub(crate) async fn all(&self) -> anyhow::Result<Vec<Placement>> {
        let mut by_replica: BTreeMap<(ContainerPath, u32), Vec<RawEntry>> = BTreeMap::new();
        for (author, key, bytes) in self.registry.entries_under(PREFIX).await? {
            if let Some(replica) = parse_key(&key) {
                by_replica.entry(replica).or_default().push((author, bytes));
            }
        }
        let mut placements = Vec::new();
        for ((container, replica), entries) in by_replica {
            let candidates = decode(&container, replica, entries);
            let members = self.members_among(&candidates).await?;
            placements.extend(resolve(candidates, |node| members.contains(&node)));
        }
        Ok(placements)
    }

    /// The writers among `candidates` that are members.
    async fn members_among(
        &self,
        candidates: &[(AuthorId, Placement)],
    ) -> anyhow::Result<BTreeSet<PublicKey>> {
        let mut members = BTreeSet::new();
        for (_, placement) in candidates {
            if let Ok(writer) = PublicKey::from_bytes(&placement.written_by)
                && !members.contains(&writer)
                && self.registry.is_member(writer).await?
            {
                members.insert(writer);
            }
        }
        Ok(members)
    }

    /// Writes `placement` as this node.
    pub(crate) async fn write(&self, placement: &Placement) -> anyhow::Result<()> {
        self.registry
            .set_own(
                key(&placement.container, placement.replica),
                postcard::to_stdvec(placement)?,
            )
            .await
    }

    /// Fires whenever a placement arrives or is written here, once its
    /// content is here.
    pub(crate) async fn changes(&self) -> anyhow::Result<impl Stream<Item = ()> + use<>> {
        self.registry.events_under(PREFIX).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signed::tests::root_key;
    use crate::test_support::test_node;
    use n0_future::StreamExt;

    fn container() -> ContainerPath {
        ContainerPath::new("my-app/api".parse().unwrap(), "web")
    }

    fn placement(writer: PublicKey, node: PublicKey, fencing: u64) -> Placement {
        Placement {
            container: container(),
            replica: 0,
            node: Some(*node.as_bytes()),
            fencing,
            sticky: false,
            written_by: *writer.as_bytes(),
        }
    }

    fn author(node: PublicKey) -> AuthorId {
        AuthorId::from(node.as_bytes())
    }

    fn key() -> PublicKey {
        iroh::SecretKey::generate().public()
    }

    #[test]
    fn the_highest_fencing_token_wins() {
        let (a, b, target) = (key(), key(), key());
        let old = placement(a, target, 3);
        let new = placement(b, key(), 4);

        let resolved = resolve(
            vec![(author(b), new.clone()), (author(a), old.clone())],
            |_| true,
        );
        let reversed = resolve(vec![(author(a), old), (author(b), new.clone())], |_| true);

        assert_eq!(resolved, Some(new.clone()));
        assert_eq!(reversed, Some(new));
    }

    #[test]
    fn an_entry_whose_author_is_not_its_writer_is_ignored() {
        let (a, forger, target) = (key(), key(), key());
        let honest = placement(a, target, 1);
        // Written by `forger`, claiming to come from `a`.
        let forged = placement(a, key(), 9);

        let resolved = resolve(
            vec![(author(a), honest.clone()), (author(forger), forged)],
            |_| true,
        );

        assert_eq!(resolved, Some(honest));
        assert_eq!(
            resolve(vec![(author(forger), placement(a, target, 9))], |_| true),
            None
        );
    }

    #[test]
    fn an_entry_of_a_non_member_is_ignored() {
        let (member, stranger, target) = (key(), key(), key());
        let honest = placement(member, target, 1);
        let strange = placement(stranger, key(), 7);

        let resolved = resolve(
            vec![
                (author(stranger), strange),
                (author(member), honest.clone()),
            ],
            |node| node == member,
        );

        assert_eq!(resolved, Some(honest));
    }

    #[test]
    fn a_tie_is_broken_the_same_way_everywhere() {
        let (a, b) = (key(), key());
        let from_a = placement(a, key(), 5);
        let from_b = placement(b, key(), 5);
        let expected = if rendezvous_hash(container().to_string().as_bytes(), &a)
            > rendezvous_hash(container().to_string().as_bytes(), &b)
        {
            from_a.clone()
        } else {
            from_b.clone()
        };

        let one = resolve(
            vec![(author(a), from_a.clone()), (author(b), from_b.clone())],
            |_| true,
        );
        let other = resolve(vec![(author(b), from_b), (author(a), from_a)], |_| true);

        assert_eq!(one, Some(expected.clone()));
        assert_eq!(other, Some(expected));
    }

    #[tokio::test]
    async fn store_round_trips_through_the_document() {
        let node = test_node().await;
        node.found(&root_key());
        let registry = node.registry().await;
        let store = PlacementStore::new(registry.clone());
        let mut changes = Box::pin(store.changes().await.unwrap());
        let first = placement(node.id(), node.id(), 1);
        let other_replica = Placement {
            replica: 1,
            node: None,
            ..first.clone()
        };

        store.write(&first).await.unwrap();
        store.write(&other_replica).await.unwrap();
        // A stranger's entry under the same key does not count.
        let stranger = iroh::SecretKey::generate();
        registry
            .set_as(
                &node.docs,
                &stranger,
                super::key(&container(), 0),
                postcard::to_stdvec(&placement(stranger.public(), stranger.public(), 9)).unwrap(),
            )
            .await
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(5), changes.next())
            .await
            .expect("a change is announced")
            .unwrap();
        assert_eq!(
            store.get(&container(), 0).await.unwrap(),
            Some(first.clone())
        );
        assert_eq!(store.get(&container(), 2).await.unwrap(), None);
        assert_eq!(
            store.all().await.unwrap(),
            vec![first.clone(), other_replica]
        );

        let moved = Placement {
            fencing: first.fencing + FENCING_STEP,
            node: None,
            ..first
        };
        store.write(&moved).await.unwrap();
        assert_eq!(store.get(&container(), 0).await.unwrap(), Some(moved));
    }
}
