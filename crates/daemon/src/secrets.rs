//! The node holds the cluster secrets key (D10.2): the identity of every
//! generation it can unwrap, in memory only, and wraps it for members that
//! have no wrap yet.

use iroh::{PublicKey, SecretKey};
use n0_future::StreamExt;
use serde::{Deserialize, Serialize};
use state::secrets::SecretsIdentity;
use state::{SecretInfo, SecretsKeyInfo, Snapshot};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zeroize::Zeroizing;

use crate::gate::Members;
use crate::node_registry::NodeRegistry;

/// Where members put the secrets key wrapped for a node:
/// `secrets-key/<node id>/<generation>`, one entry per writing member.
pub(crate) const SECRETS_KEY_PREFIX: &[u8] = b"secrets-key/";

/// The longest a node waits before it wraps the key for a member, so not
/// every node writes at once.
const MAX_WRAP_DELAY: Duration = Duration::from_secs(10);
/// How many members wrap a generation for a member that misses it.
const WRITERS: usize = 2;
/// How often the node looks again without a change.
const CHECK_EVERY: Duration = Duration::from_secs(30);

/// A generation of the secrets key wrapped for one node by a member.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct WrappedKey {
    pub(crate) node_id: [u8; 32],
    pub(crate) generation: u32,
    /// The identity, age-encrypted to the node's `ssh-ed25519` recipient.
    pub(crate) ciphertext: Vec<u8>,
}

/// The registry key of the wrap of `generation` for `node`.
pub(crate) fn wrap_key(node: &PublicKey, generation: u32) -> Vec<u8> {
    let mut key = SECRETS_KEY_PREFIX.to_vec();
    key.extend_from_slice(format!("{node}/{generation}").as_bytes());
    key
}

/// The identities of the generations this node could unwrap, in memory
/// only, shared by everything in the node that reads secrets.
#[derive(Clone)]
pub(crate) struct SecretsKeys {
    own: SecretKey,
    held: Arc<Mutex<BTreeMap<u32, SecretsIdentity>>>,
}

impl std::fmt::Debug for SecretsKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretsKeys")
            .field("generations", &self.generations())
            .finish_non_exhaustive()
    }
}

impl SecretsKeys {
    pub(crate) fn new(own: SecretKey) -> Self {
        Self {
            own,
            held: Arc::default(),
        }
    }

    /// The generations this node holds.
    pub(crate) fn generations(&self) -> Vec<u32> {
        self.lock().keys().copied().collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<u32, SecretsIdentity>> {
        self.held.lock().expect("secrets keys lock is not poisoned")
    }

    /// Unwraps every generation in `keys` this node does not hold yet:
    /// first its entry in the signed `wrapped`, then each of `wraps` (what
    /// members wrote for it) that names this node and the generation. The
    /// first that decrypts to an identity of the signed recipient counts;
    /// any other is ignored. Returns the generations it unwrapped now.
    pub(crate) fn unwrap_from(
        &self,
        keys: &BTreeMap<u32, SecretsKeyInfo>,
        wraps: &[WrappedKey],
    ) -> Vec<u32> {
        let own_id = *self.own.public().as_bytes();
        let missing: Vec<(&u32, &SecretsKeyInfo)> = {
            let held = self.lock();
            keys.iter().filter(|(g, _)| !held.contains_key(g)).collect()
        };
        if missing.is_empty() {
            return Vec::new();
        }
        let node = match state::secrets::node_identity(&self.own.to_bytes()) {
            Ok(node) => node,
            Err(e) => {
                tracing::error!(error = %e, "cannot use the node key to unwrap the secrets key");
                return Vec::new();
            }
        };
        let mut unwrapped = Vec::new();
        for (generation, info) in missing {
            let signed = info
                .wrapped
                .iter()
                .filter(|(node_id, _)| *node_id == own_id)
                .map(|(_, ciphertext)| ciphertext);
            let written = wraps
                .iter()
                .filter(|wrap| wrap.node_id == own_id && wrap.generation == *generation)
                .map(|wrap| &wrap.ciphertext);
            let found = signed.chain(written).find_map(|ciphertext| {
                let identity = state::secrets::unwrap(&node, ciphertext, &info.recipient);
                if identity.is_none() {
                    tracing::debug!(
                        generation,
                        "ignoring a wrap of the secrets key that does not unwrap to it"
                    );
                }
                identity
            });
            if let Some(identity) = found {
                tracing::info!(generation, "holding the secrets key");
                self.lock().insert(*generation, identity);
                unwrapped.push(*generation);
            }
        }
        unwrapped
    }

    /// The value of a secret. Never logged, never in an error.
    pub(crate) fn decrypt(&self, info: &SecretInfo) -> anyhow::Result<Zeroizing<String>> {
        let held = self.lock();
        let identity = held.get(&info.generation).ok_or_else(|| {
            anyhow::anyhow!(
                "This node does not hold generation {} of the secrets key",
                info.generation
            )
        })?;
        let bytes = state::secrets::decrypt(identity, &info.ciphertext)?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| anyhow::anyhow!("The secret is not UTF-8 text"))?;
        Ok(Zeroizing::new(text.to_owned()))
    }

    /// The wraps of this node's held generations that members miss: for
    /// each member but this node, each held generation whose signed
    /// `wrapped` has no entry for it, for which this node wrote none and
    /// fewer than [`WRITERS`] members did. Only the member itself can tell
    /// whether a wrap unwraps, so one writer is not enough: a broken wrap
    /// would keep the member without the key.
    pub(crate) async fn missing_wraps(
        &self,
        registry: &NodeRegistry,
        keys: &BTreeMap<u32, SecretsKeyInfo>,
        members: &[PublicKey],
    ) -> anyhow::Result<Vec<(PublicKey, u32)>> {
        let own_id = self.own.public();
        let mut missing = Vec::new();
        for generation in self.generations() {
            let Some(info) = keys.get(&generation) else {
                continue;
            };
            for member in members.iter().filter(|member| **member != own_id) {
                if info.wrapped.iter().any(|(id, _)| id == member.as_bytes()) {
                    continue;
                }
                let mut writers = 0;
                for (author, bytes) in registry.entries_at(&wrap_key(member, generation)).await? {
                    let Ok(writer) = PublicKey::from_bytes(author.as_bytes()) else {
                        continue;
                    };
                    let fits = postcard::from_bytes::<WrappedKey>(&bytes).is_ok_and(|wrap| {
                        wrap.node_id == *member.as_bytes() && wrap.generation == generation
                    });
                    if writer == own_id && fits {
                        writers = WRITERS;
                    } else if fits && registry.is_member(writer).await? {
                        writers += 1;
                    }
                }
                if writers < WRITERS {
                    missing.push((*member, generation));
                }
            }
        }
        Ok(missing)
    }

    /// Writes the wrap of `generation` for `member`.
    pub(crate) async fn write_wrap(
        &self,
        registry: &NodeRegistry,
        member: PublicKey,
        generation: u32,
    ) -> anyhow::Result<()> {
        let ciphertext = {
            let held = self.lock();
            let identity = held
                .get(&generation)
                .ok_or_else(|| anyhow::anyhow!("not holding generation {generation}"))?;
            state::secrets::wrap(identity, member.as_bytes())?
        };
        let value = WrappedKey {
            node_id: *member.as_bytes(),
            generation,
            ciphertext,
        };
        registry
            .set_own(wrap_key(&member, generation), postcard::to_stdvec(&value)?)
            .await?;
        tracing::info!(%member, generation, "wrapped the secrets key for a member");
        Ok(())
    }
}

/// What members wrote for this node under `secrets-key/<own id>/`: only
/// entries whose author is a member and whose payload names this node.
pub(crate) async fn wraps_for(
    registry: &NodeRegistry,
    own: PublicKey,
) -> anyhow::Result<Vec<WrappedKey>> {
    let mut prefix = SECRETS_KEY_PREFIX.to_vec();
    prefix.extend_from_slice(format!("{own}/").as_bytes());
    let mut wraps = Vec::new();
    for (author, key, bytes) in registry.entries_under(&prefix).await? {
        let Ok(writer) = PublicKey::from_bytes(author.as_bytes()) else {
            continue;
        };
        if !registry.is_member(writer).await? {
            continue;
        }
        let generation = std::str::from_utf8(&key[prefix.len()..])
            .ok()
            .and_then(|g| g.parse::<u32>().ok());
        match postcard::from_bytes::<WrappedKey>(&bytes) {
            Ok(wrap) if wrap.node_id == *own.as_bytes() && Some(wrap.generation) == generation => {
                wraps.push(wrap)
            }
            Ok(_) => {
                tracing::debug!(%writer, "ignoring a wrap of the secrets key for another node")
            }
            Err(e) => tracing::debug!(error = %e, "skipping an invalid wrap of the secrets key"),
        }
    }
    Ok(wraps)
}

/// Unwraps what this node can from `snapshot` and the wraps written for it.
pub(crate) async fn refresh(
    keys: &SecretsKeys,
    registry: &NodeRegistry,
    snapshot: &Snapshot,
) -> anyhow::Result<()> {
    if snapshot.secrets_keys.is_empty() {
        return Ok(());
    }
    let wraps = wraps_for(registry, keys.own.public()).await?;
    keys.unwrap_from(&snapshot.secrets_keys, &wraps);
    Ok(())
}

/// Keeps the node's secrets keys: unwraps new generations as they arrive
/// and wraps held ones for members that miss them, after a random delay.
pub(crate) async fn run(
    keys: SecretsKeys,
    registry: NodeRegistry,
    state: crate::cluster_state::ClusterState,
) {
    let mut snapshots = state.subscribe();
    let mut wraps = match registry.events_under(SECRETS_KEY_PREFIX).await {
        Ok(events) => events.boxed(),
        Err(e) => {
            tracing::error!(error = %e, "cannot follow the wraps of the secrets key");
            return;
        }
    };
    let mut every = tokio::time::interval(CHECK_EVERY);
    loop {
        let snapshot = snapshots.borrow_and_update().clone();
        if let Err(e) = round(&keys, &registry, &snapshot).await {
            tracing::warn!(error = %e, "could not keep the secrets key");
        }
        tokio::select! {
            changed = snapshots.changed() => if changed.is_err() { return },
            event = wraps.next() => if event.is_none() { return },
            _ = every.tick() => {}
        }
    }
}

async fn round(
    keys: &SecretsKeys,
    registry: &NodeRegistry,
    snapshot: &Snapshot,
) -> anyhow::Result<()> {
    refresh(keys, registry, snapshot).await?;
    let members = crate::health::member_ids(registry).await?;
    if keys
        .missing_wraps(registry, &snapshot.secrets_keys, &members)
        .await?
        .is_empty()
    {
        return Ok(());
    }
    tokio::time::sleep(random_delay()).await;
    // Another member may have written them meanwhile.
    for (member, generation) in keys
        .missing_wraps(registry, &snapshot.secrets_keys, &members)
        .await?
    {
        keys.write_wrap(registry, member, generation).await?;
    }
    Ok(())
}

/// 0 to 10 s.
fn random_delay() -> Duration {
    use ssh_key::rand_core::RngCore;
    let millis = ssh_key::rand_core::OsRng.next_u64() % (MAX_WRAP_DELAY.as_millis() as u64 + 1);
    Duration::from_millis(millis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use state::secrets::{generate, recipient_of, wrap};

    fn info(identity: &SecretsIdentity, wrapped: Vec<([u8; 32], Vec<u8>)>) -> SecretsKeyInfo {
        SecretsKeyInfo {
            version: state::OpHash([1; 32]),
            seq: 1,
            recipient: recipient_of(identity),
            wrapped,
        }
    }

    fn secret(identity: &SecretsIdentity, value: &str) -> SecretInfo {
        SecretInfo {
            version: state::OpHash([2; 32]),
            seq: 1,
            generation: 1,
            ciphertext: state::secrets::encrypt(&recipient_of(identity), value.as_bytes()).unwrap(),
        }
    }

    #[test]
    fn a_node_unwraps_its_entry_in_the_signed_operation() {
        let own = SecretKey::generate();
        let other = SecretKey::generate();
        let identity = generate();
        let keys = BTreeMap::from([(
            1,
            info(
                &identity,
                vec![
                    (
                        *other.public().as_bytes(),
                        wrap(&identity, other.public().as_bytes()).unwrap(),
                    ),
                    (
                        *own.public().as_bytes(),
                        wrap(&identity, own.public().as_bytes()).unwrap(),
                    ),
                ],
            ),
        )]);
        let held = SecretsKeys::new(own);

        assert_eq!(held.unwrap_from(&keys, &[]), vec![1]);

        assert_eq!(held.generations(), vec![1]);
        assert_eq!(
            &*held.decrypt(&secret(&identity, "hunter2")).unwrap(),
            "hunter2"
        );
        // Nothing new the second time.
        assert_eq!(held.unwrap_from(&keys, &[]), Vec::<u32>::new());
    }

    #[test]
    fn a_wrap_that_decrypts_to_another_key_is_refused() {
        let own = SecretKey::generate();
        let own_id = *own.public().as_bytes();
        let identity = generate();
        let impostor = generate();
        // The operation wraps it to another node only.
        let keys = BTreeMap::from([(
            1,
            info(
                &identity,
                vec![([9; 32], wrap(&identity, &[9; 32]).unwrap_or_default())],
            ),
        )]);
        let bad = WrappedKey {
            node_id: own_id,
            generation: 1,
            ciphertext: wrap(&impostor, &own_id).unwrap(),
        };
        let good = WrappedKey {
            node_id: own_id,
            generation: 1,
            ciphertext: wrap(&identity, &own_id).unwrap(),
        };

        let only_bad = SecretsKeys::new(own.clone());
        assert_eq!(
            only_bad.unwrap_from(&keys, std::slice::from_ref(&bad)),
            Vec::<u32>::new()
        );
        assert!(only_bad.generations().is_empty());

        let held = SecretsKeys::new(own);
        assert_eq!(held.unwrap_from(&keys, &[bad, good]), vec![1]);
        assert_eq!(
            &*held.decrypt(&secret(&identity, "hunter2")).unwrap(),
            "hunter2"
        );
    }

    #[tokio::test]
    async fn a_joining_node_gets_the_key_from_a_member() {
        use crate::node_registry::tests::{join_through, token};
        use crate::signed::tests::root_key;
        use crate::test_support::test_node;

        let key = root_key();
        let a = test_node().await;
        let cluster_id = a.found(&key);
        let a_registry = a.registry().await;
        a_registry
            .register(a.id(), Vec::new(), Vec::new())
            .await
            .unwrap();
        let b = test_node().await;
        a_registry
            .admit(b.id(), &token(&key, cluster_id, b.id()))
            .await
            .unwrap();
        a_registry
            .register_as(&a.docs, &b.key, Vec::new())
            .await
            .unwrap();

        // The operation wraps the key to A only.
        let identity = generate();
        let keys = BTreeMap::from([(
            1,
            info(
                &identity,
                vec![(
                    *a.id().as_bytes(),
                    wrap(&identity, a.id().as_bytes()).unwrap(),
                )],
            ),
        )]);
        let a_keys = SecretsKeys::new(a.key.clone());
        assert_eq!(a_keys.unwrap_from(&keys, &[]), vec![1]);
        let members = crate::health::member_ids(&a_registry).await.unwrap();
        let missing = a_keys
            .missing_wraps(&a_registry, &keys, &members)
            .await
            .unwrap();
        assert_eq!(missing, vec![(b.id(), 1)]);
        for (member, generation) in missing {
            a_keys
                .write_wrap(&a_registry, member, generation)
                .await
                .unwrap();
        }
        assert!(
            a_keys
                .missing_wraps(&a_registry, &keys, &members)
                .await
                .unwrap()
                .is_empty()
        );

        // B joins, syncs, and unwraps what A wrote for it.
        let (b_registry, first_sync) = join_through(&b, &a_registry, &key, cluster_id).await;
        b_registry
            .finish_first_sync(&b.db, first_sync, &b.endpoint)
            .await
            .unwrap();
        let b_keys = SecretsKeys::new(b.key.clone());
        let wraps = wraps_for(&b_registry, b.id()).await.unwrap();
        assert_eq!(wraps.len(), 1, "{wraps:?}");
        assert_eq!(b_keys.unwrap_from(&keys, &wraps), vec![1]);
        assert_eq!(
            &*b_keys.decrypt(&secret(&identity, "hunter2")).unwrap(),
            "hunter2"
        );
    }
}
