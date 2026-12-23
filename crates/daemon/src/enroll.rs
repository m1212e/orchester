//! Enrolment (D19.3): a machine started from a written image shows a member
//! the claims its image holds and becomes *pending*. That gives it nothing;
//! it becomes a member once an admin signed an ordinary join token for its
//! node id, which it fetches over the same protocol.

mod seed;

pub use seed::{Seed, StaticNetwork, encode_statement, enroll};

use anyhow::Context;
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointAddr, PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use crate::cluster_id::ClusterId;
use crate::join::{self, unix_now};
use crate::limit::ConnectionLimit;
use crate::node_registry::NodeRegistry;
use crate::signed::{Claims, Endorsable, Statement};

/// ALPN of the enrol protocol.
pub const ALPN: &[u8] = b"orchester/enroll/0";

const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a node waits on an enrolling machine. The protocol is open to
/// everyone, so nobody may keep a connection busy.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// What the enrolment key signs starts with this.
const PROOF_CONTEXT: &[u8] = b"orchester-enrol-proof";
/// How many node ids may wait with one enrolment key, and in all. The
/// claims can be copied with the image, so they must not fill the registry.
const MAX_PENDING_PER_KEY: usize = 4;
const MAX_PENDING: usize = 64;

/// What the root key vouches for when an image is written: that the holder
/// of the enrolment key may ask to join. It does not make it a member.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnrolClaims {
    pub cluster_id: ClusterId,
    /// The public half of the key made for this image.
    pub enrol_key: [u8; 32],
    /// The host name of the machine.
    pub name: String,
    /// Seconds since the Unix epoch after which the claims do not count.
    pub expires_at: u64,
}

impl Claims for EnrolClaims {
    const NAMESPACE: &'static str = "orchester-enrol";
}

impl Endorsable for EnrolClaims {
    fn time(&self) -> u64 {
        self.expires_at
    }
}

impl EnrolClaims {
    pub fn new(
        cluster_id: ClusterId,
        enrol_key: PublicKey,
        name: &str,
        valid_for: Duration,
    ) -> Self {
        Self {
            cluster_id,
            enrol_key: *enrol_key.as_bytes(),
            name: name.to_owned(),
            expires_at: unix_now().saturating_add(valid_for.as_secs()),
        }
    }
}

/// Checks that `name` is one host name label: 1 to 63 of `a-z`, `0-9` and
/// `-`, with no `-` at the ends.
pub fn check_name(name: &str) -> anyhow::Result<()> {
    let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    anyhow::ensure!(
        (1..=63).contains(&name.len())
            && name.bytes().all(allowed)
            && !name.starts_with('-')
            && !name.ends_with('-'),
        "'{}' is not a host name: use 1 to 63 of a-z, 0-9 and '-', with no '-' at the ends",
        name.escape_debug()
    );
    Ok(())
}

/// What an enrolling machine sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnrolRequest {
    /// Postcard of `Statement<EnrolClaims>`.
    statement: Vec<u8>,
    /// The enrolment key's signature over the cluster and the node id.
    proof: Vec<u8>,
}

impl EnrolRequest {
    /// The request of the node `node_id`, with the claims and the secret
    /// enrolment key of its image.
    pub fn new(
        statement: &Statement<EnrolClaims>,
        enrol_secret: &SecretKey,
        cluster_id: ClusterId,
        node_id: PublicKey,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            statement: postcard::to_stdvec(statement)?,
            proof: enrol_secret
                .sign(&proof_message(cluster_id, node_id))
                .to_bytes()
                .to_vec(),
        })
    }
}

/// The answer to an enrol request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EnrolResponse {
    /// The machine is pending; ask again later.
    Waiting,
    /// An admin approved it: the text of its join token.
    Approved {
        token: String,
    },
    Rejected {
        reason: String,
    },
}

/// A machine that waits for approval, the value of `pending/<node id>` in
/// the registry. Any member may write it, so it counts only as far as its
/// signatures verify.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PendingNode {
    pub(crate) node_id: [u8; 32],
    statement: Vec<u8>,
    proof: Vec<u8>,
    /// Seconds since the Unix epoch.
    since: u64,
}

fn proof_message(cluster_id: ClusterId, node_id: PublicKey) -> Vec<u8> {
    [
        PROOF_CONTEXT,
        cluster_id.as_bytes().as_slice(),
        node_id.as_bytes().as_slice(),
    ]
    .concat()
}

/// Checks that the statement lets the node ask to join now, and that the
/// node holds the enrolment key.
fn verify(
    statement: &[u8],
    proof: &[u8],
    node_id: PublicKey,
    cluster_id: ClusterId,
    root_key: &ssh_key::PublicKey,
    revoked: &BTreeSet<Vec<u8>>,
) -> anyhow::Result<EnrolClaims> {
    let statement: Statement<EnrolClaims> =
        postcard::from_bytes(statement).context("The enrolment claims are not valid")?;
    let claims = statement
        .verify(std::slice::from_ref(root_key), "join", revoked)
        .context("The enrolment claims are not valid")?;
    anyhow::ensure!(
        claims.cluster_id == cluster_id,
        "The enrolment claims are for another cluster"
    );
    check_name(&claims.name)?;
    join::check_validity(claims.expires_at, "The enrolment claims", ("have", "are"))?;
    let proof = <[u8; Signature::LENGTH]>::try_from(proof)
        .map_err(|_| anyhow::anyhow!("The proof of the enrolment key is not valid"))?;
    PublicKey::from_bytes(&claims.enrol_key)?
        .verify(
            &proof_message(cluster_id, node_id),
            &Signature::from_bytes(&proof),
        )
        .map_err(|_| anyhow::anyhow!("The proof of the enrolment key is not valid"))?;
    Ok(claims)
}

/// Checks what a node says about a waiting machine before an admin signs a
/// join token for it: a dishonest member could name a node id of its own.
pub fn check_entry(
    entry: &types::PendingEntry,
    cluster_id: ClusterId,
    root_key: &ssh_key::PublicKey,
) -> anyhow::Result<()> {
    let claims = verify(
        &entry.statement,
        &entry.proof,
        PublicKey::from_bytes(&entry.node_id)?,
        cluster_id,
        root_key,
        &BTreeSet::new(),
    )?;
    anyhow::ensure!(
        claims.name == entry.name && claims.enrol_key == entry.enrol_key,
        "The node does not say what the image's claims say"
    );
    Ok(())
}

/// A machine whose claims and proof are valid.
struct Enrolment {
    claims: EnrolClaims,
    pending: PendingNode,
}

/// The valid enrolments in the registry, by node id, members included: a
/// machine that was approved still shows that its enrolment key is in use.
async fn enrolments(registry: &NodeRegistry) -> anyhow::Result<BTreeMap<PublicKey, Enrolment>> {
    let (root_key, revoked) = (registry.root_key(), registry.revoked());
    let mut valid: BTreeMap<PublicKey, Enrolment> = BTreeMap::new();
    for pending in registry.pending_nodes().await? {
        let checked = PublicKey::from_bytes(&pending.node_id)
            .map_err(anyhow::Error::from)
            .and_then(|node_id| {
                let claims = verify(
                    &pending.statement,
                    &pending.proof,
                    node_id,
                    registry.cluster_id(),
                    &root_key,
                    &revoked,
                )?;
                Ok((node_id, claims))
            });
        match checked {
            Ok((node_id, claims)) => {
                let since = pending.since;
                let entry = valid
                    .entry(node_id)
                    .or_insert(Enrolment { claims, pending });
                entry.pending.since = entry.pending.since.min(since);
            }
            Err(e) => tracing::debug!(error = %e, "ignoring an invalid pending node"),
        }
    }
    Ok(valid)
}

/// The machines that wait for an admin's approval, sorted by name.
pub(crate) async fn pending(registry: &NodeRegistry) -> anyhow::Result<Vec<types::PendingEntry>> {
    let enrolments = enrolments(registry).await?;
    let mut entries = Vec::new();
    for (node_id, Enrolment { claims, pending }) in &enrolments {
        if registry.is_member_or_removed(*node_id).await? {
            continue;
        }
        let same_key = enrolments
            .values()
            .filter(|other| other.claims.enrol_key == claims.enrol_key)
            .count();
        entries.push(types::PendingEntry {
            node_id: *node_id.as_bytes(),
            name: claims.name.clone(),
            enrol_key: claims.enrol_key,
            since: pending.since,
            expires_at: claims.expires_at,
            conflict: same_key > 1,
            statement: pending.statement.clone(),
            proof: pending.proof.clone(),
        });
    }
    entries.sort_by(|a, b| (&a.name, a.node_id).cmp(&(&b.name, b.node_id)));
    Ok(entries)
}

/// Makes the node a join token is for a member, unless another machine
/// showed the same enrolment key.
pub(crate) async fn admit(registry: &NodeRegistry, token: &str) -> anyhow::Result<PublicKey> {
    let token = join::AnyJoinToken::decode(token)?;
    let node_id = PublicKey::from_bytes(&token.unverified_claims()?.node_id)?;
    let conflict = pending(registry)
        .await?
        .iter()
        .any(|entry| entry.conflict && entry.node_id == *node_id.as_bytes());
    anyhow::ensure!(!conflict, "Two machines used this image; write a new one");
    match &token {
        join::AnyJoinToken::Root(token) => registry.admit(node_id, token).await?,
        join::AnyJoinToken::Endorsed { token, .. } => {
            registry.admit_endorsed(node_id, token).await?
        }
    }
    Ok(node_id)
}

/// Answers enrol requests on a node of the cluster.
#[derive(Debug, Clone)]
pub(crate) struct EnrolProtocol {
    registry: NodeRegistry,
    /// Caps the requests served at once: the protocol is open to everyone.
    limit: ConnectionLimit,
    /// Held while a request is counted and stored, so that requests at the
    /// same time cannot pass the caps together.
    storing: Arc<tokio::sync::Mutex<()>>,
}

impl EnrolProtocol {
    pub(crate) fn new(registry: NodeRegistry, limit: ConnectionLimit) -> Self {
        Self {
            registry,
            limit,
            storing: Arc::default(),
        }
    }

    async fn serve(&self, connection: &Connection) -> anyhow::Result<()> {
        let (mut send, request) = tokio::time::timeout(REQUEST_TIMEOUT, async {
            let (send, mut recv) = connection.accept_bi().await?;
            let request: EnrolRequest =
                postcard::from_bytes(&recv.read_to_end(MAX_MESSAGE_BYTES).await?)?;
            anyhow::Ok((send, request))
        })
        .await
        .context("Timed out waiting for the enrol request")??;

        let node_id = connection.remote_id();
        let response = self.answer(node_id, &request).await.unwrap_or_else(|e| {
            tracing::warn!(%node_id, error = %e, "refused enrol request");
            EnrolResponse::Rejected {
                reason: format!("{e:#}"),
            }
        });
        send.write_all(&postcard::to_stdvec(&response)?).await?;
        send.finish()?;
        // Wait for the machine to read the response before the connection
        // goes away, but not forever.
        let _ = tokio::time::timeout(REQUEST_TIMEOUT, connection.closed()).await;
        Ok(())
    }

    async fn answer(
        &self,
        node_id: PublicKey,
        request: &EnrolRequest,
    ) -> anyhow::Result<EnrolResponse> {
        // The token is bound to the node id, so it is no use to others.
        if let Some(token) = self.registry.join_token(node_id).await? {
            return Ok(EnrolResponse::Approved {
                token: token.encode()?,
            });
        }
        anyhow::ensure!(
            !self.registry.is_member_or_removed(node_id).await?,
            "This node was a member before. Set it up again so it gets a new node id."
        );
        let claims = verify(
            &request.statement,
            &request.proof,
            node_id,
            self.registry.cluster_id(),
            &self.registry.root_key(),
            &self.registry.revoked(),
        )?;

        let _storing = self.storing.lock().await;
        self.delete_own_expired().await?;
        let enrolments = enrolments(&self.registry).await?;
        if enrolments
            .get(&node_id)
            .is_some_and(|known| known.claims.enrol_key == claims.enrol_key)
        {
            return Ok(EnrolResponse::Waiting);
        }
        let same_key = enrolments
            .values()
            .filter(|other| other.claims.enrol_key == claims.enrol_key)
            .count();
        anyhow::ensure!(
            same_key < MAX_PENDING_PER_KEY,
            "Too many machines used this image; write a new one"
        );
        anyhow::ensure!(
            enrolments.len() < MAX_PENDING,
            "Too many machines wait for approval"
        );
        self.registry
            .set_pending(
                node_id,
                &PendingNode {
                    node_id: *node_id.as_bytes(),
                    statement: request.statement.clone(),
                    proof: request.proof.clone(),
                    since: unix_now(),
                },
            )
            .await?;
        tracing::info!(%node_id, name = %claims.name, "a machine waits for approval");
        Ok(EnrolResponse::Waiting)
    }

    /// Deletes the entries this node wrote whose claims expired.
    async fn delete_own_expired(&self) -> anyhow::Result<()> {
        for pending in self.registry.own_pending_nodes().await? {
            let expired = postcard::from_bytes::<Statement<EnrolClaims>>(&pending.statement)
                .map_err(anyhow::Error::from)
                .and_then(|statement| statement.unverified_claims())
                .map_or(true, |claims| claims.expires_at < unix_now());
            if expired {
                self.registry
                    .delete_pending(PublicKey::from_bytes(&pending.node_id)?)
                    .await?;
            }
        }
        Ok(())
    }
}

impl ProtocolHandler for EnrolProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let Some(_permit) = self.limit.try_enter() else {
            connection.close(2u32.into(), b"busy");
            return Ok(());
        };
        if let Err(e) = self.serve(&connection).await {
            tracing::warn!(peer = %connection.remote_id(), error = %e, "enrol request failed");
        }
        Ok(())
    }
}

/// Shows a member of the cluster the claims of this machine's image. The
/// endpoint must use the node key the request was made for.
pub async fn request_enrol(
    endpoint: &Endpoint,
    peer: EndpointAddr,
    request: &EnrolRequest,
) -> anyhow::Result<EnrolResponse> {
    let connection = tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(peer, ALPN))
        .await
        .context("Timed out connecting")??;
    let (mut send, mut recv) = connection.open_bi().await?;
    send.write_all(&postcard::to_stdvec(request)?).await?;
    send.finish()?;
    let response = tokio::time::timeout(REQUEST_TIMEOUT, recv.read_to_end(MAX_MESSAGE_BYTES))
        .await
        .context("Timed out waiting for the answer")??;
    connection.close(0u32.into(), b"done");
    Ok(postcard::from_bytes(&response)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signed::Signed;
    use crate::signed::tests::{delegated, root_key};
    use crate::test_support::{TestNode, test_node};
    use ssh_key::PrivateKey;

    /// A member with the enrol protocol, and the claims of one image.
    struct Setup {
        root: PrivateKey,
        cluster_id: ClusterId,
        enrol: SecretKey,
        protocol: EnrolProtocol,
        _node: TestNode,
    }

    async fn setup() -> Setup {
        let root = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&root);
        let protocol = EnrolProtocol::new(node.registry().await, ConnectionLimit::new(1));
        Setup {
            root,
            cluster_id,
            enrol: SecretKey::generate(),
            protocol,
            _node: node,
        }
    }

    impl Setup {
        fn claims(&self) -> EnrolClaims {
            EnrolClaims::new(
                self.cluster_id,
                self.enrol.public(),
                "web1",
                Duration::from_secs(60),
            )
        }

        fn request_with(
            &self,
            key: &PrivateKey,
            claims: &EnrolClaims,
            node_id: PublicKey,
        ) -> EnrolRequest {
            let statement = Statement::Root(Signed::sign(key, claims));
            EnrolRequest::new(&statement, &self.enrol, self.cluster_id, node_id).unwrap()
        }

        fn request(&self, node_id: PublicKey) -> EnrolRequest {
            self.request_with(&self.root, &self.claims(), node_id)
        }

        /// The node asks as its image tells it to.
        async fn ask(&self, node_id: PublicKey) -> EnrolResponse {
            let request = self.request(node_id);
            self.protocol.answer(node_id, &request).await.unwrap()
        }

        async fn refusal(&self, node_id: PublicKey, request: &EnrolRequest) -> String {
            let error = self.protocol.answer(node_id, request).await.unwrap_err();
            assert!(
                self.pending()
                    .await
                    .iter()
                    .all(|p| p.node_id != *node_id.as_bytes())
            );
            format!("{error:#}")
        }

        async fn pending(&self) -> Vec<types::PendingEntry> {
            pending(&self.protocol.registry).await.unwrap()
        }

        fn join_token(&self, node_id: PublicKey) -> String {
            let claims = join::JoinClaims::new(self.cluster_id, node_id, Duration::from_secs(60));
            join::JoinToken::sign(&self.root, &claims).encode().unwrap()
        }
    }

    fn machine() -> PublicKey {
        SecretKey::generate().public()
    }

    #[tokio::test]
    async fn a_valid_request_is_pending_and_not_a_member() {
        let setup = setup().await;
        let node_id = machine();

        for _ in 0..2 {
            assert_eq!(setup.ask(node_id).await, EnrolResponse::Waiting);
        }

        let pending = setup.pending().await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].node_id, *node_id.as_bytes());
        assert_eq!(pending[0].name, "web1");
        assert_eq!(pending[0].enrol_key, *setup.enrol.public().as_bytes());
        assert!(!pending[0].conflict);
        let registry = &setup.protocol.registry;
        assert!(!registry.is_member_or_removed(node_id).await.unwrap());

        // Approved, it gets its token and no longer waits.
        let token = setup.join_token(node_id);
        assert_eq!(admit(registry, &token).await.unwrap(), node_id);
        assert_eq!(setup.ask(node_id).await, EnrolResponse::Approved { token });
        assert!(setup.pending().await.is_empty());
    }

    #[tokio::test]
    async fn rejects_claims_not_signed_by_the_root_key() {
        let setup = setup().await;
        let node_id = machine();

        let stranger = setup.request_with(&root_key(), &setup.claims(), node_id);
        let reason = setup.refusal(node_id, &stranger).await;
        assert!(
            reason.contains("not signed by the cluster's root key"),
            "{reason}"
        );

        // A delegated key needs the `join` right, and must not be revoked.
        let endorsed = |right: &str| {
            let (key, token) = delegated(
                &setup.root,
                &format!("right(\"{right}\");\nall_spaces(true);"),
            );
            let statement =
                Statement::Endorsed(crate::signed::Endorsed::sign(&key, token, &setup.claims()));
            EnrolRequest::new(&statement, &setup.enrol, setup.cluster_id, node_id).unwrap()
        };
        setup.refusal(node_id, &endorsed("deploy")).await;
        assert_eq!(
            setup
                .protocol
                .answer(node_id, &endorsed("join"))
                .await
                .unwrap(),
            EnrolResponse::Waiting
        );
    }

    #[tokio::test]
    async fn rejects_expired_claims_and_claims_valid_for_too_long() {
        let setup = setup().await;
        let node_id = machine();
        let request = |expires_at| {
            let claims = EnrolClaims {
                expires_at,
                ..setup.claims()
            };
            setup.request_with(&setup.root, &claims, node_id)
        };

        let expired = setup.refusal(node_id, &request(unix_now() - 1)).await;
        assert!(expired.contains("expired"), "{expired}");
        let eight_days = unix_now() + 8 * 24 * 60 * 60;
        let long = setup.refusal(node_id, &request(eight_days)).await;
        assert!(long.contains("longer than 7 days"), "{long}");
    }

    #[tokio::test]
    async fn rejects_claims_for_another_cluster_or_with_a_bad_name() {
        let setup = setup().await;
        let node_id = machine();

        let other = EnrolClaims {
            cluster_id: ClusterId::from_bytes([4; 16]),
            ..setup.claims()
        };
        let request = setup.request_with(&setup.root, &other, node_id);
        let reason = setup.refusal(node_id, &request).await;
        assert!(reason.contains("another cluster"), "{reason}");

        for name in ["", "-web", "web-", "Web", "web 1", "a.b", &"a".repeat(64)] {
            let claims = EnrolClaims {
                name: name.to_owned(),
                ..setup.claims()
            };
            let request = setup.request_with(&setup.root, &claims, node_id);
            let reason = setup.refusal(node_id, &request).await;
            assert!(reason.contains("not a host name"), "{name}: {reason}");
        }
    }

    #[tokio::test]
    async fn rejects_a_proof_made_for_another_node() {
        let setup = setup().await;
        let (node_id, thief) = (machine(), machine());

        let reason = setup.refusal(thief, &setup.request(node_id)).await;
        assert!(reason.contains("proof"), "{reason}");
    }

    #[tokio::test]
    async fn an_entry_with_another_node_id_does_not_check_out() {
        let setup = setup().await;
        setup.ask(machine()).await;
        let mut entry = setup.pending().await.remove(0);
        let root = setup.root.public_key();
        check_entry(&entry, setup.cluster_id, root).unwrap();

        entry.node_id = *machine().as_bytes();
        assert!(check_entry(&entry, setup.cluster_id, root).is_err());
    }

    #[tokio::test]
    async fn two_nodes_with_one_enrolment_key_are_a_conflict() {
        let setup = setup().await;
        let registry = &setup.protocol.registry;
        let (first, second) = (machine(), machine());
        for node_id in [first, second] {
            setup.ask(node_id).await;
        }

        assert!(setup.pending().await.iter().all(|entry| entry.conflict));
        let error = admit(registry, &setup.join_token(first)).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Two machines used this image; write a new one"
        );
        assert!(!registry.is_member_or_removed(first).await.unwrap());
    }

    #[tokio::test]
    async fn a_copy_of_an_image_whose_machine_joined_is_a_conflict() {
        let setup = setup().await;
        let registry = &setup.protocol.registry;
        let (first, copy) = (machine(), machine());
        setup.ask(first).await;
        admit(registry, &setup.join_token(first)).await.unwrap();

        assert_eq!(setup.ask(copy).await, EnrolResponse::Waiting);

        let pending = setup.pending().await;
        assert_eq!(pending.len(), 1);
        assert!(pending[0].conflict);
        assert!(admit(registry, &setup.join_token(copy)).await.is_err());
    }

    #[tokio::test]
    async fn a_fifth_node_id_for_one_key_is_rejected() {
        let setup = setup().await;
        for _ in 0..4 {
            let node_id = machine();
            setup.ask(node_id).await;
        }

        let fifth = machine();
        let reason = setup.refusal(fifth, &setup.request(fifth)).await;
        assert!(
            reason.contains("Too many machines used this image"),
            "{reason}"
        );
        assert_eq!(setup.pending().await.len(), 4);
    }
    /// The seed of an image for `setup`'s claims.
    fn seed(setup: &Setup, peers: Vec<crate::peer::Peer>) -> Seed {
        let statement = Statement::Root(Signed::sign(&setup.root, &setup.claims()));
        Seed {
            cluster_id: setup.cluster_id.to_string(),
            root_key: setup.root.public_key().to_openssh().unwrap(),
            name: "web1".into(),
            peers,
            enrol_secret: Seed::encode_secret(&setup.enrol),
            statement: encode_statement(&statement).unwrap(),
            disk: None,
            require_tpm: false,
            require_secure_boot: false,
            network: Some(StaticNetwork {
                address: "192.0.2.10/24".parse().unwrap(),
                gateway: "192.0.2.1".parse().unwrap(),
                dns: vec!["192.0.2.1".parse().unwrap()],
            }),
        }
    }

    #[tokio::test]
    async fn refuses_a_token_of_another_root_key() {
        let setup = setup().await;
        let seed = seed(&setup, vec![]);
        let node_id = machine();
        assert!(seed.accept_token(&setup.join_token(node_id)).is_ok());

        let token = |key: &PrivateKey, cluster_id| {
            let claims = join::JoinClaims::new(cluster_id, node_id, Duration::from_secs(60));
            join::JoinToken::sign(key, &claims).encode().unwrap()
        };
        let error = seed.accept_token(&token(&root_key(), setup.cluster_id));
        assert!(error.unwrap_err().to_string().contains("another root key"));
        let other = ClusterId::from_bytes([4; 16]);
        let error = seed.accept_token(&token(&setup.root, other));
        assert!(error.unwrap_err().to_string().contains("another cluster"));
    }

    #[tokio::test]
    async fn the_seed_is_deleted_after_joining() {
        let setup = setup().await;
        let dir = tempfile::tempdir().unwrap();
        let config = |name: &str, iroh_port| orchester_config::AppConfig {
            data_dir: dir.path().join(name).to_string_lossy().into_owned(),
            iroh_port,
            n0_services: false,
            ..Default::default()
        };

        // A member, running as a daemon.
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .and_then(|socket| socket.local_addr())
            .unwrap()
            .port();
        let member_config = config("member", port);
        let member_db = db::Db::open(&member_config).unwrap();
        let member_id = crate::node_identity::load_or_create(&member_db)
            .unwrap()
            .public();
        let cluster_id = ClusterId::founded_by(member_id);
        member_db
            .enter_cluster(setup.root.public_key(), cluster_id.as_bytes(), None)
            .unwrap();
        let setup = Setup {
            cluster_id,
            ..setup
        };

        // The machine, with the seed of its image.
        let machine_config = config("machine", 0);
        let machine_db = db::Db::open(&machine_config).unwrap();
        let machine_id = crate::node_identity::load_or_create(&machine_db)
            .unwrap()
            .public();
        let peer = format!("{member_id}@127.0.0.1:{port}").parse().unwrap();
        let path = dir.path().join("seed.toml");
        let seed = seed(&setup, vec![peer]);
        std::fs::write(&path, seed.render().unwrap()).unwrap();
        assert_eq!(Seed::load(&path).unwrap(), seed);

        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let member = crate::run_until(&member_db, &member_config, async {
            let _ = stopped.await;
        });
        let admin = async {
            let socket = member_config.control_socket_path();
            loop {
                let pending = crate::control::pending_nodes(&socket).await;
                if pending.is_ok_and(|pending| !pending.is_empty()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(path.exists(), "only an approved machine takes its seed");
            crate::control::admit_node(&socket, setup.join_token(machine_id))
                .await
                .unwrap();
        };
        let joining = async {
            let (joined, ()) = tokio::join!(enroll(&machine_db, &machine_config, &path), admin);
            stop.send(()).unwrap();
            joined
        };
        let (ran, joined) = tokio::join!(member, joining);
        ran.unwrap();
        joined.unwrap();

        assert!(!path.exists());
        assert_eq!(ClusterId::load(&machine_db).unwrap(), Some(cluster_id));
    }
}
