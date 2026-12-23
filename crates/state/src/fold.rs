//! The deterministic fold (orchester.md §7 points 2–4): every node that holds
//! the same operations computes the same snapshot.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use types::{ContainerPath, ObjectKey, Pin, SecretPath, SpacePath, is_valid_segment};

use crate::auth::{authorize, retired_refusal};
use crate::retention::classify;
use crate::{
    Authority, Deployment, KeyInfo, NodeStateInfo, OpHash, Operation, Outcome, PinInfo, SecretInfo,
    SecretsKeyInfo, SignedOperation, Snapshot, Tombstone,
};

/// What an operation changes. Objects are folded independently of each
/// other.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ObjectId {
    Deployment(SpacePath),
    Key(String),
    Pin(ContainerPath),
    NodeState([u8; 32]),
    /// Ordered before every secret, so the fold knows the generations
    /// before it applies the secrets that name them (D10.1).
    SecretsKey,
    Secret(SecretPath),
    Upgrade,
    ClusterConfig,
    OsUpdates,
}

impl ObjectId {
    /// The object as the CLI names it.
    fn key(&self) -> ObjectKey {
        match self.clone() {
            Self::Deployment(root) => ObjectKey::Deployment(root),
            Self::Key(name) => ObjectKey::Key(name),
            Self::Pin(container) => ObjectKey::Pin(container),
            Self::NodeState(node) => ObjectKey::NodeState(node),
            Self::SecretsKey => ObjectKey::SecretsKey,
            Self::Secret(path) => ObjectKey::Secret(path),
            Self::Upgrade => ObjectKey::Upgrade,
            Self::ClusterConfig => ObjectKey::ClusterConfig,
            Self::OsUpdates => ObjectKey::OsUpdates,
        }
    }
}

/// The object an operation changes. No `_` arm: a new variant must name its
/// object.
pub(crate) fn object_of(operation: &Operation) -> ObjectId {
    match operation {
        Operation::Deploy { root, .. }
        | Operation::Undeploy { root, .. }
        | Operation::Redeploy { root, .. } => ObjectId::Deployment(root.clone()),
        Operation::RegisterKey { name, .. } | Operation::RevokeKey { name, .. } => {
            ObjectId::Key(name.clone())
        }
        Operation::SetPin { container, .. } | Operation::ClearPin { container, .. } => {
            ObjectId::Pin(container.clone())
        }
        Operation::SetNodeState { node, .. } => ObjectId::NodeState(*node),
        Operation::SetSecretsKey { .. } => ObjectId::SecretsKey,
        Operation::SetSecret { path, .. } | Operation::DeleteSecret { path, .. } => {
            ObjectId::Secret(path.clone())
        }
        Operation::Upgrade { .. } => ObjectId::Upgrade,
        Operation::ApplyClusterConfig { .. } => ObjectId::ClusterConfig,
        Operation::SetOsUpdates { .. } => ObjectId::OsUpdates,
    }
}

/// The version of its object an operation writes.
pub(crate) fn seq_of(operation: &Operation) -> u64 {
    match operation {
        Operation::Deploy { seq, .. }
        | Operation::Undeploy { seq, .. }
        | Operation::Redeploy { seq, .. }
        | Operation::RegisterKey { seq, .. }
        | Operation::RevokeKey { seq, .. }
        | Operation::SetPin { seq, .. }
        | Operation::ClearPin { seq, .. }
        | Operation::SetNodeState { seq, .. }
        | Operation::SetSecretsKey { seq, .. }
        | Operation::SetSecret { seq, .. }
        | Operation::DeleteSecret { seq, .. }
        | Operation::Upgrade { seq, .. }
        | Operation::ApplyClusterConfig { seq, .. }
        | Operation::SetOsUpdates { seq, .. } => *seq,
    }
}

/// An operation that passed the checks that look at it alone.
#[derive(Debug, Clone)]
pub(crate) struct Candidate<'a> {
    pub(crate) hash: OpHash,
    pub(crate) signed: &'a SignedOperation,
    pub(crate) operation: Operation,
}

impl Candidate<'_> {
    pub(crate) fn seq(&self) -> u64 {
        seq_of(&self.operation)
    }

    /// The order of an object's operations.
    pub(crate) fn order(&self) -> (u64, crate::Hlc, OpHash) {
        (self.seq(), self.signed.clock, self.hash)
    }
}

/// The checks of one operation that never look at the state: the key it is
/// stored under, its signature, its signer's authority and its content. So
/// their result does not depend on the order operations arrive in.
pub(crate) fn check<'a>(
    key: &OpHash,
    signed: &'a SignedOperation,
    authority: &Authority,
    revocations: &Revocations,
) -> Result<Candidate<'a>, String> {
    if *key != signed.hash() {
        return Err("stored under another hash".to_owned());
    }
    let (signer, operation) = signed.verify().map_err(|e| format!("{e:#}"))?;
    retired_refusal(&signer, &signed.token, key, authority)?;
    authorize(&signer, &signed.token, &operation, signed.clock, authority)?;
    if revocations.revokes(key, &signed.token, authority) {
        return Err("signed with a revoked key".to_owned());
    }
    validate(&operation)?;
    Ok(Candidate {
        hash: *key,
        signed,
        operation,
    })
}

fn validate(operation: &Operation) -> Result<(), String> {
    if seq_of(operation) == 0 {
        return Err("sequence 0 is not allowed".to_owned());
    }
    match operation {
        Operation::Deploy {
            root, containers, ..
        } => {
            if root.segments().count() != 1 {
                return Err("the root space must be one segment".to_owned());
            }
            if containers.is_empty() {
                return Err("a deployment needs at least one container".to_owned());
            }
            let mut seen = HashSet::new();
            for container in containers {
                let (space, name) = (&container.space, &container.name);
                let inside = space == root
                    || space
                        .as_str()
                        .strip_prefix(root.as_str())
                        .is_some_and(|rest| rest.starts_with('/'));
                if !inside {
                    return Err(format!("container {space}/{name} is outside {root}"));
                }
                if !is_valid_segment(name) {
                    return Err(format!("container name {name} is not valid"));
                }
                if !seen.insert((space, name)) {
                    return Err(format!("container {space}/{name} is defined twice"));
                }
                container
                    .spec
                    .validate()
                    .map_err(|e| format!("container {space}/{name}: {e}"))?;
            }
            Ok(())
        }
        Operation::Undeploy { .. } | Operation::Redeploy { .. } => Ok(()),
        Operation::RegisterKey {
            name,
            key,
            rights,
            revocation_id,
            ..
        } => {
            if !is_valid_segment(name) {
                return Err(format!("key name {name} is not valid"));
            }
            if ssh_key::PublicKey::from_openssh(key).is_err() {
                return Err(format!("key {name} is not an OpenSSH public key"));
            }
            if rights.is_empty() {
                return Err(format!("key {name} has no rights"));
            }
            if let Some(right) = rights
                .iter()
                .find(|right| !crate::auth::RIGHTS.contains(&right.as_str()))
            {
                return Err(format!("unknown right {right}"));
            }
            if revocation_id.is_empty() {
                return Err(format!("key {name} has no revocation id"));
            }
            Ok(())
        }
        Operation::RevokeKey {
            name,
            revocation_ids,
            ..
        } => {
            if !is_valid_segment(name) {
                return Err(format!("key name {name} is not valid"));
            }
            if revocation_ids.is_empty() || revocation_ids.iter().any(Vec::is_empty) {
                return Err(format!(
                    "the revocation of key {name} names no revocation id"
                ));
            }
            Ok(())
        }
        Operation::SetPin { container, pin, .. } => {
            validate_container(container)?;
            match pin {
                Pin::Auto => Ok(()),
                Pin::Node(name) if name.is_empty() => Err("a pin needs a node name".to_owned()),
                Pin::Node(_) => Ok(()),
                Pin::NodeId(prefix) if is_id_prefix(prefix) => Ok(()),
                Pin::NodeId(prefix) => Err(format!(
                    "{prefix} is not a node id prefix of at least {MIN_ID_PREFIX} hex characters"
                )),
            }
        }
        Operation::ClearPin { container, .. } => validate_container(container),
        Operation::SetNodeState { .. } => Ok(()),
        Operation::SetSecretsKey {
            generation,
            recipient,
            ..
        } => {
            if *generation == 0 {
                return Err("secrets key generation 0 is not allowed".to_owned());
            }
            // X25519 as §12 and Q17 decided; age 0.13 marks it deprecated in
            // favour of its post-quantum recipients.
            #[allow(deprecated)]
            let parsed = recipient.parse::<age::x25519::Recipient>();
            if parsed.is_err() {
                return Err(format!("{recipient} is not an age recipient"));
            }
            Ok(())
        }
        Operation::SetSecret {
            path, ciphertext, ..
        } => {
            if ciphertext.is_empty() {
                return Err(format!("secret {path} has no value"));
            }
            if ciphertext.len() > MAX_SECRET_CIPHERTEXT {
                return Err(format!(
                    "the value of secret {path} is larger than {} KiB",
                    MAX_SECRET_VALUE / 1024
                ));
            }
            Ok(())
        }
        Operation::DeleteSecret { .. } => Ok(()),
        Operation::Upgrade {
            version,
            binaries,
            rollback,
            ..
        } => {
            if semver::Version::parse(version).is_err() {
                return Err(format!("{version} is not a semantic version"));
            }
            if binaries.is_empty() && !rollback {
                return Err(format!("the upgrade to {version} has no binary"));
            }
            let mut targets = HashSet::new();
            for binary in binaries {
                if !targets.insert(&binary.target) {
                    return Err(format!(
                        "the upgrade to {version} has two binaries for {}",
                        binary.target
                    ));
                }
            }
            Ok(())
        }
        Operation::ApplyClusterConfig { config, .. } => {
            let mut selectors = HashSet::new();
            for section in &config.nodes {
                let (types::NodeSelector::Name(text) | types::NodeSelector::Id(text)) =
                    &section.selector;
                if text.is_empty() {
                    return Err("a node section names no node".to_owned());
                }
                if !selectors.insert(&section.selector) {
                    return Err(format!("two node sections for {}", section.selector));
                }
            }
            Ok(())
        }
        Operation::SetOsUpdates { policy, .. } => match policy {
            Some(policy) => policy.check(),
            None => Ok(()),
        },
    }
}

/// The largest value of a secret (D10.1).
pub const MAX_SECRET_VALUE: usize = 64 * 1024;
/// The largest ciphertext of a secret: its value plus room for age's header
/// and tags.
pub const MAX_SECRET_CIPHERTEXT: usize = MAX_SECRET_VALUE + 1024;

/// How many hex characters of a node id a `Pin::NodeId` names at least
/// (D8.7).
pub const MIN_ID_PREFIX: usize = 8;

/// Whether `prefix` can name a node: at least [`MIN_ID_PREFIX`] lowercase
/// hex characters, at most a whole id.
pub fn is_id_prefix(prefix: &str) -> bool {
    (MIN_ID_PREFIX..=64).contains(&prefix.len())
        && prefix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_container(container: &ContainerPath) -> Result<(), String> {
    if is_valid_segment(&container.name) {
        Ok(())
    } else {
        Err(format!("container name {} is not valid", container.name))
    }
}

/// The revocations in a set of operations (D4.4): for each revoked token
/// revocation id, the keep lists of the `RevokeKey`s that name it. Collected
/// before the main pass from every validly signed `RevokeKey` of the root
/// key, whatever its `seq` or outcome, so the order of operations does not
/// matter.
#[derive(Debug, Default)]
pub(crate) struct Revocations {
    by_id: BTreeMap<Vec<u8>, Vec<BTreeSet<OpHash>>>,
}

impl Revocations {
    pub(crate) fn of(ops: &BTreeMap<OpHash, SignedOperation>, authority: &Authority) -> Self {
        let mut revocations = Self::default();
        for (key, signed) in ops {
            if !signed.token.is_empty() || *key != signed.hash() {
                continue;
            }
            let Ok((
                signer,
                Operation::RevokeKey {
                    revocation_ids,
                    keep,
                    ..
                },
            )) = signed.verify()
            else {
                continue;
            };
            // The current root key, or a retired one whose rotation keeps
            // this revocation.
            let current = signer.key_data() == authority.root_key.key_data();
            let kept = authority.retired.iter().any(|(retired, keep)| {
                retired.key_data() == signer.key_data() && keep.contains(key)
            });
            if !current && !kept {
                continue;
            }
            for id in revocation_ids {
                revocations.by_id.entry(id).or_default().push(keep.clone());
            }
        }
        revocations
    }

    /// Whether `id` is revoked.
    pub(crate) fn contains(&self, id: &[u8]) -> bool {
        self.by_id.contains_key(id)
    }

    /// Whether the operation `hash`, signed with `token`, is invalid: its
    /// token carries a revoked id and a revocation of that id does not keep
    /// it.
    fn revokes(&self, hash: &OpHash, token: &[u8], authority: &Authority) -> bool {
        if token.is_empty() || self.by_id.is_empty() {
            return false;
        }
        crate::auth::revocation_ids(token, authority)
            .iter()
            .filter_map(|id| self.by_id.get(id))
            .flatten()
            .any(|keep| !keep.contains(hash))
    }
}

/// The operations that pass the one-operation checks, grouped by object and
/// in `(seq, clock, hash)` order, and the reasons of those that do not.
pub(crate) type Candidates<'a> = BTreeMap<ObjectId, Vec<Candidate<'a>>>;

pub(crate) fn candidates<'a>(
    ops: &'a BTreeMap<OpHash, SignedOperation>,
    authority: &Authority,
) -> (Candidates<'a>, BTreeMap<OpHash, String>) {
    let revocations = Revocations::of(ops, authority);
    let mut objects: Candidates = BTreeMap::new();
    let mut invalid = BTreeMap::new();
    for (key, signed) in ops {
        match check(key, signed, authority, &revocations) {
            Ok(candidate) => objects
                .entry(object_of(&candidate.operation))
                .or_default()
                .push(candidate),
            Err(reason) => {
                invalid.insert(*key, reason);
            }
        }
    }
    for candidates in objects.values_mut() {
        candidates.sort_by_key(Candidate::order);
    }
    (objects, invalid)
}

/// Folds a set of operations, keyed by their hash, into the cluster state.
/// Only the operations retention keeps count (`retention::retained`), so
/// every node gets the same result whether or not it already deleted the
/// others. Pure: logs nothing; callers report the outcomes.
pub fn fold(ops: &BTreeMap<OpHash, SignedOperation>, authority: &Authority) -> Snapshot {
    let revocations = Revocations::of(ops, authority);
    let (objects, invalid) = candidates(ops, authority);
    let retention = classify(ops, &objects, &invalid);
    let mut snapshot = Snapshot {
        pruned: ops.len() - retention.retained.len(),
        ..Snapshot::default()
    };
    for (key, reason) in invalid {
        snapshot.outcomes.insert(key, Outcome::Invalid { reason });
    }

    for (object, candidates) in &objects {
        if let Some(last) = candidates.iter().map(Candidate::seq).max() {
            snapshot.last_seq.insert(object.key(), last);
        }
        let mut first_of_seq: Option<(u64, OpHash)> = None;
        let mut pruned = Vec::new();
        for candidate in candidates {
            if !retention.retained.contains(&candidate.hash) {
                pruned.push(candidate.hash);
                continue;
            }
            let outcome = match first_of_seq {
                Some((seq, first)) if seq == candidate.seq() => Outcome::Conflict {
                    current: Some(first),
                },
                _ => {
                    first_of_seq = Some((candidate.seq(), candidate.hash));
                    apply(&mut snapshot, candidate)
                }
            };
            snapshot.outcomes.insert(candidate.hash, outcome);
        }
        // An old version of the object, or an old loser of a `seq`.
        for hash in pruned {
            let current = match retention.winner_of.get(&hash) {
                Some(winner) => Some(*winner),
                None => current_version(&snapshot, object),
            };
            snapshot
                .outcomes
                .insert(hash, Outcome::Conflict { current });
        }
    }
    // A key is revoked once any revocation names its token, even one that
    // lost its `seq`.
    for key in snapshot.keys.values_mut() {
        key.revoked |= revocations.contains(&key.revocation_id);
    }
    snapshot.revoked_ids = revocations.by_id.into_keys().collect();
    snapshot
}

/// The operation that set the object's current state, if any.
fn current_version(snapshot: &Snapshot, object: &ObjectId) -> Option<OpHash> {
    match object {
        ObjectId::Deployment(root) => snapshot
            .deployments
            .get(root)
            .map(|deployment| deployment.version)
            .or_else(|| snapshot.deleted_deployments.get(root).map(|t| t.version)),
        ObjectId::Key(name) => snapshot.keys.get(name).map(|key| key.version),
        ObjectId::Pin(container) => snapshot.pins.get(container).map(|pin| pin.version),
        ObjectId::NodeState(node) => snapshot.node_states.get(node).map(|info| info.version),
        ObjectId::SecretsKey => snapshot
            .secrets_keys
            .values()
            .max_by_key(|info| info.seq)
            .map(|info| info.version),
        ObjectId::Secret(path) => snapshot
            .secrets
            .get(path)
            .map(|secret| secret.version)
            .or_else(|| snapshot.deleted_secrets.get(path).map(|t| t.version)),
        ObjectId::Upgrade => snapshot.upgrade.as_ref().map(|upgrade| upgrade.op),
        ObjectId::ClusterConfig => snapshot
            .cluster_config
            .as_ref()
            .map(|config| config.version),
        ObjectId::OsUpdates => snapshot.os_updates.as_ref().map(|info| info.version),
    }
}

/// Applies the first operation of a `seq` on top of its object's state.
fn apply(snapshot: &mut Snapshot, candidate: &Candidate) -> Outcome {
    let (hash, seq) = (candidate.hash, candidate.seq());
    match &candidate.operation {
        Operation::Deploy {
            root, containers, ..
        } => {
            snapshot.deleted_deployments.remove(root);
            snapshot.deployments.insert(
                root.clone(),
                Deployment {
                    version: hash,
                    seq,
                    deploy_seq: seq,
                    containers: containers.clone(),
                    restarts: 0,
                },
            );
            Outcome::Applied
        }
        Operation::Redeploy { root, .. } => match snapshot.deployments.get_mut(root) {
            Some(deployment) => {
                deployment.version = hash;
                deployment.seq = seq;
                deployment.restarts =
                    u32::try_from(seq - deployment.deploy_seq).unwrap_or(u32::MAX);
                Outcome::Applied
            }
            None => no_deployment(root),
        },
        Operation::Undeploy { root, .. } => {
            let current = snapshot
                .deployments
                .get(root)
                .map(|d| d.seq)
                .or_else(|| snapshot.deleted_deployments.get(root).map(|t| t.seq))
                .unwrap_or(0);
            let live = snapshot.deployments.contains_key(root);
            if seq == current + 1 && !live {
                return no_deployment(root);
            }
            snapshot.deployments.remove(root);
            snapshot
                .deleted_deployments
                .insert(root.clone(), Tombstone { seq, version: hash });
            Outcome::Applied
        }
        Operation::RegisterKey {
            name,
            key,
            rights,
            spaces,
            expires_at,
            revocation_id,
            ..
        } => {
            snapshot.keys.insert(
                name.clone(),
                KeyInfo {
                    version: hash,
                    seq,
                    key: key.clone(),
                    rights: rights.clone(),
                    spaces: spaces.clone(),
                    expires_at: *expires_at,
                    revocation_id: revocation_id.clone(),
                    revoked: false,
                },
            );
            Outcome::Applied
        }
        Operation::RevokeKey { name, .. } => {
            if let Some(key) = snapshot.keys.get_mut(name) {
                key.version = hash;
                key.seq = seq;
                key.revoked = true;
            }
            Outcome::Applied
        }
        Operation::SetPin { container, pin, .. } => {
            snapshot.pins.insert(
                container.clone(),
                PinInfo {
                    version: hash,
                    seq,
                    pin: Some(pin.clone()),
                },
            );
            Outcome::Applied
        }
        Operation::ClearPin { container, .. } => {
            snapshot.pins.insert(
                container.clone(),
                PinInfo {
                    version: hash,
                    seq,
                    pin: None,
                },
            );
            Outcome::Applied
        }
        Operation::SetNodeState { node, state, .. } => {
            snapshot.node_states.insert(
                *node,
                NodeStateInfo {
                    version: hash,
                    seq,
                    state: *state,
                },
            );
            Outcome::Applied
        }
        Operation::SetSecretsKey {
            generation,
            recipient,
            wrapped,
            ..
        } => {
            let last = snapshot
                .secrets_keys
                .keys()
                .next_back()
                .copied()
                .unwrap_or(0);
            if *generation != last + 1 {
                return Outcome::Invalid {
                    reason: format!(
                        "secrets key generation {generation} does not follow generation {last}"
                    ),
                };
            }
            snapshot.secrets_keys.insert(
                *generation,
                SecretsKeyInfo {
                    version: hash,
                    seq,
                    recipient: recipient.clone(),
                    wrapped: wrapped.clone(),
                },
            );
            Outcome::Applied
        }
        Operation::SetSecret {
            path,
            generation,
            ciphertext,
            ..
        } => {
            if !snapshot.secrets_keys.contains_key(generation) {
                return Outcome::Invalid {
                    reason: format!("unknown secrets key generation {generation}"),
                };
            }
            snapshot.deleted_secrets.remove(path);
            snapshot.secrets.insert(
                path.clone(),
                SecretInfo {
                    version: hash,
                    seq,
                    generation: *generation,
                    ciphertext: ciphertext.clone(),
                },
            );
            Outcome::Applied
        }
        Operation::DeleteSecret { path, .. } => {
            let current = snapshot
                .secrets
                .get(path)
                .map(|secret| secret.seq)
                .or_else(|| snapshot.deleted_secrets.get(path).map(|t| t.seq))
                .unwrap_or(0);
            if seq == current + 1 && !snapshot.secrets.contains_key(path) {
                return Outcome::Invalid {
                    reason: format!("no secret named {path}"),
                };
            }
            snapshot.secrets.remove(path);
            snapshot
                .deleted_secrets
                .insert(path.clone(), Tombstone { seq, version: hash });
            Outcome::Applied
        }
        Operation::Upgrade {
            version,
            binaries,
            rollback,
            ..
        } => apply_upgrade(snapshot, hash, seq, version, binaries, *rollback),
        Operation::ApplyClusterConfig { config, .. } => {
            snapshot.cluster_config = Some(crate::ClusterConfigInfo {
                config: config.clone(),
                seq,
                version: hash,
            });
            Outcome::Applied
        }
        Operation::SetOsUpdates { policy, .. } => {
            snapshot.os_updates = Some(crate::OsUpdatesInfo {
                policy: policy.clone(),
                seq,
                version: hash,
            });
            Outcome::Applied
        }
    }
}

/// An upgrade publishes a newer version; a rollback goes back to an
/// earlier one (D12.1).
fn apply_upgrade(
    snapshot: &mut Snapshot,
    hash: OpHash,
    seq: u64,
    version: &str,
    binaries: &[crate::UpgradeBinary],
    rollback: bool,
) -> Outcome {
    // `validate` let only semantic versions through.
    let parse = |v: &str| semver::Version::parse(v).expect("validated");
    let new = parse(version);
    match &snapshot.upgrade {
        None if rollback => {
            return Outcome::Invalid {
                reason: format!("there is no upgrade to roll back to {version}"),
            };
        }
        None => {}
        Some(current) => {
            if new <= parse(&current.version) && !rollback {
                return Outcome::Invalid {
                    reason: format!("version {version} is not newer than {}", current.version),
                };
            }
            if rollback && new >= parse(&current.version) {
                return Outcome::Invalid {
                    reason: format!(
                        "a rollback to {version} must name a version older than {}",
                        current.version
                    ),
                };
            }
            // With binaries, a rollback names an earlier upgrade; without,
            // the version the nodes ran before (their `orchester.prev`).
            if rollback
                && !binaries.is_empty()
                && !current.published.iter().any(|p| p.version == version)
            {
                return Outcome::Invalid {
                    reason: format!("no earlier upgrade published version {version}"),
                };
            }
        }
    }
    let mut published = snapshot
        .upgrade
        .as_ref()
        .map(|upgrade| upgrade.published.clone())
        .unwrap_or_default();
    published.push(crate::PublishedUpgrade {
        version: version.to_owned(),
        binaries: binaries.to_vec(),
    });
    snapshot.upgrade = Some(crate::UpgradeInfo {
        op: hash,
        seq,
        version: version.to_owned(),
        binaries: binaries.to_vec(),
        rollback,
        published,
    });
    Outcome::Applied
}

fn no_deployment(root: &SpacePath) -> Outcome {
    Outcome::Invalid {
        reason: format!("no deployment named {root}"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::operation::tests::key;
    use crate::{Hlc, sign_with};
    use ssh_key::PrivateKey;
    use types::{Container, ContainerSpec};

    pub(crate) struct Signer {
        pub(crate) key: PrivateKey,
    }

    impl Signer {
        pub(crate) fn new() -> Self {
            Self { key: key() }
        }

        pub(crate) fn authority(&self) -> Authority {
            Authority::of(self.key.public_key().clone())
        }

        pub(crate) fn sign(&self, operation: Operation, wall_ms: u64) -> SignedOperation {
            sign_with(
                &self.key,
                &operation,
                vec![],
                Hlc {
                    wall_ms,
                    logical: 0,
                },
            )
        }
    }

    pub(crate) fn root(name: &str) -> SpacePath {
        name.parse().unwrap()
    }

    pub(crate) fn container(space: &str, name: &str) -> Container {
        Container {
            space: space.parse().unwrap(),
            name: name.to_owned(),
            spec: ContainerSpec {
                image: "nginx".to_owned(),
                replicas: 1,
                volumes: vec![],
                env: Default::default(),
                ports: vec![],
                resources: None,
                pin: None,
                proxy: None,
                backend: None,
                command: None,
                power: None,
                egress: Default::default(),
            },
        }
    }

    pub(crate) fn deploy(name: &str, image: &str, seq: u64) -> Operation {
        let mut web = container(name, "web");
        web.spec.image = image.to_owned();
        Operation::Deploy {
            root: root(name),
            containers: vec![web],
            seq,
        }
    }

    pub(crate) fn undeploy(name: &str, seq: u64) -> Operation {
        Operation::Undeploy {
            root: root(name),
            seq,
        }
    }

    pub(crate) fn redeploy(name: &str, seq: u64) -> Operation {
        Operation::Redeploy {
            root: root(name),
            seq,
        }
    }

    pub(crate) fn register_key(name: &str, key: &PrivateKey, seq: u64) -> Operation {
        Operation::RegisterKey {
            name: name.to_owned(),
            key: crate::auth::key_text(key.public_key()),
            rights: vec!["deploy".to_owned()],
            spaces: vec![root("my-app")],
            expires_at: None,
            revocation_id: vec![seq as u8 + 1; 64],
            seq,
        }
    }

    pub(crate) fn revoke_key(
        name: &str,
        token: &[u8],
        root: &Signer,
        keep: &[&SignedOperation],
        seq: u64,
    ) -> Operation {
        Operation::RevokeKey {
            name: name.to_owned(),
            revocation_ids: vec![crate::auth::revocation_ids(token, &root.authority())[0].clone()],
            keep: keep.iter().map(|op| op.hash()).collect(),
            seq,
        }
    }

    /// A key `ci` registered by `root`, its token for `deploy` in `my-app`
    /// and the registration.
    pub(crate) fn delegated(root: &Signer) -> (PrivateKey, Vec<u8>, SignedOperation) {
        let k = Signer::new().key;
        let token = crate::auth::tests::mint(
            &root.key,
            &k,
            "right(\"deploy\");\nspace_prefix(\"my-app\");",
        );
        let registered = root.sign(register_key("ci", &k, 1), 1);
        (k, token, registered)
    }

    pub(crate) fn set(ops: &[&SignedOperation]) -> BTreeMap<OpHash, SignedOperation> {
        ops.iter().map(|op| (op.hash(), (*op).clone())).collect()
    }

    fn image(snapshot: &Snapshot, name: &str) -> Option<String> {
        snapshot
            .deployments
            .get(&root(name))
            .map(|d| d.containers[0].spec.image.clone())
    }

    fn permutations(items: &[SignedOperation]) -> Vec<Vec<SignedOperation>> {
        if items.len() <= 1 {
            return vec![items.to_vec()];
        }
        let mut all = Vec::new();
        for i in 0..items.len() {
            let mut rest = items.to_vec();
            let first = rest.remove(i);
            for mut tail in permutations(&rest) {
                tail.insert(0, first.clone());
                all.push(tail);
            }
        }
        all
    }

    #[test]
    fn the_same_operations_fold_to_the_same_snapshot_in_any_order() {
        let signer = Signer::new();
        let ops = vec![
            signer.sign(deploy("a", "a:1", 1), 1),
            signer.sign(deploy("b", "b:1", 1), 2),
            signer.sign(redeploy("a", 2), 3),
            signer.sign(undeploy("b", 2), 4),
            signer.sign(deploy("a", "a:2", 2), 5),
        ];

        let expected = fold(&set(&ops.iter().collect::<Vec<_>>()), &signer.authority());
        for order in permutations(&ops) {
            let mut map = BTreeMap::new();
            for op in order {
                map.insert(op.hash(), op);
            }
            assert_eq!(fold(&map, &signer.authority()), expected);
        }

        assert_eq!(expected.deployments[&root("a")].restarts, 1);
        assert_eq!(
            expected.outcomes[&ops[4].hash()],
            Outcome::Conflict {
                current: Some(ops[2].hash())
            }
        );
        assert!(expected.deleted_deployments.contains_key(&root("b")));
        assert_eq!(expected.outcomes.len(), 5);
    }

    #[test]
    fn an_operation_not_signed_by_the_root_key_is_invalid() {
        let root_signer = Signer::new();
        let other = Signer::new().sign(deploy("a", "a:1", 1), 1);

        let snapshot = fold(&set(&[&other]), &root_signer.authority());

        assert_eq!(
            snapshot.outcomes[&other.hash()],
            Outcome::Invalid {
                reason: "not signed by the root key".to_owned()
            }
        );
        assert!(snapshot.deployments.is_empty());
    }

    #[test]
    fn a_delegated_deploy_is_applied_and_a_foreign_one_is_invalid() {
        use crate::auth::tests::{clock, mint};
        let root_signer = Signer::new();
        let k = Signer::new().key;
        let token = mint(
            &root_signer.key,
            &k,
            "right(\"deploy\");\nspace_prefix(\"a\");",
        );
        let foreign_token = mint(
            &Signer::new().key,
            &k,
            "right(\"deploy\");\nspace_prefix(\"b\");",
        );
        let delegated = sign_with(&k, &deploy("a", "a:1", 1), token, clock(1));
        let foreign = sign_with(&k, &deploy("b", "b:1", 1), foreign_token, clock(2));

        let snapshot = fold(&set(&[&delegated, &foreign]), &root_signer.authority());

        assert_eq!(snapshot.outcomes[&delegated.hash()], Outcome::Applied);
        assert_eq!(image(&snapshot, "a").as_deref(), Some("a:1"));
        assert_eq!(
            snapshot.outcomes[&foreign.hash()],
            Outcome::Invalid {
                reason: "the delegation token is not signed by the root key".to_owned()
            }
        );
        assert!(!snapshot.deployments.contains_key(&root("b")));
    }

    #[test]
    fn register_key_needs_the_root_key() {
        use crate::auth::tests::{clock, mint};
        let root_signer = Signer::new();
        let k = Signer::new().key;
        let token = mint(
            &root_signer.key,
            &k,
            "right(\"deploy\");\nall_spaces(true);",
        );
        let by_root = root_signer.sign(register_key("ci", &k, 1), 1);
        let by_k = sign_with(&k, &register_key("other", &k, 1), token, clock(2));

        let snapshot = fold(&set(&[&by_root, &by_k]), &root_signer.authority());

        assert_eq!(snapshot.outcomes[&by_root.hash()], Outcome::Applied);
        let ci = &snapshot.keys["ci"];
        assert_eq!((ci.seq, ci.version, ci.revoked), (1, by_root.hash(), false));
        assert!(matches!(
            &snapshot.outcomes[&by_k.hash()],
            Outcome::Invalid { reason } if reason.contains("only the root key")
        ));
        assert!(!snapshot.keys.contains_key("other"));
    }

    #[test]
    fn a_revoked_key_cannot_sign_new_operations() {
        use crate::auth::tests::clock;
        let root_signer = Signer::new();
        let (k, token, registered) = delegated(&root_signer);
        let first = sign_with(&k, &deploy("my-app", "a", 1), token.clone(), clock(10));
        let revoked = root_signer.sign(revoke_key("ci", &token, &root_signer, &[&first], 2), 20);
        let later = sign_with(&k, &deploy("my-app", "b", 2), token, clock(30));

        let snapshot = fold(
            &set(&[&registered, &first, &revoked, &later]),
            &root_signer.authority(),
        );

        assert_eq!(snapshot.outcomes[&first.hash()], Outcome::Applied);
        assert_eq!(snapshot.outcomes[&revoked.hash()], Outcome::Applied);
        assert_eq!(
            snapshot.outcomes[&later.hash()],
            Outcome::Invalid {
                reason: "signed with a revoked key".to_owned()
            }
        );
        assert_eq!(image(&snapshot, "my-app").as_deref(), Some("a"));
        assert!(snapshot.keys["ci"].revoked);
    }

    #[test]
    fn a_backdated_operation_of_a_revoked_key_is_invalid() {
        use crate::auth::tests::clock;
        let root_signer = Signer::new();
        let (k, token, registered) = delegated(&root_signer);
        let first = sign_with(&k, &deploy("my-app", "a", 1), token.clone(), clock(10));
        let revoked = root_signer.sign(revoke_key("ci", &token, &root_signer, &[&first], 2), 20);
        // Signed after the revocation, with a clock before it.
        let backdated = sign_with(&k, &deploy("my-app", "b", 2), token, clock(15));

        let snapshot = fold(
            &set(&[&registered, &first, &revoked, &backdated]),
            &root_signer.authority(),
        );

        assert_eq!(
            snapshot.outcomes[&backdated.hash()],
            Outcome::Invalid {
                reason: "signed with a revoked key".to_owned()
            }
        );
        assert_eq!(snapshot.outcomes[&first.hash()], Outcome::Applied);
        assert_eq!(image(&snapshot, "my-app").as_deref(), Some("a"));
    }

    #[test]
    fn revocation_does_not_depend_on_order() {
        use crate::auth::tests::clock;
        let root_signer = Signer::new();
        let (k, token, registered) = delegated(&root_signer);
        let first = sign_with(&k, &deploy("my-app", "a", 1), token.clone(), clock(10));
        let second = sign_with(&k, &redeploy("my-app", 2), token.clone(), clock(20));
        let other = sign_with(&k, &deploy("my-app", "c", 3), token.clone(), clock(30));
        let before = root_signer.sign(revoke_key("ci", &token, &root_signer, &[&first], 2), 5);
        let after = root_signer.sign(revoke_key("ci", &token, &root_signer, &[&first], 2), 50);

        // The set is keyed by hash, so only the clocks can order it.
        let fold_with = |revocation: &SignedOperation| {
            let ops = [&registered, &first, &second, &other, revocation];
            fold(&set(&ops), &root_signer.authority())
        };
        let early = fold_with(&before);
        let late = fold_with(&after);

        assert_eq!(early.deployments, late.deployments);
        for op in [&first, &second, &other] {
            assert_eq!(early.outcomes[&op.hash()], late.outcomes[&op.hash()]);
        }
        assert_eq!(early.outcomes[&first.hash()], Outcome::Applied);
        assert!(matches!(
            early.outcomes[&second.hash()],
            Outcome::Invalid { .. }
        ));
        assert!(early.keys["ci"].revoked && late.keys["ci"].revoked);
        assert_eq!(image(&early, "my-app").as_deref(), Some("a"));
    }

    #[test]
    fn operations_of_a_retired_root_key_count_only_if_kept() {
        use crate::auth::tests::{clock, mint};
        let old = Signer::new();
        let new = Signer::new();
        let kept = old.sign(deploy("kept", "a", 1), 1);
        let dropped = old.sign(deploy("dropped", "b", 1), 2);
        let after = old.sign(deploy("after", "c", 1), 100);
        let by_new = new.sign(deploy("new", "d", 1), 101);
        // A token the old root key minted, used after the rotation.
        let k = Signer::new().key;
        let token = mint(
            &old.key,
            &k,
            "right(\"deploy\");\nspace_prefix(\"my-app\");",
        );
        let delegated = sign_with(&k, &deploy("my-app", "e", 1), token, clock(102));
        let authority = Authority {
            root_key: new.key.public_key().clone(),
            retired: vec![(
                old.key.public_key().clone(),
                std::collections::BTreeSet::from([kept.hash()]),
            )],
        };

        let ops = set(&[&kept, &dropped, &after, &by_new, &delegated]);
        let snapshot = fold(&ops, &authority);

        let retired = Outcome::Invalid {
            reason: "signed with a retired root key".to_owned(),
        };
        assert_eq!(snapshot.outcomes[&kept.hash()], Outcome::Applied);
        assert_eq!(snapshot.outcomes[&by_new.hash()], Outcome::Applied);
        for op in [&dropped, &after, &delegated] {
            assert_eq!(snapshot.outcomes[&op.hash()], retired);
        }
        let live: Vec<&str> = snapshot.deployments.keys().map(SpacePath::as_str).collect();
        assert_eq!(live, ["kept", "new"]);
        // Without the rotation, every one of them counts.
        let before = fold(&ops, &old.authority());
        assert_eq!(before.outcomes[&dropped.hash()], Outcome::Applied);
    }

    #[test]
    fn a_second_operation_with_the_same_seq_conflicts() {
        let signer = Signer::new();
        let a = signer.sign(deploy("app", "a", 1), 1);
        let b = signer.sign(deploy("app", "b", 2), 2);
        let c = signer.sign(deploy("app", "c", 2), 3);

        let snapshot = fold(&set(&[&a, &b, &c]), &signer.authority());

        assert_eq!(
            snapshot.outcomes[&c.hash()],
            Outcome::Conflict {
                current: Some(b.hash())
            }
        );
        assert_eq!(snapshot.outcomes[&b.hash()], Outcome::Applied);
        assert_eq!(image(&snapshot, "app").as_deref(), Some("b"));
        assert_eq!(snapshot.deployments[&root("app")].version, b.hash());
    }

    #[test]
    fn an_old_operation_cannot_roll_back_a_deployment() {
        let signer = Signer::new();
        let first = signer.sign(deploy("app", "a", 1), 1);
        let second = signer.sign(deploy("app", "b", 2), 2);
        let replayed = signer.sign(deploy("app", "a", 1), 10);

        let snapshot = fold(&set(&[&first, &second, &replayed]), &signer.authority());

        assert!(matches!(
            snapshot.outcomes[&replayed.hash()],
            Outcome::Conflict { .. }
        ));
        assert_eq!(image(&snapshot, "app").as_deref(), Some("b"));
    }

    #[test]
    fn a_gap_in_the_sequence_applies_on_top() {
        let signer = Signer::new();
        let first = signer.sign(deploy("app", "a", 1), 1);
        let fourth = signer.sign(deploy("app", "d", 4), 2);

        let snapshot = fold(&set(&[&first, &fourth]), &signer.authority());
        assert_eq!(image(&snapshot, "app").as_deref(), Some("d"));
        assert_eq!(snapshot.deployments[&root("app")].seq, 4);

        let sixth = signer.sign(redeploy("app", 6), 3);
        let snapshot = fold(&set(&[&first, &fourth, &sixth]), &signer.authority());
        assert_eq!(snapshot.outcomes[&sixth.hash()], Outcome::Applied);
        assert_eq!(snapshot.deployments[&root("app")].restarts, 2);
    }

    #[test]
    fn a_deploy_after_an_undeploy_continues_the_sequence() {
        let signer = Signer::new();
        let first = signer.sign(deploy("app", "a", 1), 1);
        let gone = signer.sign(undeploy("app", 2), 2);
        let again = signer.sign(deploy("app", "c", 3), 3);
        let replayed = signer.sign(deploy("app", "a", 1), 4);

        let snapshot = fold(
            &set(&[&first, &gone, &again, &replayed]),
            &signer.authority(),
        );

        assert_eq!(snapshot.outcomes[&again.hash()], Outcome::Applied);
        assert_eq!(image(&snapshot, "app").as_deref(), Some("c"));
        assert!(!snapshot.deleted_deployments.contains_key(&root("app")));
        assert!(matches!(
            snapshot.outcomes[&replayed.hash()],
            Outcome::Conflict { .. }
        ));
    }

    #[test]
    fn undeploy_removes_and_redeploy_counts_restarts() {
        let signer = Signer::new();
        let first = signer.sign(deploy("app", "a", 1), 1);
        let one = signer.sign(redeploy("app", 2), 2);
        let two = signer.sign(redeploy("app", 3), 3);

        let snapshot = fold(&set(&[&first, &one, &two]), &signer.authority());
        let deployment = &snapshot.deployments[&root("app")];
        assert_eq!(deployment.restarts, 2);
        assert_eq!(deployment.version, two.hash());

        let gone = signer.sign(undeploy("app", 4), 4);
        let snapshot = fold(&set(&[&first, &one, &two, &gone]), &signer.authority());
        assert!(snapshot.deployments.is_empty());
        assert_eq!(
            snapshot.deleted_deployments[&root("app")],
            Tombstone {
                seq: 4,
                version: gone.hash()
            }
        );
    }

    #[test]
    fn an_undeploy_or_redeploy_of_nothing_is_invalid() {
        let signer = Signer::new();
        let gone = signer.sign(undeploy("app", 1), 1);
        let again = signer.sign(redeploy("app", 1), 2);
        let zero = signer.sign(deploy("other", "x", 0), 3);

        let snapshot = fold(&set(&[&gone]), &signer.authority());
        assert_eq!(
            snapshot.outcomes[&gone.hash()],
            Outcome::Invalid {
                reason: "no deployment named app".to_owned()
            }
        );
        let snapshot = fold(&set(&[&again, &zero]), &signer.authority());
        assert_eq!(
            snapshot.outcomes[&again.hash()],
            Outcome::Invalid {
                reason: "no deployment named app".to_owned()
            }
        );
        assert_eq!(
            snapshot.outcomes[&zero.hash()],
            Outcome::Invalid {
                reason: "sequence 0 is not allowed".to_owned()
            }
        );
    }

    #[test]
    fn an_undeploy_after_a_gap_applies_as_a_tombstone() {
        let signer = Signer::new();
        let gone = signer.sign(undeploy("app", 3), 1);

        let snapshot = fold(&set(&[&gone]), &signer.authority());

        assert_eq!(snapshot.outcomes[&gone.hash()], Outcome::Applied);
        assert_eq!(snapshot.deleted_deployments[&root("app")].seq, 3);
    }

    pub(crate) fn web() -> ContainerPath {
        ContainerPath::new(root("my-app"), "web")
    }

    #[test]
    fn set_and_clear_pin() {
        let signer = Signer::new();
        let pinned = signer.sign(
            Operation::SetPin {
                container: web(),
                pin: Pin::Node("node-2".to_owned()),
                seq: 1,
            },
            1,
        );
        let cleared = signer.sign(
            Operation::ClearPin {
                container: web(),
                seq: 2,
            },
            2,
        );
        let replayed = signer.sign(
            Operation::SetPin {
                container: web(),
                pin: Pin::Auto,
                seq: 1,
            },
            3,
        );
        let short = signer.sign(
            Operation::SetPin {
                container: web(),
                pin: Pin::NodeId("abc".to_owned()),
                seq: 3,
            },
            4,
        );

        let snapshot = fold(&set(&[&pinned]), &signer.authority());
        assert_eq!(snapshot.outcomes[&pinned.hash()], Outcome::Applied);
        assert_eq!(
            snapshot.pins[&web()],
            PinInfo {
                version: pinned.hash(),
                seq: 1,
                pin: Some(Pin::Node("node-2".to_owned())),
            }
        );

        let snapshot = fold(
            &set(&[&pinned, &cleared, &replayed, &short]),
            &signer.authority(),
        );
        assert_eq!(snapshot.outcomes[&cleared.hash()], Outcome::Applied);
        assert_eq!(
            snapshot.pins[&web()],
            PinInfo {
                version: cleared.hash(),
                seq: 2,
                pin: None,
            }
        );
        assert!(matches!(
            snapshot.outcomes[&replayed.hash()],
            Outcome::Conflict { .. }
        ));
        assert!(matches!(
            snapshot.outcomes[&short.hash()],
            Outcome::Invalid { .. }
        ));
    }

    #[test]
    fn a_deploy_with_a_container_outside_its_root_is_invalid() {
        let signer = Signer::new();
        let outside = signer.sign(
            Operation::Deploy {
                root: root("my-app"),
                containers: vec![container("other", "x")],
                seq: 1,
            },
            1,
        );
        let prefix = signer.sign(
            Operation::Deploy {
                root: root("my-app"),
                containers: vec![container("my-app-2", "x")],
                seq: 1,
            },
            2,
        );
        let twice = signer.sign(
            Operation::Deploy {
                root: root("my-app"),
                containers: vec![container("my-app/api", "x"), container("my-app/api", "x")],
                seq: 1,
            },
            3,
        );

        let snapshot = fold(&set(&[&outside, &prefix, &twice]), &signer.authority());

        assert_eq!(
            snapshot.outcomes[&outside.hash()],
            Outcome::Invalid {
                reason: "container other/x is outside my-app".to_owned()
            }
        );
        assert_eq!(
            snapshot.outcomes[&prefix.hash()],
            Outcome::Invalid {
                reason: "container my-app-2/x is outside my-app".to_owned()
            }
        );
        assert_eq!(
            snapshot.outcomes[&twice.hash()],
            Outcome::Invalid {
                reason: "container my-app/api/x is defined twice".to_owned()
            }
        );
        assert!(snapshot.deployments.is_empty());
    }

    #[test]
    fn an_entry_under_the_wrong_hash_is_invalid() {
        let signer = Signer::new();
        let op = signer.sign(deploy("app", "a", 1), 1);
        let other = OpHash([7; 32]);
        let mut ops = BTreeMap::new();
        ops.insert(other, op);

        let snapshot = fold(&ops, &signer.authority());

        assert_eq!(
            snapshot.outcomes[&other],
            Outcome::Invalid {
                reason: "stored under another hash".to_owned()
            }
        );
        assert!(snapshot.deployments.is_empty());
    }

    fn only(
        ops: &BTreeMap<OpHash, SignedOperation>,
        kept: &std::collections::BTreeSet<OpHash>,
    ) -> BTreeMap<OpHash, SignedOperation> {
        ops.iter()
            .filter(|(hash, _)| kept.contains(hash))
            .map(|(hash, op)| (*hash, op.clone()))
            .collect()
    }

    #[test]
    fn pruning_does_not_change_the_snapshot() {
        let signer = Signer::new();
        let mut ops = vec![signer.sign(deploy("app", "a", 1), 1)];
        for seq in 2..=9 {
            ops.push(signer.sign(redeploy("app", seq), seq));
        }
        for seq in 1..=7 {
            ops.push(signer.sign(deploy("web", &format!("w{seq}"), seq), 100 + seq));
        }
        ops.push(signer.sign(deploy("web", "loser", 7), 200));
        ops.push(signer.sign(deploy("gone", "g", 1), 1));
        for seq in 2..=7 {
            ops.push(signer.sign(undeploy("gone", seq), 300 + seq));
        }
        let all = set(&ops.iter().collect::<Vec<_>>());

        let kept = crate::retained(&all, &signer.authority());
        let full = fold(&all, &signer.authority());
        let pruned = fold(&only(&all, &kept), &signer.authority());

        assert!(kept.len() < all.len());
        assert_eq!(full.pruned, all.len() - kept.len());
        assert_eq!(pruned.pruned, 0);
        assert_eq!(pruned.deployments, full.deployments);
        assert_eq!(pruned.deleted_deployments, full.deleted_deployments);
        assert_eq!(full.deployments[&root("app")].restarts, 8);
        assert_eq!(image(&full, "web").as_deref(), Some("w7"));
        for hash in &kept {
            assert_eq!(pruned.outcomes[hash], full.outcomes[hash]);
        }
    }

    #[test]
    fn a_replayed_pruned_operation_cannot_roll_back() {
        let signer = Signer::new();
        let ops: Vec<SignedOperation> = (1..=8)
            .map(|seq| signer.sign(deploy("app", &format!("v{seq}"), seq), seq))
            .collect();
        let all = set(&ops.iter().collect::<Vec<_>>());
        let kept = crate::retained(&all, &signer.authority());
        let mut pruned = only(&all, &kept);
        for op in &ops[..3] {
            assert!(!pruned.contains_key(&op.hash()));
        }

        let replayed = &ops[1];
        pruned.insert(replayed.hash(), replayed.clone());
        let snapshot = fold(&pruned, &signer.authority());

        assert_eq!(
            snapshot.outcomes[&replayed.hash()],
            Outcome::Conflict {
                current: Some(ops[7].hash())
            }
        );
        let deployment = &snapshot.deployments[&root("app")];
        assert_eq!(deployment.seq, 8);
        assert_eq!(image(&snapshot, "app").as_deref(), Some("v8"));
    }

    #[allow(deprecated)]
    pub(crate) fn recipient() -> String {
        age::x25519::Identity::generate().to_public().to_string()
    }

    pub(crate) fn set_secrets_key(generation: u32, seq: u64) -> Operation {
        Operation::SetSecretsKey {
            generation,
            recipient: recipient(),
            wrapped: vec![([7; 32], vec![1, 2, 3])],
            seq,
        }
    }

    pub(crate) fn set_secret(path: &str, generation: u32, seq: u64) -> Operation {
        Operation::SetSecret {
            path: path.parse().unwrap(),
            generation,
            ciphertext: vec![4, 5, 6],
            seq,
        }
    }

    #[test]
    fn secrets_key_generations_must_count_up() {
        let signer = Signer::new();
        let skipped_first = signer.sign(set_secrets_key(2, 1), 1);
        let alone = fold(&set(&[&skipped_first]), &signer.authority());
        assert!(
            matches!(
                &alone.outcomes[&skipped_first.hash()],
                Outcome::Invalid { .. }
            ),
            "{:?}",
            alone.outcomes
        );
        assert!(alone.secrets_keys.is_empty());

        let first = signer.sign(set_secrets_key(1, 1), 1);
        let skipped = signer.sign(set_secrets_key(3, 2), 2);
        let second = signer.sign(set_secrets_key(2, 3), 3);
        let again = signer.sign(set_secrets_key(2, 4), 4);

        let snapshot = fold(
            &set(&[&first, &skipped, &second, &again]),
            &signer.authority(),
        );

        assert_eq!(snapshot.outcomes[&first.hash()], Outcome::Applied);
        assert_eq!(snapshot.outcomes[&second.hash()], Outcome::Applied);
        for refused in [&skipped, &again] {
            assert!(
                matches!(&snapshot.outcomes[&refused.hash()], Outcome::Invalid { .. }),
                "{:?}",
                snapshot.outcomes[&refused.hash()]
            );
        }
        assert_eq!(
            snapshot.secrets_keys.keys().copied().collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(snapshot.secrets_keys[&2].version, second.hash());
        let Operation::SetSecretsKey { recipient, .. } = second.verify().unwrap().1 else {
            unreachable!()
        };
        assert_eq!(snapshot.secrets_keys[&2].recipient, recipient);
        assert_eq!(
            snapshot.secrets_keys[&1].wrapped,
            vec![([7; 32], vec![1, 2, 3])]
        );

        // A recipient that is not an age recipient is refused outright.
        let bad = signer.sign(
            Operation::SetSecretsKey {
                generation: 3,
                recipient: "not a recipient".to_owned(),
                wrapped: Vec::new(),
                seq: 5,
            },
            5,
        );
        let snapshot = fold(&set(&[&first, &second, &bad]), &signer.authority());
        assert!(matches!(
            &snapshot.outcomes[&bad.hash()],
            Outcome::Invalid { .. }
        ));
    }

    #[test]
    fn a_secret_of_an_unknown_generation_is_invalid() {
        let signer = Signer::new();
        let key = signer.sign(set_secrets_key(1, 1), 1);
        let unknown = signer.sign(set_secret("my-app/db_password", 2, 1), 2);
        let known = signer.sign(set_secret("my-app/db_password", 1, 2), 3);

        let snapshot = fold(&set(&[&key, &unknown, &known]), &signer.authority());

        assert_eq!(
            snapshot.outcomes[&unknown.hash()],
            Outcome::Invalid {
                reason: "unknown secrets key generation 2".to_owned()
            }
        );
        assert_eq!(snapshot.outcomes[&known.hash()], Outcome::Applied);
        let path: SecretPath = "my-app/db_password".parse().unwrap();
        assert_eq!(snapshot.secrets[&path].generation, 1);
        assert_eq!(snapshot.secrets[&path].ciphertext, vec![4, 5, 6]);
        assert_eq!(snapshot.secrets[&path].seq, 2);

        // Without any secrets key, every secret is of an unknown generation.
        let alone = fold(&set(&[&known]), &signer.authority());
        assert!(alone.secrets.is_empty());

        // Deleting keeps the sequence going.
        let deleted = signer.sign(
            Operation::DeleteSecret {
                path: path.clone(),
                seq: 3,
            },
            4,
        );
        let snapshot = fold(&set(&[&key, &known, &deleted]), &signer.authority());
        assert_eq!(snapshot.outcomes[&deleted.hash()], Outcome::Applied);
        assert!(snapshot.secrets.is_empty());
        assert_eq!(snapshot.deleted_secrets[&path].seq, 3);
        // A value over 64 KiB is refused.
        let huge = signer.sign(
            Operation::SetSecret {
                path,
                generation: 1,
                ciphertext: vec![0; 128 * 1024],
                seq: 4,
            },
            5,
        );
        let snapshot = fold(&set(&[&key, &known, &huge]), &signer.authority());
        assert!(matches!(
            &snapshot.outcomes[&huge.hash()],
            Outcome::Invalid { .. }
        ));
    }

    #[test]
    fn a_cluster_wide_secret_needs_cluster_wide_scope() {
        use crate::auth::tests::{clock, mint};
        let root_signer = Signer::new();
        let k = Signer::new().key;
        let token = mint(
            &root_signer.key,
            &k,
            "right(\"secrets\");\nspace_prefix(\"my-app\");",
        );
        let key = root_signer.sign(set_secrets_key(1, 1), 1);
        let scoped = sign_with(&k, &set_secret("my-app/x", 1, 1), token.clone(), clock(2));
        let cluster_wide = sign_with(&k, &set_secret("x", 1, 1), token.clone(), clock(3));
        let new_key = sign_with(&k, &set_secrets_key(2, 2), token, clock(4));

        let snapshot = fold(
            &set(&[&key, &scoped, &cluster_wide, &new_key]),
            &root_signer.authority(),
        );

        assert_eq!(snapshot.outcomes[&scoped.hash()], Outcome::Applied);
        for refused in [&cluster_wide, &new_key] {
            assert!(
                matches!(&snapshot.outcomes[&refused.hash()], Outcome::Invalid { .. }),
                "{:?}",
                snapshot.outcomes[&refused.hash()]
            );
        }
        assert!(snapshot.secrets.contains_key(&"my-app/x".parse().unwrap()));
        assert!(!snapshot.secrets.contains_key(&"x".parse().unwrap()));
        assert_eq!(snapshot.secrets_keys.len(), 1);
    }

    pub(crate) fn upgrade(version: &str, binaries: u8, rollback: bool, seq: u64) -> Operation {
        Operation::Upgrade {
            version: version.to_owned(),
            binaries: (0..binaries)
                .map(|n| crate::UpgradeBinary {
                    target: format!("target-{n}"),
                    hash: [n; 32],
                    size: 1000 + u64::from(n),
                })
                .collect(),
            rollback,
            seq,
        }
    }

    fn invalid(snapshot: &Snapshot, op: &SignedOperation) -> String {
        match &snapshot.outcomes[&op.hash()] {
            Outcome::Invalid { reason } => reason.clone(),
            other => panic!("{other:?}"),
        }
    }

    fn target(snapshot: &Snapshot) -> Option<(String, bool)> {
        snapshot
            .upgrade
            .as_ref()
            .map(|upgrade| (upgrade.version.clone(), upgrade.rollback))
    }

    #[test]
    fn an_upgrade_needs_the_upgrade_right() {
        use crate::auth::tests::{clock, mint};
        let root_signer = Signer::new();
        let k = Signer::new().key;
        let all = mint(
            &root_signer.key,
            &k,
            "right(\"upgrade\");\nall_spaces(true);",
        );
        let scoped = mint(
            &root_signer.key,
            &k,
            "right(\"upgrade\");\nspace_prefix(\"my-app\");",
        );
        let deployer = mint(
            &root_signer.key,
            &k,
            "right(\"deploy\");\nall_spaces(true);",
        );
        let by_root = root_signer.sign(upgrade("1.1.0", 1, false, 1), 1);
        let allowed = sign_with(&k, &upgrade("1.2.0", 1, false, 2), all, clock(2));
        let only_a_space = sign_with(&k, &upgrade("1.3.0", 1, false, 3), scoped, clock(3));
        let other_right = sign_with(&k, &upgrade("1.3.0", 1, false, 3), deployer, clock(4));

        let snapshot = fold(
            &set(&[&by_root, &allowed, &only_a_space, &other_right]),
            &root_signer.authority(),
        );

        assert_eq!(snapshot.outcomes[&by_root.hash()], Outcome::Applied);
        assert_eq!(snapshot.outcomes[&allowed.hash()], Outcome::Applied);
        for refused in [&only_a_space, &other_right] {
            invalid(&snapshot, refused);
        }
        assert_eq!(target(&snapshot), Some(("1.2.0".to_owned(), false)));
        let upgrade = snapshot.upgrade.as_ref().unwrap();
        assert_eq!(upgrade.op, allowed.hash());
        assert_eq!(upgrade.binaries.len(), 1);
        assert_eq!(upgrade.binaries[0].size, 1000);
    }

    fn os_updates(window: Option<(u16, u16)>, seq: u64) -> Operation {
        Operation::SetOsUpdates {
            policy: Some(types::OsUpdatePolicy {
                window,
                soak_secs: 24 * 60 * 60,
                strict_window: false,
                source: "https://releases.example".into(),
            }),
            seq,
        }
    }

    #[test]
    fn os_updates_need_the_upgrade_right() {
        use crate::auth::tests::{clock, mint};
        let root_signer = Signer::new();
        let k = Signer::new().key;
        let token = |code| mint(&root_signer.key, &k, code);
        let all = token("right(\"upgrade\");\nall_spaces(true);");
        let scoped = token("right(\"upgrade\");\nspace_prefix(\"my-app\");");
        let deployer = token("right(\"deploy\");\nall_spaces(true);");
        let night = Some((120, 300));
        let allowed = sign_with(&k, &os_updates(night, 1), all.clone(), clock(1));
        let only_a_space = sign_with(&k, &os_updates(None, 2), scoped, clock(2));
        let other_right = sign_with(&k, &os_updates(None, 2), deployer, clock(3));
        let no_time_of_day = sign_with(&k, &os_updates(Some((0, 1440)), 2), all, clock(4));

        let mut ops = vec![&allowed, &only_a_space, &other_right, &no_time_of_day];
        let snapshot = fold(&set(&ops), &root_signer.authority());
        assert_eq!(snapshot.outcomes[&allowed.hash()], Outcome::Applied);
        for refused in &ops[1..] {
            invalid(&snapshot, refused);
        }
        let policy = snapshot.os_updates.unwrap().policy.unwrap();
        assert_eq!(policy.window, night);

        let off = Operation::SetOsUpdates {
            policy: None,
            seq: 3,
        };
        let off = root_signer.sign(off, 5);
        ops.push(&off);
        let snapshot = fold(&set(&ops), &root_signer.authority());
        assert_eq!(snapshot.os_updates.unwrap().policy, None);
    }

    #[test]
    fn an_older_version_is_refused_unless_it_is_a_rollback() {
        let signer = Signer::new();
        let first = signer.sign(upgrade("1.2.0", 1, false, 1), 1);
        let same = signer.sign(upgrade("1.2.0", 1, false, 2), 2);
        let older = signer.sign(upgrade("1.1.9", 1, false, 3), 3);
        let not_semver = signer.sign(upgrade("latest", 1, false, 4), 4);

        let snapshot = fold(
            &set(&[&first, &same, &older, &not_semver]),
            &signer.authority(),
        );

        assert_eq!(
            invalid(&snapshot, &same),
            "version 1.2.0 is not newer than 1.2.0"
        );
        assert_eq!(
            invalid(&snapshot, &older),
            "version 1.1.9 is not newer than 1.2.0"
        );
        assert!(invalid(&snapshot, &not_semver).contains("latest"));
        assert_eq!(target(&snapshot), Some(("1.2.0".to_owned(), false)));

        // A newer one follows; a rollback to the earlier one is fine.
        let newer = signer.sign(upgrade("1.10.0", 1, false, 2), 5);
        let back = signer.sign(upgrade("1.2.0", 1, true, 3), 6);
        let snapshot = fold(&set(&[&first, &newer, &back]), &signer.authority());
        assert_eq!(snapshot.outcomes[&newer.hash()], Outcome::Applied);
        assert_eq!(snapshot.outcomes[&back.hash()], Outcome::Applied);
        assert_eq!(target(&snapshot), Some(("1.2.0".to_owned(), true)));

        // A "rollback" to a newer version is no rollback.
        let forward = signer.sign(upgrade("2.0.0", 0, true, 3), 7);
        let snapshot = fold(&set(&[&first, &newer, &forward]), &signer.authority());
        invalid(&snapshot, &forward);
    }

    #[test]
    fn a_refused_operation_does_not_block_the_next_one() {
        let signer = Signer::new();
        let first = signer.sign(upgrade("1.3.0", 1, false, 1), 1);
        let refused = signer.sign(upgrade("1.2.0", 1, false, 2), 2);
        let snapshot = fold(&set(&[&first, &refused]), &signer.authority());
        invalid(&snapshot, &refused);
        let next = snapshot.last_seq[&ObjectKey::Upgrade] + 1;

        let after = signer.sign(upgrade("1.4.0", 1, false, next), 3);
        let snapshot = fold(&set(&[&first, &refused, &after]), &signer.authority());

        assert_eq!(snapshot.outcomes[&after.hash()], Outcome::Applied);
        assert_eq!(target(&snapshot), Some(("1.4.0".to_owned(), false)));
    }

    #[test]
    fn hotfixes_after_a_rollback_never_bring_the_broken_version_back() {
        let signer = Signer::new();
        let mut published = vec![("4.0.0", false), ("5.0.0", false), ("4.0.0", true)];
        published.extend(
            [
                "4.1.0", "4.2.0", "4.3.0", "4.4.0", "4.5.0", "4.6.0", "4.7.0",
            ]
            .map(|v| (v, false)),
        );
        let ops: Vec<SignedOperation> = published
            .iter()
            .zip(1..)
            .map(|((version, rollback), seq)| signer.sign(upgrade(version, 1, *rollback, seq), seq))
            .collect();
        for n in 1..=ops.len() {
            let snapshot = fold(
                &set(&ops[..n].iter().collect::<Vec<_>>()),
                &signer.authority(),
            );
            assert_eq!(
                target(&snapshot),
                Some((published[n - 1].0.to_owned(), published[n - 1].1))
            );
        }
    }

    #[test]
    fn a_rollback_must_name_an_earlier_upgrade() {
        let signer = Signer::new();
        let first = signer.sign(upgrade("1.2.0", 1, false, 1), 1);
        let second = signer.sign(upgrade("1.3.0", 1, false, 2), 2);
        let unknown = signer.sign(upgrade("1.2.5", 1, true, 3), 3);
        let known = signer.sign(upgrade("1.2.0", 1, true, 3), 4);

        let snapshot = fold(&set(&[&first, &second, &unknown]), &signer.authority());
        assert!(
            invalid(&snapshot, &unknown).contains("1.2.5"),
            "{:?}",
            snapshot.outcomes
        );
        assert_eq!(target(&snapshot), Some(("1.3.0".to_owned(), false)));

        let snapshot = fold(&set(&[&first, &second, &known]), &signer.authority());
        assert_eq!(snapshot.outcomes[&known.hash()], Outcome::Applied);
        assert_eq!(target(&snapshot), Some(("1.2.0".to_owned(), true)));

        // Without any upgrade there is nothing to roll back.
        let alone = signer.sign(upgrade("1.0.0", 1, true, 1), 5);
        let snapshot = fold(&set(&[&alone]), &signer.authority());
        invalid(&snapshot, &alone);
        assert_eq!(snapshot.upgrade, None);
    }

    #[test]
    fn the_first_upgrade_can_be_rolled_back_with_empty_binaries() {
        let signer = Signer::new();
        let first = signer.sign(upgrade("1.2.0", 1, false, 1), 1);
        // The version before the first upgrade: no upgrade named it.
        let back = signer.sign(upgrade("1.1.0", 0, true, 2), 2);

        let snapshot = fold(&set(&[&first, &back]), &signer.authority());

        assert_eq!(snapshot.outcomes[&back.hash()], Outcome::Applied);
        assert_eq!(target(&snapshot), Some(("1.1.0".to_owned(), true)));
        assert!(snapshot.upgrade.as_ref().unwrap().binaries.is_empty());

        // An upgrade (not a rollback) needs a binary.
        let empty = signer.sign(upgrade("1.3.0", 0, false, 3), 3);
        let snapshot = fold(&set(&[&first, &back, &empty]), &signer.authority());
        invalid(&snapshot, &empty);
        // After the rollback, a newer version than 1.1.0 may follow.
        let again = signer.sign(upgrade("1.2.0", 1, false, 3), 4);
        let snapshot = fold(&set(&[&first, &back, &again]), &signer.authority());
        assert_eq!(snapshot.outcomes[&again.hash()], Outcome::Applied);
    }
}
