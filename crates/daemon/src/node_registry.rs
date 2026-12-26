use db::Db;
use iroh::{EndpointAddr, PublicKey, SecretKey};
use iroh_blobs::api::Store as BlobsStore;
use iroh_blobs::api::blobs::BlobStatus;
use iroh_docs::api::protocol::{AddrInfoOptions, ShareMode};
use iroh_docs::api::{Doc, DocsApi};
use iroh_docs::engine::LiveEvent;
use iroh_docs::store::Query;
use iroh_docs::{AuthorId, ContentStatus, DocTicket, NamespaceId};
use n0_future::{Stream, StreamExt};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::cluster_id::ClusterId;
use crate::enroll::PendingNode;
use crate::gate::Members;
use crate::join::{AnyJoinToken, EndorsedJoinToken, JoinToken};
use crate::relay::RelayReport;
use crate::removal::{AnyRemoval, EndorsedRemoval, NodeRemoval};
use crate::rotation::{RootChain, RootRotation, current_root, current_root_after};
use types::NodeRegistryEntry;

/// The addresses each node reports for itself, written under the node's own
/// key as the docs author, which iroh-docs signs every entry with.
const NODES_PREFIX: &[u8] = b"nodes/";
/// The join token of each node that joined: what makes it a member.
const MEMBERS_PREFIX: &[u8] = b"members/";
/// The signed removal of each node that is out of the cluster for good.
const REMOVED_PREFIX: &[u8] = b"removed-nodes/";
/// Join tokens and removals signed by delegated keys (D4.8): postcard
/// `Endorsed<C>`, never read as `Signed<C>`.
const MEMBERS_ENDORSED_PREFIX: &[u8] = b"members-endorsed/";
const REMOVED_ENDORSED_PREFIX: &[u8] = b"removed-nodes-endorsed/";

/// Root key rotations, under `root-rotations/<sequence>` (D4.5). Any member
/// writes them; each counts on its two signatures.
const ROTATIONS_PREFIX: &[u8] = b"root-rotations/";

/// The hostname each node reports for itself (D9.3, Q10).
const NAMES_PREFIX: &[u8] = b"names/";

/// The member relay each node runs, written by the node itself (D2.5).
const RELAY_PREFIX: &[u8] = b"relay/";
/// The containers each node runs (D8.5), as `NodeContainers`.
const STATUS_PREFIX: &[u8] = b"status/";
/// Each node's network report: its overlay subnet and WireGuard key (D6.1).
const NET_PREFIX: &[u8] = b"net/";
/// The version each node runs and where it stands in an upgrade (D12.3).
const VERSION_PREFIX: &[u8] = b"version/";
/// Each node's power report (D14.2), as `types::PowerReport`.
const POWER_PREFIX: &[u8] = b"power/";
/// What each node that runs orchester-os says about it (D19.8).
const OS_PREFIX: &[u8] = b"os/";
/// The releases of orchester-os, each under its version (D19.8).
const OS_RELEASE_PREFIX: &[u8] = b"os-release/";
/// Machines that wait for approval (D19.3).
const PENDING_PREFIX: &[u8] = b"pending/";

/// The ticket of the state document, written by the founder (D3.3).
const STATE_DOC_KEY: &[u8] = b"state-doc";

const FIRST_SYNC_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a joining node waits after a failed first sync before the next.
const FIRST_SYNC_RETRY: Duration = Duration::from_millis(500);
/// How many rounds in a row may fetch nothing before a joining node stops
/// waiting for the content its first sync left out.
const FIRST_CONTENT_TRIES: u32 = 5;

/// The iroh-docs document holding the cluster's node registry, shared by all
/// nodes of the cluster.
///
/// Every member can write to the document, so membership does not rest on
/// what is in it but on what the root key signed: a node is a member if it
/// founded the cluster or its join token is in the registry, and it is out
/// for good once a removal signed by the root key is. Each node checks the
/// signatures itself. A node's report of its addresses only counts if the
/// node wrote it: the node key is also its docs author key.
#[derive(Debug, Clone)]
pub struct NodeRegistry {
    blobs: BlobsStore,
    doc: Doc,
    author: AuthorId,
    /// The root key the node was set up with, kept in `redb`.
    original_root: ssh_key::PublicKey,
    /// The root keys after the stored rotations (D4.6), refreshed when a
    /// rotation arrives.
    chain: Arc<RwLock<RootChain>>,
    /// Remembers the rotations this node followed.
    db: Db,
    /// The revocation ids of the current snapshot, set by `ClusterState`.
    revoked: Arc<RwLock<BTreeSet<Vec<u8>>>>,
    cluster_id: ClusterId,
    /// The nodes that let this node join. They count as members until the
    /// first sync brought the registry, which then lists them.
    bootstrap: Arc<Mutex<HashSet<PublicKey>>>,
    /// The nodes this node joined through. Unlike `bootstrap` they stay:
    /// not as members, but as peers to fetch content from that a sync left
    /// out, when the registry lists no other member yet.
    joined_through: Arc<Vec<PublicKey>>,
    /// Told whenever content a sync left out was fetched, since iroh-docs
    /// raises no event for it.
    fetched: tokio::sync::broadcast::Sender<()>,
    /// When the last sync of the document that succeeded had started.
    synced: Arc<Mutex<Option<Instant>>>,
}

pub(crate) type LiveEvents = Pin<Box<dyn Stream<Item = anyhow::Result<LiveEvent>> + Send>>;

/// The first sync of a node that just joined, see [`NodeRegistry::open`].
pub struct FirstSync {
    events: LiveEvents,
    peers: Vec<EndpointAddr>,
}

impl FirstSync {
    /// The nodes from the ticket and their addresses.
    pub(crate) fn peers(&self) -> &[EndpointAddr] {
        &self.peers
    }
}

impl NodeRegistry {
    /// Opens the registry this node already has, imports the one received
    /// when joining, or creates a new one for a new cluster.
    ///
    /// After joining, it returns the first sync with the nodes from the
    /// ticket. Pass it to [`NodeRegistry::finish_first_sync`] once the node
    /// accepts connections, since the sync needs both directions.
    ///
    /// The node writes to the registry as the docs author with its node key.
    pub async fn open(
        db: &Db,
        docs: &DocsApi,
        blobs: &BlobsStore,
        node_key: &SecretKey,
    ) -> anyhow::Result<(Self, Option<FirstSync>)> {
        let not_in_cluster = || anyhow::anyhow!("This node is not part of a cluster");
        let root_key = db.root_key().get()?.ok_or_else(not_in_cluster)?;
        let cluster_id = ClusterId::load(db)?.ok_or_else(not_in_cluster)?;

        let store = db.registry();
        let mut bootstrap = HashSet::new();
        let mut first_sync = None;
        let joined_through = match store.ticket()? {
            Some(ticket) => ticket
                .parse::<DocTicket>()?
                .nodes
                .iter()
                .map(|node| node.id)
                .collect(),
            None => Vec::new(),
        };

        let doc = if let Some(id) = store.id()? {
            docs.open(NamespaceId::from(id))
                .await?
                .ok_or_else(|| anyhow::anyhow!("the node registry document is missing"))?
        } else if let Some(ticket) = store.ticket()? {
            let ticket: DocTicket = ticket.parse()?;
            bootstrap.extend(ticket.nodes.iter().map(|node| node.id));
            // Sync starts later, once the node lets the cluster connect.
            let doc = docs.import_namespace(ticket.capability).await?;
            first_sync = Some(FirstSync {
                events: Box::pin(doc.subscribe().await?),
                peers: ticket.nodes,
            });
            doc
        } else {
            let doc = docs.create().await?;
            store.set_id(doc.id().as_bytes())?;
            doc
        };

        let author = iroh_docs::Author::from_bytes(&node_key.to_bytes());
        docs.author_import(author.clone()).await?;
        docs.author_set_default(author.id()).await?;

        let registry = Self {
            blobs: blobs.clone(),
            doc,
            author: author.id(),
            chain: Arc::new(RwLock::new(current_root(&root_key, cluster_id, &[]))),
            original_root: root_key,
            db: db.clone(),
            revoked: Arc::default(),
            cluster_id,
            bootstrap: Arc::new(Mutex::new(bootstrap)),
            joined_through: Arc::new(joined_through),
            fetched: tokio::sync::broadcast::channel(16).0,
            synced: Arc::default(),
        };
        registry.refresh_chain().await?;
        Ok((registry, first_sync))
    }

    /// Waits for the first sync after joining. Fails if it does not finish
    /// in time; the next start then tries again.
    ///
    /// The node trusts the peer it joined through only until then: once
    /// synced, the registry must show that the peer is a member of the
    /// cluster in its own right (founder, or admitted with a join token).
    /// If not, the node keeps neither the registry nor its trust in the
    /// peer.
    ///
    /// Content the sync could not download (iroh-docs gives a provider 1 s
    /// to connect) is fetched from the peer again before that.
    pub async fn finish_first_sync(
        &self,
        db: &Db,
        first_sync: FirstSync,
        endpoint: &iroh::Endpoint,
    ) -> anyhow::Result<()> {
        let peers: Vec<PublicKey> = first_sync.peers.iter().map(|peer| peer.id).collect();
        self.doc.start_sync(first_sync.peers.clone()).await?;
        let synced = self.wait_for_sync(first_sync.events, &first_sync.peers);
        tokio::time::timeout(FIRST_SYNC_TIMEOUT, synced)
            .await
            .map_err(|_| anyhow::anyhow!("Timed out syncing with the cluster"))??;
        self.complete_first_sync(&peers, endpoint).await?;

        for peer in peers {
            if !self.is_recorded_member(peer).await? {
                anyhow::bail!(
                    "The node {peer} we joined through is not a member of cluster {}",
                    self.cluster_id
                );
            }
        }

        db.registry().set_id(self.doc.id().as_bytes())?;
        self.bootstrap
            .lock()
            .expect("bootstrap lock is not poisoned")
            .clear();
        Ok(())
    }

    /// Waits until a sync of the document succeeded, starting another one
    /// with `peers` after each that failed.
    async fn wait_for_sync(
        &self,
        mut events: LiveEvents,
        peers: &[EndpointAddr],
    ) -> anyhow::Result<()> {
        let mut synced = false;
        while let Some(event) = events.next().await {
            match event? {
                LiveEvent::SyncFinished(sync) => match sync.result {
                    Ok(_) => synced = true,
                    Err(e) => {
                        tracing::warn!(peer = %sync.peer, error = %e, "sync with the cluster failed");
                        if !synced {
                            tokio::time::sleep(FIRST_SYNC_RETRY).await;
                            self.doc.start_sync(peers.to_vec()).await?;
                        }
                    }
                },
                LiveEvent::PendingContentReady if synced => return Ok(()),
                _ => {}
            }
        }
        anyhow::bail!("Stopped syncing with the cluster before it finished")
    }

    /// Fetches from `peers` the content the first sync left out, a round a
    /// second until none is missing, giving up after
    /// [`FIRST_CONTENT_TRIES`] rounds in a row that fetched nothing; the
    /// background fetcher (`content::keep_registry_complete`) goes on.
    async fn complete_first_sync(
        &self,
        peers: &[PublicKey],
        endpoint: &iroh::Endpoint,
    ) -> anyhow::Result<()> {
        let downloader = crate::content::downloader(&self.blobs, endpoint);
        let mut fruitless = 0;
        loop {
            let missing = crate::content::missing(&self.doc, &self.blobs).await?;
            if missing.is_empty() {
                return Ok(());
            }
            let fetched = crate::content::fetch(&downloader, missing.clone(), peers.to_vec()).await;
            if fetched > 0 {
                tracing::info!(fetched, "fetched registry content the first sync left out");
                self.content_fetched();
                fruitless = 0;
                continue;
            }
            fruitless += 1;
            if fruitless >= FIRST_CONTENT_TRIES {
                tracing::warn!(
                    missing = missing.len(),
                    "could not fetch all registry content after the first sync; trying again in the background"
                );
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// The peers to fetch registry content from that a sync left out: the
    /// listed members, the nodes this node joined through and the peers it
    /// synced the registry with; not this node.
    pub(crate) async fn content_providers(
        &self,
        own_id: PublicKey,
    ) -> anyhow::Result<Vec<PublicKey>> {
        let mut providers: Vec<PublicKey> = self
            .peers(own_id)
            .await?
            .into_iter()
            .map(|peer| peer.id)
            .collect();
        let others = self
            .joined_through
            .iter()
            .copied()
            .chain(crate::content::sync_peers(&self.doc).await);
        for peer in others {
            if peer != own_id && !providers.contains(&peer) {
                providers.push(peer);
            }
        }
        Ok(providers)
    }

    /// Tells the watchers of the registry that content a sync left out
    /// arrived.
    pub(crate) fn content_fetched(&self) {
        // Nobody may be listening.
        let _ = self.fetched.send(());
    }

    /// Fires whenever content a sync left out was fetched.
    pub(crate) fn fetched_events(&self) -> impl Stream<Item = ()> + Send + use<> {
        n0_future::stream::unfold(self.fetched.subscribe(), |mut fetched| async move {
            match fetched.recv().await {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    Some(((), fetched))
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
            }
        })
        // It may be asked again after its end, when it is one of two.
        .fuse()
    }

    /// Starts syncing with the other nodes in the registry.
    pub async fn start_sync(&self, own_id: PublicKey) -> anyhow::Result<()> {
        let peers = self.peers(own_id).await?;
        if !peers.is_empty() {
            self.doc.start_sync(peers).await?;
        }
        Ok(())
    }

    /// Keeps [`NodeRegistry::last_sync`] up to date from now on.
    pub(crate) async fn follow_syncs(&self) -> anyhow::Result<()> {
        let mut events = self.doc.subscribe().await?;
        let synced = self.synced.clone();
        tokio::spawn(async move {
            while let Some(event) = events.next().await {
                if let Ok(LiveEvent::SyncFinished(sync)) = event
                    && sync.result.is_ok()
                {
                    let took = sync.started.elapsed().unwrap_or_default();
                    let started = Instant::now().checked_sub(took);
                    let mut synced = synced.lock().expect("sync lock is not poisoned");
                    *synced = started.max(*synced);
                }
            }
        });
        Ok(())
    }

    /// When the last sync that succeeded had started: what the others wrote
    /// before is known here, though its content may still be missing.
    pub(crate) fn last_sync(&self) -> Option<Instant> {
        *self.synced.lock().expect("sync lock is not poisoned")
    }

    /// The other members, to be dialed by their id: only the endpoint's
    /// lookup knows which of the addresses they reported are still theirs.
    pub(crate) async fn peers(&self, own_id: PublicKey) -> anyhow::Result<Vec<EndpointAddr>> {
        Ok(self
            .list_nodes()
            .await?
            .into_iter()
            .filter(|entry| entry.node_id != *own_id.as_bytes())
            .filter_map(|entry| PublicKey::from_bytes(&entry.node_id).ok())
            .map(EndpointAddr::new)
            .collect())
    }

    /// The registry document.
    pub(crate) fn doc(&self) -> &Doc {
        &self.doc
    }

    pub(crate) fn blobs(&self) -> &BlobsStore {
        &self.blobs
    }

    /// The current root key.
    pub(crate) fn root_key(&self) -> ssh_key::PublicKey {
        self.root_chain().current
    }

    /// The current root key and the retired ones.
    pub(crate) fn root_chain(&self) -> RootChain {
        self.chain
            .read()
            .expect("chain lock is not poisoned")
            .clone()
    }

    /// Follows the stored rotations from the original root key again.
    /// Returns whether the current root key changed.
    pub(crate) async fn refresh_chain(&self) -> anyhow::Result<bool> {
        let followed: Vec<RootRotation> = match self.db.registry().followed_rotations()? {
            Some(bytes) => postcard::from_bytes(&bytes)?,
            None => Vec::new(),
        };
        let chain = current_root_after(
            &self.original_root,
            self.cluster_id,
            &followed,
            &self.rotations().await?,
        );
        let mut held = self.chain.write().expect("chain lock is not poisoned");
        // Two refreshes at once: the longer chain stays.
        if chain.followed.len() < held.followed.len() {
            return Ok(false);
        }
        if chain.followed != followed {
            // Written before it counts, so a restart follows the same.
            let bytes = postcard::to_stdvec(&chain.followed)?;
            self.db.registry().set_followed_rotations(&bytes)?;
        }
        let changed = held.current != chain.current;
        if changed {
            tracing::info!(
                root_key = %chain.current.fingerprint(ssh_key::HashAlg::Sha256),
                sequence = chain.sequence,
                "following a root key rotation"
            );
        }
        *held = chain;
        Ok(changed)
    }

    /// This node's id: its docs author is its node key.
    pub(crate) fn own_id(&self) -> anyhow::Result<PublicKey> {
        Ok(PublicKey::from_bytes(self.author.as_bytes())?)
    }

    /// Whether this node founded the cluster.
    pub(crate) fn is_founder(&self) -> anyhow::Result<bool> {
        Ok(self.cluster_id.is_founder(self.own_id()?))
    }

    /// The live events of the registry document.
    pub(crate) async fn subscribe(&self) -> anyhow::Result<LiveEvents> {
        Ok(Box::pin(self.doc.subscribe().await?))
    }

    /// The ticket of the state document, as the founder wrote it. Every
    /// member can write the key, so only the founder's entry counts.
    pub(crate) async fn state_ticket(&self) -> anyhow::Result<Option<DocTicket>> {
        let stream = self.doc.get_many(Query::key_exact(STATE_DOC_KEY)).await?;
        let mut stream = std::pin::pin!(stream);
        while let Some(entry) = stream.next().await.transpose()? {
            let founder = PublicKey::from_bytes(entry.author().as_bytes())
                .is_ok_and(|author| self.cluster_id.is_founder(author));
            if !founder {
                tracing::debug!("ignoring a state-doc entry not written by the founder");
                continue;
            }
            // Content still downloading counts once it is here.
            let Ok(bytes) = self.blobs.blobs().get_bytes(entry.content_hash()).await else {
                continue;
            };
            match std::str::from_utf8(&bytes)
                .map_err(anyhow::Error::from)
                .and_then(|text| Ok(text.parse::<DocTicket>()?))
            {
                Ok(ticket) => return Ok(Some(ticket)),
                Err(e) => tracing::warn!(error = %e, "ignoring an invalid state-doc entry"),
            }
        }
        Ok(None)
    }

    /// Names the state document for the whole cluster. Only the founder's
    /// entry counts.
    pub(crate) async fn set_state_ticket(&self, ticket: &DocTicket) -> anyhow::Result<()> {
        self.doc
            .set_bytes(self.author, STATE_DOC_KEY, ticket.to_string().into_bytes())
            .await?;
        Ok(())
    }

    /// Every root rotation stored in the registry, by any author, valid or
    /// not: [`crate::rotation::current_root`] checks them.
    pub(crate) async fn rotations(&self) -> anyhow::Result<Vec<RootRotation>> {
        let stream = self
            .doc
            .get_many(Query::key_prefix(ROTATIONS_PREFIX).build())
            .await?;
        let mut stream = std::pin::pin!(stream);
        let mut rotations = Vec::new();
        while let Some(entry) = stream.next().await.transpose()? {
            // Content still downloading counts once it is here.
            let Ok(bytes) = self.blobs.blobs().get_bytes(entry.content_hash()).await else {
                continue;
            };
            match RootRotation::from_bytes(&bytes) {
                Ok(rotation) => rotations.push(rotation),
                Err(e) => tracing::debug!(error = %e, "ignoring an invalid root rotation entry"),
            }
        }
        Ok(rotations)
    }

    /// Stores a root rotation for the whole cluster, if the current root key
    /// signed it and its sequence is new, and follows it. Returns its
    /// sequence.
    pub(crate) async fn add_rotation(&self, rotation: &RootRotation) -> anyhow::Result<u64> {
        let chain = self.root_chain();
        let claims = rotation.verify(&chain.current, self.cluster_id)?;
        if claims.sequence <= chain.sequence {
            anyhow::bail!(
                "The rotation's sequence {} is not above the last one, {}",
                claims.sequence,
                chain.sequence
            );
        }
        let mut key = ROTATIONS_PREFIX.to_vec();
        key.extend_from_slice(claims.sequence.to_string().as_bytes());
        self.doc
            .set_bytes(self.author, key, rotation.to_bytes()?)
            .await?;
        self.refresh_chain().await?;
        Ok(claims.sequence)
    }

    /// Announces each root rotation that arrives, once its content is here.
    pub(crate) async fn rotation_events(&self) -> anyhow::Result<impl Stream<Item = ()> + use<>> {
        let events = self.doc.subscribe().await?.fuse();
        let fetched = self.fetched_events();
        let mut pending = HashSet::new();
        Ok(events
            .filter_map(move |event| {
                let (entry, ready) = match event.ok()? {
                    LiveEvent::InsertLocal { entry } => (entry, true),
                    LiveEvent::InsertRemote {
                        entry,
                        content_status,
                        ..
                    } => (entry, content_status == ContentStatus::Complete),
                    LiveEvent::ContentReady { hash } => return pending.remove(&hash).then_some(()),
                    _ => return None,
                };
                if !entry.key().starts_with(ROTATIONS_PREFIX) {
                    return None;
                }
                if ready {
                    Some(())
                } else {
                    pending.insert(entry.content_hash());
                    None
                }
            })
            .or(fetched))
    }

    /// Records the addresses and capabilities a node reports for itself.
    pub async fn register(
        &self,
        node_id: PublicKey,
        capabilities: Vec<String>,
        addrs: Vec<SocketAddr>,
    ) -> anyhow::Result<()> {
        let entry = NodeRegistryEntry {
            node_id: *node_id.as_bytes(),
            capabilities,
            addrs,
        };
        let value = postcard::to_stdvec(&entry)?;
        self.doc
            .set_bytes(self.author, prefixed_key(NODES_PREFIX, &node_id), value)
            .await?;
        Ok(())
    }

    /// Makes a node a member with a delegated key's join token (D4.8), if
    /// it lets the node join now: rooted in the current root key, its key
    /// not revoked in the node's snapshot.
    pub async fn admit_endorsed(
        &self,
        node_id: PublicKey,
        token: &EndorsedJoinToken,
    ) -> anyhow::Result<()> {
        token.verify_join(
            &[self.root_key()],
            &self.revoked(),
            self.cluster_id,
            node_id,
        )?;
        if self.is_removed(node_id).await? {
            anyhow::bail!(
                "This node was removed from the cluster. Set it up again so it gets a new node id."
            );
        }
        self.doc
            .set_bytes(
                self.author,
                prefixed_key(MEMBERS_ENDORSED_PREFIX, &node_id),
                token.to_bytes()?,
            )
            .await?;
        Ok(())
    }

    /// Makes a node a member, if its join token lets it join now.
    pub async fn admit(&self, node_id: PublicKey, token: &JoinToken) -> anyhow::Result<()> {
        token.verify_join(&self.root_key(), self.cluster_id, node_id)?;
        if self.is_removed(node_id).await? {
            anyhow::bail!(
                "This node was removed from the cluster. Set it up again so it gets a new node id."
            );
        }

        self.doc
            .set_bytes(
                self.author,
                prefixed_key(MEMBERS_PREFIX, &node_id),
                token.to_bytes()?,
            )
            .await?;
        Ok(())
    }

    pub(crate) fn cluster_id(&self) -> ClusterId {
        self.cluster_id
    }

    pub(crate) async fn is_member_or_removed(&self, node_id: PublicKey) -> anyhow::Result<bool> {
        Ok(self.is_member(node_id).await? || self.is_removed(node_id).await?)
    }

    /// The token that makes the node a member, as the node was given it, if
    /// one of the current root key is here and the node was not removed.
    pub(crate) async fn join_token(
        &self,
        node_id: PublicKey,
    ) -> anyhow::Result<Option<AnyJoinToken>> {
        if self.is_removed(node_id).await? {
            return Ok(None);
        }
        let root_key = self.root_key();
        let token = self
            .find_valid(MEMBERS_PREFIX, node_id, |bytes| {
                let token = JoinToken::from_bytes(bytes)?;
                token.verify_member(&root_key, self.cluster_id, node_id)?;
                Ok(AnyJoinToken::Root(token))
            })
            .await?;
        if token.is_some() {
            return Ok(token);
        }
        self.find_valid(MEMBERS_ENDORSED_PREFIX, node_id, |bytes| {
            let token = EndorsedJoinToken::from_bytes(bytes)?;
            let roots = std::slice::from_ref(&root_key);
            token.verify_member(roots, &BTreeSet::new(), self.cluster_id, node_id)?;
            Ok(AnyJoinToken::Endorsed {
                root_key: root_key.clone(),
                token,
            })
        })
        .await
    }

    /// Every pending machine any member stored, not yet checked.
    pub(crate) async fn pending_nodes(&self) -> anyhow::Result<Vec<PendingNode>> {
        self.pending_nodes_by(|_| true).await
    }

    /// The pending machines this node stored.
    pub(crate) async fn own_pending_nodes(&self) -> anyhow::Result<Vec<PendingNode>> {
        self.pending_nodes_by(|author| author == self.author).await
    }

    async fn pending_nodes_by(
        &self,
        counts: impl Fn(AuthorId) -> bool,
    ) -> anyhow::Result<Vec<PendingNode>> {
        Ok(self
            .entries_under(PENDING_PREFIX)
            .await?
            .into_iter()
            .filter(|(author, _, _)| counts(*author))
            .filter_map(|(_, key, bytes)| {
                let pending: PendingNode = postcard::from_bytes(&bytes).ok()?;
                let node_id = node_of_key(PENDING_PREFIX, &key)?;
                (pending.node_id == *node_id.as_bytes()).then_some(pending)
            })
            .collect())
    }

    pub(crate) async fn set_pending(
        &self,
        node_id: PublicKey,
        pending: &PendingNode,
    ) -> anyhow::Result<()> {
        self.set_own(
            prefixed_key(PENDING_PREFIX, &node_id),
            postcard::to_stdvec(pending)?,
        )
        .await
    }

    /// Deletes this node's entry for a pending machine.
    pub(crate) async fn delete_pending(&self, node_id: PublicKey) -> anyhow::Result<()> {
        self.doc
            .del(self.author, prefixed_key(PENDING_PREFIX, &node_id))
            .await?;
        Ok(())
    }

    /// Checks that the current root key signed a removal for this cluster
    /// and returns the node it removes: what a new removal needs.
    #[cfg(test)]
    pub fn verify_removal(&self, removal: &NodeRemoval) -> anyhow::Result<PublicKey> {
        removal.verify_for(&self.root_key(), self.cluster_id)
    }

    /// Checks a new removal, by the root key or a delegated key (D4.8): the
    /// current root key only, and an endorsed one must not be revoked.
    pub fn verify_new_removal(&self, removal: &AnyRemoval) -> anyhow::Result<PublicKey> {
        removal.verify_for(&[self.root_key()], &self.revoked(), self.cluster_id)
    }

    /// Checks a removal as stored: by the current root key or a retired
    /// one, or endorsed by a key whose token any of them minted, revoked or
    /// not. A removal only takes rights away, so it is forever (D4.8).
    pub(crate) fn verify_any_stored_removal(
        &self,
        removal: &AnyRemoval,
    ) -> anyhow::Result<PublicKey> {
        removal.verify_for(
            &self.root_chain().all_keys(),
            &BTreeSet::new(),
            self.cluster_id,
        )
    }

    /// Records a node's removal. Returns false if it is not a member.
    #[cfg(test)]
    pub async fn remove(&self, removal: &NodeRemoval) -> anyhow::Result<bool> {
        self.remove_any(&AnyRemoval::Root(removal.clone())).await
    }

    /// Records a node's removal, by the root key under `removed-nodes/` or
    /// endorsed under `removed-nodes-endorsed/`. Returns false if it is not
    /// a member.
    pub async fn remove_any(&self, removal: &AnyRemoval) -> anyhow::Result<bool> {
        let node_id = self.verify_any_stored_removal(removal)?;
        // A node told of its own removal records it even while its first
        // sync has not brought its own join token yet: it must not start
        // again as a member.
        if node_id != self.own_id()? && !self.is_member(node_id).await? {
            return Ok(false);
        }
        let prefix = match removal {
            AnyRemoval::Root(_) => REMOVED_PREFIX,
            AnyRemoval::Endorsed(_) => REMOVED_ENDORSED_PREFIX,
        };
        self.doc
            .set_bytes(
                self.author,
                prefixed_key(prefix, &node_id),
                removal.to_bytes()?,
            )
            .await?;
        Ok(true)
    }

    pub async fn is_removed(&self, node_id: PublicKey) -> anyhow::Result<bool> {
        Ok(self.removal_of(node_id).await?.is_some())
    }

    /// The removal that put the node out of the cluster, if it was removed:
    /// a root removal under `removed-nodes/` or an endorsed one under
    /// `removed-nodes-endorsed/`, each read only as its own kind.
    pub async fn removal_of(&self, node_id: PublicKey) -> anyhow::Result<Option<AnyRemoval>> {
        let check = |removal: AnyRemoval| {
            let removed = self.verify_any_stored_removal(&removal)?;
            anyhow::ensure!(removed == node_id, "the removal is for another node");
            Ok(removal)
        };
        if let Some(removal) = self
            .find_valid(REMOVED_PREFIX, node_id, |bytes| {
                check(AnyRemoval::Root(NodeRemoval::from_bytes(bytes)?))
            })
            .await?
        {
            return Ok(Some(removal));
        }
        self.find_valid(REMOVED_ENDORSED_PREFIX, node_id, |bytes| {
            check(AnyRemoval::Endorsed(EndorsedRemoval::from_bytes(bytes)?))
        })
        .await
    }

    /// The token revocation ids of the node's current snapshot (D4.4), for
    /// new actions of delegated keys.
    pub(crate) fn revoked(&self) -> BTreeSet<Vec<u8>> {
        self.revoked
            .read()
            .expect("revoked lock is not poisoned")
            .clone()
    }

    /// Takes the revocation ids of a new snapshot.
    pub(crate) fn set_revoked(&self, revoked: BTreeSet<Vec<u8>>) {
        *self.revoked.write().expect("revoked lock is not poisoned") = revoked;
    }

    /// The addresses a node last reported for itself, member or not. None
    /// if the report's content is not here (yet).
    pub async fn reported_addrs(&self, node_id: PublicKey) -> anyhow::Result<Vec<SocketAddr>> {
        let query = Query::author(author_of(node_id))
            .key_exact(prefixed_key(NODES_PREFIX, &node_id))
            .build();
        let Some(entry) = self.doc.get_one(query).await? else {
            return Ok(Vec::new());
        };
        let Ok(bytes) = self.blobs.blobs().get_bytes(entry.content_hash()).await else {
            return Ok(Vec::new());
        };
        Ok(postcard::from_bytes::<NodeRegistryEntry>(&bytes)?.addrs)
    }

    /// Nodes that may have been removed from now on, by this node or others,
    /// announced once the removal's content is here. Check each with
    /// [`NodeRegistry::is_removed`]: any member can write such an entry.
    pub async fn removal_candidates(
        &self,
    ) -> anyhow::Result<impl Stream<Item = PublicKey> + use<>> {
        // `None`: content a sync left out was fetched.
        let events = self
            .doc
            .subscribe()
            .await?
            .fuse()
            .map(Some)
            .or(self.fetched_events().map(|()| None));
        // Removals synced from other nodes whose content is still
        // downloading, by content hash.
        let mut pending = HashMap::new();
        Ok(events.flat_map(move |event| {
            let candidates: Vec<PublicKey> = match event {
                // Any of them may have arrived; each is checked anyway.
                None => pending.values().copied().collect(),
                Some(event) => removal_candidate(event, &mut pending).into_iter().collect(),
            };
            n0_future::stream::iter(candidates)
        }))
    }

    /// Fires whenever a node report (`nodes/`) arrives or is written here,
    /// once its content is here (D2.1).
    pub(crate) async fn node_report_events(
        &self,
    ) -> anyhow::Result<impl Stream<Item = ()> + use<>> {
        self.events_under(NODES_PREFIX).await
    }

    /// Fires whenever a relay report (`relay/`) arrives or is written here,
    /// once its content is here (D2.5).
    pub(crate) async fn relay_report_events(
        &self,
    ) -> anyhow::Result<impl Stream<Item = ()> + use<>> {
        self.events_under(RELAY_PREFIX).await
    }

    /// Records the relay this node runs (D2.5).
    pub(crate) async fn report_relay(&self, report: &RelayReport) -> anyhow::Result<()> {
        let node_id = PublicKey::from_bytes(&report.node_id)?;
        self.doc
            .set_bytes(
                self.author,
                prefixed_key(RELAY_PREFIX, &node_id),
                report.to_bytes(),
            )
            .await?;
        Ok(())
    }

    /// Takes this node's relay report back, if there is one.
    pub(crate) async fn withdraw_relay(&self) -> anyhow::Result<()> {
        let key = prefixed_key(RELAY_PREFIX, &self.own_id()?);
        self.doc.del(self.author, key).await?;
        Ok(())
    }

    /// Writes a relay report as the node `key` itself would, for tests.
    #[cfg(test)]
    pub(crate) async fn report_relay_as(
        &self,
        docs: &iroh_docs::protocol::Docs,
        key: &iroh::SecretKey,
        report: &RelayReport,
    ) -> anyhow::Result<()> {
        let author = iroh_docs::Author::from_bytes(&key.to_bytes());
        docs.author_import(author.clone()).await?;
        let node_id = PublicKey::from_bytes(&report.node_id)?;
        self.doc
            .set_bytes(
                author.id(),
                prefixed_key(RELAY_PREFIX, &node_id),
                report.to_bytes(),
            )
            .await?;
        Ok(())
    }

    /// The relays the members run: each report counts only if the node it
    /// names wrote it and is a member (D2.5).
    pub(crate) async fn relay_reports(&self) -> anyhow::Result<Vec<RelayReport>> {
        let query = Query::key_prefix(RELAY_PREFIX).build();
        let stream = self.doc.get_many(query).await?;
        let mut stream = std::pin::pin!(stream);
        let mut reports = Vec::new();
        while let Some(entry) = stream.next().await.transpose()? {
            let Some(reporter) = node_of_key(RELAY_PREFIX, entry.key()) else {
                continue;
            };
            if entry.author() != author_of(reporter) {
                tracing::debug!(node_id = %reporter, "ignoring a relay report written by another node");
                continue;
            }
            let Ok(bytes) = self.blobs.blobs().get_bytes(entry.content_hash()).await else {
                continue;
            };
            match RelayReport::from_bytes(&bytes) {
                Ok(report) if report.node_id == *reporter.as_bytes() => {
                    if self.is_member(reporter).await? {
                        reports.push(report);
                    }
                }
                Ok(_) => {
                    tracing::debug!(node_id = %reporter, "ignoring a relay report about another node")
                }
                Err(e) => tracing::debug!(error = %e, "skipping an invalid relay report"),
            }
        }
        Ok(reports)
    }

    /// Records the name this node reports for itself (D9.3).
    pub(crate) async fn report_name(&self, node_id: PublicKey, name: &str) -> anyhow::Result<()> {
        let value = NodeName {
            node_id: *node_id.as_bytes(),
            name: name.to_owned(),
        };
        self.doc
            .set_bytes(
                self.author,
                prefixed_key(NAMES_PREFIX, &node_id),
                postcard::to_stdvec(&value)?,
            )
            .await?;
        Ok(())
    }

    /// Writes a name report as the node `key` itself would, for tests.
    #[cfg(test)]
    pub(crate) async fn report_name_as(
        &self,
        docs: &iroh_docs::protocol::Docs,
        key: &iroh::SecretKey,
        about: PublicKey,
        name: &str,
    ) -> anyhow::Result<()> {
        let author = iroh_docs::Author::from_bytes(&key.to_bytes());
        docs.author_import(author.clone()).await?;
        let value = NodeName {
            node_id: *about.as_bytes(),
            name: name.to_owned(),
        };
        self.doc
            .set_bytes(
                author.id(),
                prefixed_key(NAMES_PREFIX, &key.public()),
                postcard::to_stdvec(&value)?,
            )
            .await?;
        Ok(())
    }

    /// The names the nodes report for themselves: each counts only if the
    /// node it names wrote it, like [`NodeRegistry::list_nodes`].
    pub(crate) async fn names(&self) -> anyhow::Result<BTreeMap<PublicKey, String>> {
        let query = Query::key_prefix(NAMES_PREFIX).build();
        let stream = self.doc.get_many(query).await?;
        let mut stream = std::pin::pin!(stream);
        let mut names = BTreeMap::new();
        while let Some(entry) = stream.next().await.transpose()? {
            let Some(reporter) = node_of_key(NAMES_PREFIX, entry.key()) else {
                continue;
            };
            if entry.author() != author_of(reporter) {
                tracing::debug!(node_id = %reporter, "ignoring a name written by another node");
                continue;
            }
            let Ok(bytes) = self.blobs.blobs().get_bytes(entry.content_hash()).await else {
                continue;
            };
            match postcard::from_bytes::<NodeName>(&bytes) {
                Ok(name) if name.node_id == *reporter.as_bytes() => {
                    if is_plain_name(&name.name) {
                        names.insert(reporter, name.name);
                    } else {
                        tracing::debug!(node_id = %reporter, "ignoring a name that is no hostname");
                    }
                }
                Ok(_) => tracing::debug!(node_id = %reporter, "ignoring a name about another node"),
                Err(e) => tracing::debug!(error = %e, "skipping an invalid name"),
            }
        }
        Ok(names)
    }

    /// Records the containers this node runs (D8.5).
    pub(crate) async fn report_containers(&self, report: &NodeContainers) -> anyhow::Result<()> {
        let node_id = PublicKey::from_bytes(&report.node_id)?;
        self.set_own(
            prefixed_key(STATUS_PREFIX, &node_id),
            postcard::to_stdvec(report)?,
        )
        .await
    }

    /// The containers the members report: each report counts only if the
    /// node it names wrote it and is a member, like
    /// [`NodeRegistry::names`].
    pub(crate) async fn container_reports(
        &self,
    ) -> anyhow::Result<BTreeMap<PublicKey, NodeContainers>> {
        let mut reports = BTreeMap::new();
        for (author, key, bytes) in self.entries_under(STATUS_PREFIX).await? {
            let Some(reporter) = node_of_key(STATUS_PREFIX, &key) else {
                continue;
            };
            if author != author_of(reporter) {
                tracing::debug!(node_id = %reporter, "ignoring a status written by another node");
                continue;
            }
            match postcard::from_bytes::<NodeContainers>(&bytes) {
                Ok(report) if report.node_id == *reporter.as_bytes() => {
                    if self.is_member(reporter).await? {
                        reports.insert(reporter, report);
                    }
                }
                Ok(_) => {
                    tracing::debug!(node_id = %reporter, "ignoring a status about another node")
                }
                Err(e) => tracing::debug!(error = %e, "skipping an invalid status"),
            }
        }
        Ok(reports)
    }

    /// Writes a report of this node about itself.
    pub(crate) async fn report<T: NodeReport>(&self, report: &T) -> anyhow::Result<()> {
        let node_id = PublicKey::from_bytes(&report.node_id())?;
        self.set_own(
            prefixed_key(T::PREFIX, &node_id),
            postcard::to_stdvec(report)?,
        )
        .await
    }

    /// The reports of one kind: each counts only if the node it names wrote
    /// it and is a member, like [`NodeRegistry::container_reports`].
    pub(crate) async fn reports<T: NodeReport>(&self) -> anyhow::Result<BTreeMap<PublicKey, T>> {
        let mut reports = BTreeMap::new();
        for (author, key, bytes) in self.entries_under(T::PREFIX).await? {
            let kind = String::from_utf8_lossy(T::PREFIX);
            let Some(reporter) = node_of_key(T::PREFIX, &key) else {
                continue;
            };
            if author != author_of(reporter) {
                tracing::debug!(node_id = %reporter, %kind, "ignoring a report written by another node");
                continue;
            }
            match postcard::from_bytes::<T>(&bytes) {
                Ok(report) if report.node_id() == *reporter.as_bytes() => {
                    if self.is_member(reporter).await? {
                        reports.insert(reporter, report);
                    }
                }
                Ok(_) => {
                    tracing::debug!(node_id = %reporter, %kind, "ignoring a report about another node")
                }
                Err(e) => tracing::debug!(error = %e, %kind, "skipping an invalid report"),
            }
        }
        Ok(reports)
    }

    /// Records the version this node runs (D12.3).
    pub(crate) async fn report_version(
        &self,
        report: &crate::upgrade::VersionReport,
    ) -> anyhow::Result<()> {
        let node_id = PublicKey::from_bytes(&report.node_id)?;
        self.set_own(
            prefixed_key(VERSION_PREFIX, &node_id),
            postcard::to_stdvec(report)?,
        )
        .await
    }

    /// The versions the members report: each counts only if the node it
    /// names wrote it and is a member, like
    /// [`NodeRegistry::container_reports`].
    pub(crate) async fn version_reports(
        &self,
    ) -> anyhow::Result<BTreeMap<PublicKey, crate::upgrade::VersionReport>> {
        let mut reports = BTreeMap::new();
        for (author, key, bytes) in self.entries_under(VERSION_PREFIX).await? {
            let Some(reporter) = node_of_key(VERSION_PREFIX, &key) else {
                continue;
            };
            if author != author_of(reporter) {
                tracing::debug!(node_id = %reporter, "ignoring a version written by another node");
                continue;
            }
            match postcard::from_bytes::<crate::upgrade::VersionReport>(&bytes) {
                Ok(report) if report.node_id == *reporter.as_bytes() => {
                    if self.is_member(reporter).await? {
                        reports.insert(reporter, report);
                    }
                }
                Ok(_) => {
                    tracing::debug!(node_id = %reporter, "ignoring a version about another node")
                }
                Err(e) => tracing::debug!(error = %e, "skipping an invalid version report"),
            }
        }
        Ok(reports)
    }

    /// Fires whenever a version report (`version/`) arrives or is written
    /// here.
    pub(crate) async fn version_events(&self) -> anyhow::Result<impl Stream<Item = ()> + use<>> {
        self.events_under(VERSION_PREFIX).await
    }

    /// Records what this node says about its orchester-os (D19.8).
    pub(crate) async fn report_os(&self, report: &types::OsReport) -> anyhow::Result<()> {
        let node_id = PublicKey::from_bytes(&report.node_id)?;
        self.set_own(
            prefixed_key(OS_PREFIX, &node_id),
            postcard::to_stdvec(report)?,
        )
        .await
    }

    /// The members that run orchester-os: each report counts only if the
    /// node it names wrote it and is a member, like
    /// [`NodeRegistry::version_reports`].
    pub(crate) async fn os_reports(&self) -> anyhow::Result<BTreeMap<PublicKey, types::OsReport>> {
        Ok(self.known_os_reports().await?.0)
    }

    /// [`NodeRegistry::os_reports`], or `None` while a member's newest one is
    /// still on its way: without it that node would seem not to exist.
    pub(crate) async fn all_os_reports(
        &self,
    ) -> anyhow::Result<Option<BTreeMap<PublicKey, types::OsReport>>> {
        let (reports, missing) = self.known_os_reports().await?;
        Ok((!missing).then_some(reports))
    }

    /// The reports whose content is here, and whether one of a member is not.
    async fn known_os_reports(
        &self,
    ) -> anyhow::Result<(BTreeMap<PublicKey, types::OsReport>, bool)> {
        let query = Query::key_prefix(OS_PREFIX).build();
        let mut entries = std::pin::pin!(self.doc.get_many(query).await?);
        let mut reports = BTreeMap::new();
        let mut missing = false;
        while let Some(entry) = entries.next().await.transpose()? {
            let Some(reporter) = node_of_key(OS_PREFIX, entry.key()) else {
                continue;
            };
            if entry.author() != author_of(reporter) {
                tracing::debug!(node_id = %reporter, "ignoring an OS report written by another node");
                continue;
            }
            if !self.is_member(reporter).await? {
                continue;
            }
            let Ok(bytes) = self.blobs.blobs().get_bytes(entry.content_hash()).await else {
                missing = true;
                continue;
            };
            match postcard::from_bytes::<types::OsReport>(&bytes) {
                Ok(report) if report.node_id == *reporter.as_bytes() => {
                    reports.insert(reporter, report);
                }
                Ok(_) => {
                    tracing::debug!(node_id = %reporter, "ignoring an OS report about another node")
                }
                Err(e) => tracing::debug!(error = %e, "skipping an invalid OS report"),
            }
        }
        Ok((reports, missing))
    }

    /// Records a release of orchester-os, a `SignedManifest` (D19.8).
    pub(crate) async fn add_os_release(
        &self,
        version: &semver::Version,
        manifest: Vec<u8>,
    ) -> anyhow::Result<()> {
        self.set_own(os_release_key(version), manifest).await
    }

    /// The releases of orchester-os the release key signed, oldest first
    /// (D19.8).
    pub(crate) async fn os_releases(&self) -> anyhow::Result<Vec<crate::os_update::Release>> {
        let entries = self.entries_under(OS_RELEASE_PREFIX).await?;
        Ok(crate::os_update::releases(
            entries.into_iter().map(|(_, _, manifest)| manifest),
            &helper::release::release_key(),
        ))
    }

    /// The signed manifest of `release`, for the helper (D19.8).
    pub(crate) async fn signed_os_release(
        &self,
        release: &crate::os_update::Release,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let entries = self.entries_at(&os_release_key(&release.version)).await?;
        let is_release = |entry: &Vec<u8>| {
            helper::release::SignedManifest::from_bytes(entry)
                .and_then(|signed| signed.verify(&helper::release::release_key()))
                .is_ok_and(|manifest| manifest == release.manifest)
        };
        Ok(entries
            .into_iter()
            .map(|(_, manifest)| manifest)
            .find(is_release))
    }

    /// Removes a release this node recorded (D19.8).
    pub(crate) async fn delete_os_release(&self, version: &semver::Version) -> anyhow::Result<()> {
        self.doc.del(self.author, os_release_key(version)).await?;
        Ok(())
    }

    /// Records this node's power report (D14.2).
    pub(crate) async fn report_power(&self, report: &types::PowerReport) -> anyhow::Result<()> {
        let node_id = PublicKey::from_bytes(&report.node_id)?;
        self.set_own(
            prefixed_key(POWER_PREFIX, &node_id),
            postcard::to_stdvec(report)?,
        )
        .await
    }

    /// The power reports of the members: each counts only if the node it
    /// names wrote it and is a member, like
    /// [`NodeRegistry::version_reports`].
    pub(crate) async fn power_reports(
        &self,
    ) -> anyhow::Result<BTreeMap<PublicKey, types::PowerReport>> {
        let mut reports = BTreeMap::new();
        for (author, key, bytes) in self.entries_under(POWER_PREFIX).await? {
            let Some(reporter) = node_of_key(POWER_PREFIX, &key) else {
                continue;
            };
            if author != author_of(reporter) {
                tracing::debug!(node_id = %reporter, "ignoring a power report written by another node");
                continue;
            }
            match postcard::from_bytes::<types::PowerReport>(&bytes) {
                Ok(report) if report.node_id == *reporter.as_bytes() => {
                    if self.is_member(reporter).await? {
                        reports.insert(reporter, report);
                    }
                }
                Ok(_) => {
                    tracing::debug!(node_id = %reporter, "ignoring a power report about another node")
                }
                Err(e) => tracing::debug!(error = %e, "skipping an invalid power report"),
            }
        }
        Ok(reports)
    }

    /// Fires whenever a power report (`power/`) arrives or is written here.
    pub(crate) async fn power_events(&self) -> anyhow::Result<impl Stream<Item = ()> + use<>> {
        self.events_under(POWER_PREFIX).await
    }

    /// Records this node's network report (D6.1).
    pub(crate) async fn report_net(&self, report: &crate::net::NetReport) -> anyhow::Result<()> {
        let node_id = PublicKey::from_bytes(&report.node_id)?;
        self.set_own(
            prefixed_key(NET_PREFIX, &node_id),
            postcard::to_stdvec(report)?,
        )
        .await
    }

    /// The network reports of the nodes: each counts only if the node it
    /// names wrote it, like [`NodeRegistry::names`]. Membership is left to
    /// the caller (`net::subnets::assign`).
    pub(crate) async fn net_reports(&self) -> anyhow::Result<Vec<crate::net::NetReport>> {
        let mut reports = Vec::new();
        for (author, key, bytes) in self.entries_under(NET_PREFIX).await? {
            let Some(reporter) = node_of_key(NET_PREFIX, &key) else {
                continue;
            };
            if author != author_of(reporter) {
                tracing::debug!(node_id = %reporter, "ignoring a network report written by another node");
                continue;
            }
            match postcard::from_bytes::<crate::net::NetReport>(&bytes) {
                Ok(report) if report.node_id == *reporter.as_bytes() => reports.push(report),
                Ok(_) => {
                    tracing::debug!(node_id = %reporter, "ignoring a network report about another node")
                }
                Err(e) => tracing::debug!(error = %e, "skipping an invalid network report"),
            }
        }
        Ok(reports)
    }

    /// Fires whenever a network report (`net/`) or a node report
    /// (`nodes/`, which changes who is a member) arrives or is written here.
    pub(crate) async fn net_report_events(&self) -> anyhow::Result<impl Stream<Item = ()> + use<>> {
        Ok(self
            .events_under(NET_PREFIX)
            .await?
            .or(self.events_under(NODES_PREFIX).await?))
    }

    /// Fires whenever a container report (`status/`) arrives or is written
    /// here (D6.5).
    pub(crate) async fn status_report_events(
        &self,
    ) -> anyhow::Result<impl Stream<Item = ()> + use<>> {
        self.events_under(STATUS_PREFIX).await
    }

    /// Every entry under `prefix` whose content is here, by every author:
    /// `(author, key, content)`. Node-written values (Part III) check the
    /// author themselves.
    pub(crate) async fn entries_under(
        &self,
        prefix: &[u8],
    ) -> anyhow::Result<Vec<(AuthorId, Vec<u8>, Vec<u8>)>> {
        let stream = self.doc.get_many(Query::key_prefix(prefix).build()).await?;
        self.collect_entries(stream).await
    }

    /// Every entry under exactly `key` whose content is here, by every
    /// author: `(author, content)`.
    pub(crate) async fn entries_at(&self, key: &[u8]) -> anyhow::Result<Vec<(AuthorId, Vec<u8>)>> {
        let stream = self.doc.get_many(Query::key_exact(key)).await?;
        Ok(self
            .collect_entries(stream)
            .await?
            .into_iter()
            .map(|(author, _, content)| (author, content))
            .collect())
    }

    /// The keys of the entries a scheduler plans with whose content is
    /// not here yet.
    pub(crate) async fn missing_for_plans(&self) -> anyhow::Result<Vec<Vec<u8>>> {
        let mut missing = Vec::new();
        for prefix in [
            MEMBERS_PREFIX,
            MEMBERS_ENDORSED_PREFIX,
            crate::placement::PREFIX,
            crate::volumes::NodeVolumes::PREFIX,
            crate::replication::CopyReport::PREFIX,
        ] {
            let stream = self.doc.get_many(Query::key_prefix(prefix).build()).await?;
            let mut stream = std::pin::pin!(stream);
            while let Some(entry) = stream.next().await.transpose()? {
                let status = self.blobs.blobs().status(entry.content_hash()).await?;
                if entry.content_len() > 0 && !matches!(status, BlobStatus::Complete { .. }) {
                    missing.push(entry.key().to_vec());
                }
            }
        }
        Ok(missing)
    }

    /// Whether the entry at `key` can make a node a member.
    pub(crate) fn is_about_members(key: &[u8]) -> bool {
        key.starts_with(MEMBERS_PREFIX) || key.starts_with(MEMBERS_ENDORSED_PREFIX)
    }

    async fn collect_entries(
        &self,
        stream: impl Stream<Item = anyhow::Result<iroh_docs::Entry>>,
    ) -> anyhow::Result<Vec<(AuthorId, Vec<u8>, Vec<u8>)>> {
        let mut stream = std::pin::pin!(stream);
        let mut entries = Vec::new();
        while let Some(entry) = stream.next().await.transpose()? {
            // Content synced from another node may still be downloading.
            let Ok(bytes) = self.blobs.blobs().get_bytes(entry.content_hash()).await else {
                continue;
            };
            entries.push((entry.author(), entry.key().to_vec(), bytes.to_vec()));
        }
        Ok(entries)
    }

    /// Writes `value` under `key` as this node.
    pub(crate) async fn set_own(&self, key: Vec<u8>, value: Vec<u8>) -> anyhow::Result<()> {
        self.doc.set_bytes(self.author, key, value).await?;
        Ok(())
    }

    /// Writes `value` under `key` as the node `key` itself would, for tests.
    #[cfg(test)]
    pub(crate) async fn set_as(
        &self,
        docs: &iroh_docs::protocol::Docs,
        node_key: &iroh::SecretKey,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> anyhow::Result<()> {
        let author = iroh_docs::Author::from_bytes(&node_key.to_bytes());
        docs.author_import(author.clone()).await?;
        self.doc.set_bytes(author.id(), key, value).await?;
        Ok(())
    }

    /// Fires whenever an entry under `prefix` arrives or is written here,
    /// once its content is here.
    pub(crate) async fn events_under(
        &self,
        prefix: &'static [u8],
    ) -> anyhow::Result<impl Stream<Item = ()> + use<>> {
        let events = self.doc.subscribe().await?.fuse();
        let fetched = self.fetched_events();
        let mut pending = std::collections::HashSet::new();
        Ok(events
            .filter_map(move |event| {
                let (entry, ready) = match event.ok()? {
                    LiveEvent::InsertLocal { entry } => (entry, true),
                    LiveEvent::InsertRemote {
                        entry,
                        content_status,
                        ..
                    } => (entry, content_status == ContentStatus::Complete),
                    LiveEvent::ContentReady { hash } => return pending.remove(&hash).then_some(()),
                    _ => return None,
                };
                if !entry.key().starts_with(prefix) {
                    return None;
                }
                if ready {
                    Some(())
                } else {
                    pending.insert(entry.content_hash());
                    None
                }
            })
            .or(fetched))
    }

    /// Writes a node report as the node `key` itself would, for tests of
    /// other modules.
    #[cfg(test)]
    pub(crate) async fn register_as(
        &self,
        docs: &iroh_docs::protocol::Docs,
        key: &iroh::SecretKey,
        addrs: Vec<SocketAddr>,
    ) -> anyhow::Result<()> {
        let author = iroh_docs::Author::from_bytes(&key.to_bytes());
        docs.author_import(author.clone()).await?;
        let entry = NodeRegistryEntry {
            node_id: *key.public().as_bytes(),
            capabilities: Vec::new(),
            addrs,
        };
        self.doc
            .set_bytes(
                author.id(),
                prefixed_key(NODES_PREFIX, &key.public()),
                postcard::to_stdvec(&entry)?,
            )
            .await?;
        Ok(())
    }

    /// The members of the cluster, with what they reported for themselves.
    pub async fn list_nodes(&self) -> anyhow::Result<Vec<NodeRegistryEntry>> {
        // Every author may write under any key, so a report only counts if
        // the node it is about wrote it. All authors are queried, since a
        // newer entry of another member would hide the node's own.
        let query = Query::key_prefix(NODES_PREFIX).build();
        let stream = self.doc.get_many(query).await?;
        let mut stream = std::pin::pin!(stream);
        let mut entries = Vec::new();
        while let Some(entry) = stream.next().await.transpose()? {
            let Some(reporter) = node_of_key(NODES_PREFIX, entry.key()) else {
                continue;
            };
            if entry.author() != author_of(reporter) {
                tracing::debug!(node_id = %reporter, "ignoring a report written by another node");
                continue;
            }
            // The content of an entry synced from another node may still be
            // downloading.
            let bytes = match self.blobs.blobs().get_bytes(entry.content_hash()).await {
                Ok(bytes) => Some(bytes),
                Err(e) => {
                    tracing::debug!(node_id = %reporter, error = %e, "a report's content is not here yet");
                    None
                }
            };
            let report = bytes.and_then(|bytes| {
                postcard::from_bytes::<NodeRegistryEntry>(&bytes)
                    .ok()
                    .filter(|report| report.node_id == *reporter.as_bytes())
            });
            // A member is one by what the root key signed, so it is listed
            // and counts towards the majority even while its report cannot
            // be read; only its addresses are missing then.
            let mut report = report.unwrap_or(NodeRegistryEntry {
                node_id: *reporter.as_bytes(),
                capabilities: Vec::new(),
                addrs: Vec::new(),
            });
            report.capabilities.retain(|text| is_plain_name(text));
            entries.push(report);
        }

        let mut listed = Vec::new();
        for entry in entries {
            let member = match PublicKey::from_bytes(&entry.node_id) {
                Ok(id) => self.is_member(id).await?,
                Err(_) => false,
            };
            if member {
                listed.push(entry);
            }
        }
        Ok(listed)
    }

    /// A ticket that lets a new node read and write the registry.
    pub async fn share(&self) -> anyhow::Result<DocTicket> {
        self.doc
            .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
            .await
    }

    /// The first entry for the node under `prefix` that passes `check`.
    /// Every node writes as its own author, and any of them may have written
    /// the key, so each entry counts on its own signature, not by being the
    /// newest: nobody can hide a valid entry behind a newer one.
    async fn find_valid<T>(
        &self,
        prefix: &[u8],
        node_id: PublicKey,
        check: impl Fn(&[u8]) -> anyhow::Result<T>,
    ) -> anyhow::Result<Option<T>> {
        let stream = self
            .doc
            .get_many(Query::key_exact(prefixed_key(prefix, &node_id)))
            .await?;
        let mut stream = std::pin::pin!(stream);
        while let Some(entry) = stream.next().await.transpose()? {
            // Content still downloading counts once it is here.
            let Ok(bytes) = self.blobs.blobs().get_bytes(entry.content_hash()).await else {
                continue;
            };
            match check(&bytes) {
                Ok(valid) => return Ok(Some(valid)),
                Err(e) => tracing::debug!(%node_id, error = %e, "ignoring invalid registry entry"),
            }
        }
        Ok(None)
    }
}

impl Members for NodeRegistry {
    async fn is_member(&self, node_id: PublicKey) -> anyhow::Result<bool> {
        let bootstrap = self
            .bootstrap
            .lock()
            .expect("bootstrap lock is not poisoned")
            .contains(&node_id);
        if bootstrap && !self.is_removed(node_id).await? {
            return Ok(true);
        }
        self.is_recorded_member(node_id).await
    }
}

impl NodeRegistry {
    /// Whether the registry shows the node as a member: it founded the
    /// cluster, the newest root rotation lists it, or its join token signed
    /// by the current root key is in the registry; and it was not removed.
    /// Unlike [`Members::is_member`], the peer a new node joined through
    /// does not count before the first sync.
    async fn is_recorded_member(&self, node_id: PublicKey) -> anyhow::Result<bool> {
        if self.is_removed(node_id).await? {
            return Ok(false);
        }
        if self.cluster_id.is_founder(node_id) {
            return Ok(true);
        }
        let chain = self.root_chain();
        if chain
            .members()
            .is_some_and(|members| members.contains(node_id.as_bytes()))
        {
            return Ok(true);
        }

        let token = self
            .find_valid(MEMBERS_PREFIX, node_id, |bytes| {
                JoinToken::from_bytes(bytes)?.verify_member(
                    &chain.current,
                    self.cluster_id,
                    node_id,
                )
            })
            .await?;
        if token.is_some() {
            return Ok(true);
        }
        // A node admitted with a delegated token stays a member when that
        // key is revoked later (D4.8).
        let endorsed = self
            .find_valid(MEMBERS_ENDORSED_PREFIX, node_id, |bytes| {
                EndorsedJoinToken::from_bytes(bytes)?.verify_member(
                    std::slice::from_ref(&chain.current),
                    &BTreeSet::new(),
                    self.cluster_id,
                    node_id,
                )
            })
            .await?;
        Ok(endorsed.is_some())
    }
}

/// The node a registry event announces as possibly removed, once the
/// removal's content is here; notes it in `pending` until then.
fn removal_candidate(
    event: anyhow::Result<LiveEvent>,
    pending: &mut HashMap<iroh_blobs::Hash, PublicKey>,
) -> Option<PublicKey> {
    let (entry, ready) = match event.ok()? {
        LiveEvent::InsertLocal { entry } => (entry, true),
        LiveEvent::InsertRemote {
            entry,
            content_status,
            ..
        } => (entry, content_status == ContentStatus::Complete),
        LiveEvent::ContentReady { hash } => return pending.remove(&hash),
        _ => return None,
    };
    let id = entry
        .key()
        .strip_prefix(REMOVED_PREFIX)
        .or_else(|| entry.key().strip_prefix(REMOVED_ENDORSED_PREFIX))?;
    let id: PublicKey = std::str::from_utf8(id).ok()?.parse().ok()?;
    if ready {
        Some(id)
    } else {
        pending.insert(entry.content_hash(), id);
        None
    }
}

/// What a node reports about itself in the registry, in postcard under
/// `<prefix><node id>`.
pub(crate) trait NodeReport: serde::Serialize + serde::de::DeserializeOwned {
    const PREFIX: &'static [u8];
    fn node_id(&self) -> [u8; 32];
}

/// The name a node reports for itself under `names/<id>` (postcard).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct NodeName {
    pub(crate) node_id: [u8; 32],
    pub(crate) name: String,
}

/// The containers a node runs, under `status/<id>` (postcard, D8.5).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct NodeContainers {
    pub(crate) node_id: [u8; 32],
    pub(crate) containers: Vec<ContainerReport>,
}

/// One replica a node runs, or failed to start.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ContainerReport {
    pub(crate) container: types::ContainerPath,
    pub(crate) replica: u32,
    pub(crate) fencing: u64,
    pub(crate) status: types::ContainerStatus,
    pub(crate) message: Option<String>,
    /// Its overlay address (D6).
    pub(crate) address: Option<std::net::Ipv4Addr>,
}

/// The machine's hostname, trimmed, at most 63 bytes (D9.3).
pub(crate) fn hostname() -> Option<String> {
    let text = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    let name = text.trim();
    let mut end = name.len().min(63);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    let name = &name[..end];
    is_plain_name(name).then(|| name.to_owned())
}

/// Whether a text a node reports holds only what hostnames are made of, at
/// most 63 bytes of it. Reports of other nodes end up in tables the CLI
/// prints and reads back, which a line break or a space would garble.
fn is_plain_name(text: &str) -> bool {
    (1..=63).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

/// The docs author of a node: its node key.
fn author_of(node_id: PublicKey) -> AuthorId {
    AuthorId::from(node_id.as_bytes())
}

/// The node a key of the form `<prefix><node id>` is about.
fn node_of_key(prefix: &[u8], key: &[u8]) -> Option<PublicKey> {
    std::str::from_utf8(key.strip_prefix(prefix)?)
        .ok()?
        .parse()
        .ok()
}

fn os_release_key(version: &semver::Version) -> Vec<u8> {
    [OS_RELEASE_PREFIX, version.to_string().as_bytes()].concat()
}

fn prefixed_key(prefix: &[u8], node_id: &PublicKey) -> Vec<u8> {
    let mut key = prefix.to_vec();
    key.extend_from_slice(node_id.to_string().as_bytes());
    key
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::join::JoinClaims;
    use crate::removal::RemovalClaims;
    use crate::signed::tests::root_key;
    use crate::test_support::{TestNode, test_node};
    use iroh_docs::protocol::Docs;
    use ssh_key::PrivateKey;

    pub(crate) fn token(key: &PrivateKey, cluster_id: ClusterId, node_id: PublicKey) -> JoinToken {
        JoinToken::sign(
            key,
            &JoinClaims::new(cluster_id, node_id, Duration::from_secs(60)),
        )
    }

    fn removal(key: &PrivateKey, cluster_id: ClusterId, node_id: PublicKey) -> NodeRemoval {
        NodeRemoval::sign(key, &RemovalClaims::new(cluster_id, node_id))
    }

    fn stranger() -> PublicKey {
        iroh::SecretKey::generate().public()
    }

    /// Writes an entry as another member would: with its own author.
    async fn write_as_other_member(
        registry: &NodeRegistry,
        docs: &Docs,
        key: Vec<u8>,
        value: Vec<u8>,
    ) {
        let other = docs.author_create().await.unwrap();
        registry.doc.set_bytes(other, key, value).await.unwrap();
    }

    #[tokio::test]
    async fn register_then_list_nodes_round_trips() {
        let node = test_node().await;
        node.found(&root_key());
        let registry = node.registry().await;
        let addr: SocketAddr = "127.0.0.1:11204".parse().unwrap();

        registry
            .register(node.id(), vec!["test".to_string()], vec![addr])
            .await
            .unwrap();

        assert_eq!(
            registry.list_nodes().await.unwrap(),
            vec![NodeRegistryEntry {
                node_id: *node.id().as_bytes(),
                capabilities: vec!["test".to_string()],
                addrs: vec![addr],
            }]
        );
    }

    /// A rotation from `old` to `new` listing `members`.
    fn rotate(
        old: &PrivateKey,
        new: &PrivateKey,
        cluster_id: ClusterId,
        sequence: u64,
        members: &[PublicKey],
    ) -> RootRotation {
        let claims = crate::rotation::RootRotationClaims {
            cluster_id,
            sequence,
            new_key: new.public_key().to_openssh().unwrap(),
            members: members.iter().map(|id| *id.as_bytes()).collect(),
            keep: vec![],
        };
        crate::rotation::tests::rotation(old, new, &claims)
    }

    #[tokio::test]
    async fn after_a_rotation_listed_nodes_stay_members_and_old_tokens_do_not_count() {
        let old = root_key();
        let new = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&old);
        let registry = node.registry().await;
        let m = stranger();
        let s = stranger();
        registry
            .admit(m, &token(&old, cluster_id, m))
            .await
            .unwrap();
        registry
            .admit(s, &token(&old, cluster_id, s))
            .await
            .unwrap();
        assert!(registry.is_member(s).await.unwrap());

        let sequence = registry
            .add_rotation(&rotate(&old, &new, cluster_id, 1, &[node.id(), m]))
            .await
            .unwrap();

        assert_eq!(sequence, 1);
        assert_eq!(registry.root_key().key_data(), new.public_key().key_data());
        assert!(registry.is_member(node.id()).await.unwrap());
        assert!(registry.is_member(m).await.unwrap());
        assert!(!registry.is_member(s).await.unwrap());
        // A node that opens the registry again follows the stored rotation.
        let reopened = node.registry().await;
        assert!(!reopened.is_member(s).await.unwrap());
        assert!(reopened.is_member(m).await.unwrap());
    }

    #[tokio::test]
    async fn admit_refuses_a_token_of_the_retired_key() {
        let old = root_key();
        let new = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&old);
        let registry = node.registry().await;
        registry
            .add_rotation(&rotate(&old, &new, cluster_id, 1, &[node.id()]))
            .await
            .unwrap();
        let joining = stranger();

        assert!(
            registry
                .admit(joining, &token(&old, cluster_id, joining))
                .await
                .is_err()
        );
        assert!(!registry.is_member(joining).await.unwrap());
        registry
            .admit(joining, &token(&new, cluster_id, joining))
            .await
            .unwrap();
        assert!(registry.is_member(joining).await.unwrap());
        // A removal signed before the rotation still counts; a new one by
        // the retired key is refused.
        let gone = stranger();
        registry
            .admit(gone, &token(&new, cluster_id, gone))
            .await
            .unwrap();
        let old_removal = removal(&old, cluster_id, gone);
        assert!(registry.verify_removal(&old_removal).is_err());
        assert!(registry.remove(&old_removal).await.unwrap());
        assert!(registry.is_removed(gone).await.unwrap());
    }

    #[tokio::test]
    async fn stored_rotations_are_read_back() {
        let node = test_node().await;
        let original = root_key();
        let cluster_id = node.found(&original);
        let registry = node.registry().await;
        let k2 = root_key();
        let rotated = rotate(&original, &k2, cluster_id, 1, &[]);

        assert_eq!(registry.add_rotation(&rotated).await.unwrap(), 1);

        assert_eq!(registry.rotations().await.unwrap(), vec![rotated]);
    }

    #[tokio::test]
    async fn open_reuses_the_stored_document() {
        let node = test_node().await;
        node.found(&root_key());

        let first = node.registry().await;
        let second = node.registry().await;

        assert_eq!(first.doc.id(), second.doc.id());
    }

    #[tokio::test]
    async fn open_imports_a_received_ticket_and_syncs_once() {
        let key = root_key();
        let existing = test_node().await;
        let cluster_id = existing.found(&key);
        let registry = existing.registry().await;
        registry
            .register(existing.id(), Vec::new(), Vec::new())
            .await
            .unwrap();

        let joining = test_node().await;
        registry
            .admit(joining.id(), &token(&key, cluster_id, joining.id()))
            .await
            .unwrap();
        let ticket = registry.share().await.unwrap().to_string();
        joining
            .db
            .enter_cluster(key.public_key(), cluster_id.as_bytes(), Some(&ticket))
            .unwrap();
        let (imported, first_sync) =
            NodeRegistry::open(&joining.db, &joining.docs, &joining.blobs, &joining.key)
                .await
                .unwrap();
        // Until the first sync, the node from the ticket counts anyway.
        assert!(imported.is_member(existing.id()).await.unwrap());
        assert!(joining.db.registry().id().unwrap().is_none());

        imported
            .finish_first_sync(
                &joining.db,
                first_sync.expect("joining node syncs first"),
                &joining.endpoint,
            )
            .await
            .unwrap();

        assert_eq!(imported.doc.id(), registry.doc.id());
        assert_eq!(
            joining.db.registry().id().unwrap(),
            Some(*registry.doc.id().as_bytes())
        );
        assert!(imported.is_member(existing.id()).await.unwrap());
        assert!(imported.is_member(joining.id()).await.unwrap());
        assert_eq!(imported.list_nodes().await.unwrap().len(), 1);
    }

    /// Lets `node` join the cluster of `registry` as `orchester join` leaves
    /// it: in the cluster, with the ticket `registry` shares.
    pub(crate) async fn join_through(
        node: &TestNode,
        registry: &NodeRegistry,
        key: &PrivateKey,
        cluster_id: ClusterId,
    ) -> (NodeRegistry, FirstSync) {
        let ticket = registry.share().await.unwrap().to_string();
        node.db
            .enter_cluster(key.public_key(), cluster_id.as_bytes(), Some(&ticket))
            .unwrap();
        let (registry, first_sync) =
            NodeRegistry::open(&node.db, &node.docs, &node.blobs, &node.key)
                .await
                .unwrap();
        (registry, first_sync.expect("a joining node syncs first"))
    }

    #[tokio::test]
    async fn content_the_first_sync_could_not_download_is_fetched_from_the_peer_joined_through() {
        let key = root_key();
        let (founder, serving) = crate::test_support::test_node_serving_blobs_later().await;
        let cluster_id = founder.found(&key);
        let founder_registry = founder.registry().await;
        founder_registry
            .register(founder.id(), Vec::new(), Vec::new())
            .await
            .unwrap();
        let joining = test_node().await;
        founder_registry
            .admit(joining.id(), &token(&key, cluster_id, joining.id()))
            .await
            .unwrap();
        let (registry, first_sync) =
            join_through(&joining, &founder_registry, &key, cluster_id).await;
        // The downloads of the sync fail; a moment later the founder
        // serves its content again.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            serving.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        registry
            .finish_first_sync(&joining.db, first_sync, &joining.endpoint)
            .await
            .unwrap();

        let listed: Vec<[u8; 32]> = registry
            .list_nodes()
            .await
            .unwrap()
            .iter()
            .map(|entry| entry.node_id)
            .collect();
        assert_eq!(listed, vec![*founder.id().as_bytes()]);
        assert!(registry.is_member(joining.id()).await.unwrap());
    }

    #[tokio::test]
    async fn the_peer_joined_through_provides_content_while_no_member_is_listed() {
        let key = root_key();
        let founder = test_node().await;
        let cluster_id = founder.found(&key);
        let founder_registry = founder.registry().await;
        let joining = test_node().await;
        founder_registry
            .admit(joining.id(), &token(&key, cluster_id, joining.id()))
            .await
            .unwrap();
        let (registry, _first_sync) =
            join_through(&joining, &founder_registry, &key, cluster_id).await;
        assert!(registry.list_nodes().await.unwrap().is_empty());

        let providers = registry.content_providers(joining.id()).await.unwrap();

        assert_eq!(providers, vec![founder.id()]);
    }

    #[tokio::test]
    async fn fetched_content_wakes_the_registry_watchers() {
        let key = root_key();
        let node = test_node().await;
        node.found(&key);
        let registry = node.registry().await;
        let reports = registry.node_report_events().await.unwrap();
        let mut reports = std::pin::pin!(reports);
        let removals = registry.removal_candidates().await.unwrap();
        let mut removals = std::pin::pin!(removals);

        registry.content_fetched();

        let woke = tokio::time::timeout(Duration::from_secs(5), reports.next()).await;
        assert_eq!(woke, Ok(Some(())));
        // No removal is pending, so none is announced.
        assert!(
            tokio::time::timeout(Duration::from_millis(200), removals.next())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_node_removed_before_its_first_sync_records_its_removal() {
        let key = root_key();
        let founder = test_node().await;
        let cluster_id = founder.found(&key);
        let founder_registry = founder.registry().await;
        let joining = test_node().await;
        founder_registry
            .admit(joining.id(), &token(&key, cluster_id, joining.id()))
            .await
            .unwrap();
        let (registry, _first_sync) =
            join_through(&joining, &founder_registry, &key, cluster_id).await;
        // Its own join token has not arrived yet.
        assert!(!registry.is_member(joining.id()).await.unwrap());

        let recorded = registry
            .remove_any(&AnyRemoval::Root(removal(&key, cluster_id, joining.id())))
            .await
            .unwrap();

        assert!(recorded);
        assert!(registry.is_removed(joining.id()).await.unwrap());
    }

    #[tokio::test]
    async fn first_sync_fails_if_the_peer_is_no_member() {
        let key = root_key();
        // X runs a registry of its own cluster, under the same root key.
        let x = test_node().await;
        x.found(&key);
        let x_registry = x.registry().await;
        x_registry
            .register(x.id(), Vec::new(), Vec::new())
            .await
            .unwrap();

        let joining = test_node().await;
        let cluster_id = ClusterId::founded_by(stranger());
        let (registry, first_sync) = join_through(&joining, &x_registry, &key, cluster_id).await;

        let error = registry
            .finish_first_sync(&joining.db, first_sync, &joining.endpoint)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("is not a member"), "{error}");
        assert_eq!(joining.db.registry().id().unwrap(), None);
    }

    #[tokio::test]
    async fn a_first_sync_that_fails_is_tried_again() {
        let key = root_key();
        let founder = test_node().await;
        let cluster_id = founder.found(&key);
        let founder_registry = founder.registry().await;
        founder_registry
            .register(founder.id(), Vec::new(), Vec::new())
            .await
            .unwrap();
        let joining = test_node().await;
        founder_registry
            .admit(joining.id(), &token(&key, cluster_id, joining.id()))
            .await
            .unwrap();
        let (registry, first_sync) =
            join_through(&joining, &founder_registry, &key, cluster_id).await;

        // Until it syncs again, the founder refuses.
        founder_registry.doc.leave().await.unwrap();
        let later = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            founder_registry.doc.start_sync(Vec::new()).await.unwrap();
        };
        let (synced, ()) = tokio::join!(
            registry.finish_first_sync(&joining.db, first_sync, &joining.endpoint),
            later
        );

        synced.unwrap();
        assert!(registry.is_member(founder.id()).await.unwrap());
    }

    #[tokio::test]
    async fn first_sync_succeeds_through_a_joined_member() {
        let key = root_key();
        let founder = test_node().await;
        let cluster_id = founder.found(&key);
        let founder_registry = founder.registry().await;
        founder_registry
            .register(founder.id(), Vec::new(), Vec::new())
            .await
            .unwrap();

        let member = test_node().await;
        founder_registry
            .admit(member.id(), &token(&key, cluster_id, member.id()))
            .await
            .unwrap();
        let (member_registry, first_sync) =
            join_through(&member, &founder_registry, &key, cluster_id).await;
        member_registry
            .finish_first_sync(&member.db, first_sync, &member.endpoint)
            .await
            .unwrap();

        let joining = test_node().await;
        member_registry
            .admit(joining.id(), &token(&key, cluster_id, joining.id()))
            .await
            .unwrap();
        let (registry, first_sync) =
            join_through(&joining, &member_registry, &key, cluster_id).await;
        assert_eq!(
            first_sync
                .peers
                .iter()
                .map(|peer| peer.id)
                .collect::<Vec<_>>(),
            [member.id()]
        );

        registry
            .finish_first_sync(&joining.db, first_sync, &joining.endpoint)
            .await
            .unwrap();

        assert_eq!(
            joining.db.registry().id().unwrap(),
            Some(*founder_registry.doc.id().as_bytes())
        );
        assert!(registry.is_member(member.id()).await.unwrap());
    }

    #[tokio::test]
    async fn the_founder_and_admitted_nodes_are_members() {
        let key = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&key);
        let registry = node.registry().await;
        let admitted = stranger();

        registry
            .admit(admitted, &token(&key, cluster_id, admitted))
            .await
            .unwrap();

        assert!(registry.is_member(node.id()).await.unwrap());
        assert!(registry.is_member(admitted).await.unwrap());
        assert!(!registry.is_member(stranger()).await.unwrap());
    }

    #[tokio::test]
    async fn admit_needs_a_token_of_the_root_key_for_that_node() {
        let key = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&key);
        let registry = node.registry().await;
        let joining = stranger();

        let foreign_key = token(&root_key(), cluster_id, joining);
        assert!(registry.admit(joining, &foreign_key).await.is_err());
        let other_node = token(&key, cluster_id, stranger());
        assert!(registry.admit(joining, &other_node).await.is_err());

        assert!(!registry.is_member(joining).await.unwrap());
    }

    #[tokio::test]
    async fn entries_written_by_members_do_not_make_a_node_a_member() {
        let key = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&key);
        let registry = node.registry().await;
        let intruder = stranger();

        // A report, garbage, and another node's valid token, each under the
        // intruder's key.
        registry
            .register(intruder, Vec::new(), Vec::new())
            .await
            .unwrap();
        let members_key = prefixed_key(MEMBERS_PREFIX, &intruder);
        write_as_other_member(
            &registry,
            &node.docs,
            members_key.clone(),
            b"garbage".to_vec(),
        )
        .await;
        let borrowed = token(&key, cluster_id, node.id()).to_bytes().unwrap();
        write_as_other_member(&registry, &node.docs, members_key, borrowed).await;

        assert!(!registry.is_member(intruder).await.unwrap());
        assert!(registry.list_nodes().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_removed_node_is_no_member_and_not_listed() {
        let key = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&key);
        let registry = node.registry().await;
        let removed = stranger();
        registry
            .admit(removed, &token(&key, cluster_id, removed))
            .await
            .unwrap();
        registry
            .register(node.id(), Vec::new(), Vec::new())
            .await
            .unwrap();
        registry
            .register(removed, Vec::new(), Vec::new())
            .await
            .unwrap();
        let mut candidates = Box::pin(registry.removal_candidates().await.unwrap());

        assert!(
            registry
                .remove(&removal(&key, cluster_id, removed))
                .await
                .unwrap()
        );

        assert!(!registry.is_member(removed).await.unwrap());
        assert!(registry.is_member(node.id()).await.unwrap());
        let listed: Vec<_> = registry
            .list_nodes()
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.node_id)
            .collect();
        assert_eq!(listed, vec![*node.id().as_bytes()]);
        let announced = tokio::time::timeout(Duration::from_secs(5), candidates.next())
            .await
            .unwrap();
        assert_eq!(announced, Some(removed));
    }

    #[tokio::test]
    async fn a_removal_needs_the_root_key() {
        let key = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&key);
        let registry = node.registry().await;
        let member = stranger();
        registry
            .admit(member, &token(&key, cluster_id, member))
            .await
            .unwrap();

        let forged = removal(&root_key(), cluster_id, member);
        assert!(registry.remove(&forged).await.is_err());
        // Written straight into the document by a member.
        write_as_other_member(
            &registry,
            &node.docs,
            prefixed_key(REMOVED_PREFIX, &member),
            forged.to_bytes().unwrap(),
        )
        .await;

        assert!(registry.is_member(member).await.unwrap());
    }

    #[tokio::test]
    async fn a_removal_cannot_be_undone() {
        let key = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&key);
        let registry = node.registry().await;
        let removed = stranger();
        let joined = token(&key, cluster_id, removed);
        registry.admit(removed, &joined).await.unwrap();
        registry
            .remove(&removal(&key, cluster_id, removed))
            .await
            .unwrap();

        // Newer entries from another member: garbage, and a deletion, whose
        // empty entry hides older entries from "latest per key" queries.
        let removed_key = prefixed_key(REMOVED_PREFIX, &removed);
        write_as_other_member(
            &registry,
            &node.docs,
            removed_key.clone(),
            b"garbage".to_vec(),
        )
        .await;
        let other = node.docs.author_create().await.unwrap();
        registry.doc.del(other, removed_key).await.unwrap();

        assert!(!registry.is_member(removed).await.unwrap());
        assert!(registry.admit(removed, &joined).await.is_err());
    }

    #[tokio::test]
    async fn removing_a_node_that_is_no_member_reports_it() {
        let key = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&key);
        let registry = node.registry().await;

        let unknown = stranger();
        assert!(
            !registry
                .remove(&removal(&key, cluster_id, unknown))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn names_count_only_when_the_node_wrote_its_own() {
        let node = test_node().await;
        node.found(&root_key());
        let registry = node.registry().await;
        registry.report_name(node.id(), "node1").await.unwrap();
        // Another node's own name, and a name it writes about someone else.
        let other = iroh::SecretKey::generate();
        let third = iroh::SecretKey::generate();
        registry
            .report_name_as(&node.docs, &other, other.public(), "node2")
            .await
            .unwrap();
        registry
            .report_name_as(&node.docs, &third, node.id(), "forged")
            .await
            .unwrap();

        let names = registry.names().await.unwrap();

        assert_eq!(
            names,
            BTreeMap::from([
                (node.id(), "node1".to_owned()),
                (other.public(), "node2".to_owned())
            ])
        );
    }

    #[test]
    fn the_hostname_is_short_and_trimmed() {
        if let Some(name) = hostname() {
            assert!(!name.is_empty() && name.len() <= 63 && name.trim() == name);
        }
    }

    #[tokio::test]
    async fn a_report_written_by_another_member_does_not_count() {
        let node = test_node().await;
        node.found(&root_key());
        let registry = node.registry().await;
        let own: SocketAddr = "127.0.0.1:11204".parse().unwrap();
        registry
            .register(node.id(), vec!["own".to_owned()], vec![own])
            .await
            .unwrap();

        // Newer than the node's own report, under the same key.
        let forged = NodeRegistryEntry {
            node_id: *node.id().as_bytes(),
            capabilities: vec!["forged".to_owned()],
            addrs: vec!["10.9.9.9:1".parse().unwrap()],
        };
        write_as_other_member(
            &registry,
            &node.docs,
            prefixed_key(NODES_PREFIX, &node.id()),
            postcard::to_stdvec(&forged).unwrap(),
        )
        .await;

        let listed = registry.list_nodes().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].capabilities, ["own"]);
        assert_eq!(registry.reported_addrs(node.id()).await.unwrap(), [own]);
    }

    /// A node removed right after it joined still has to be told, although
    /// its report did not arrive in full.
    #[tokio::test]
    async fn a_report_without_its_content_has_no_addresses() {
        let node = test_node().await;
        node.found(&root_key());
        let registry = node.registry().await;
        registry
            .doc
            .set_hash(
                author_of(node.id()),
                prefixed_key(NODES_PREFIX, &node.id()),
                iroh_blobs::Hash::new(b"not here"),
                8,
            )
            .await
            .unwrap();

        assert!(registry.reported_addrs(node.id()).await.unwrap().is_empty());
    }

    /// Between its entry and its content, a node must not seem to be gone:
    /// the next one would take its turn.
    #[tokio::test]
    async fn an_os_report_on_its_way_is_missed() {
        let node = test_node().await;
        node.found(&root_key());
        let registry = node.registry().await;
        assert!(registry.all_os_reports().await.unwrap().unwrap().is_empty());
        let report = types::OsReport {
            node_id: *node.id().as_bytes(),
            version: "1.0.0".into(),
            state: types::OsState::Running,
            since: 0,
            tpm: false,
            secure_boot: false,
            encrypted: false,
        };
        registry.report_os(&report).await.unwrap();
        assert_eq!(registry.all_os_reports().await.unwrap().unwrap().len(), 1);

        let key = prefixed_key(OS_PREFIX, &node.id());
        let hash = iroh_blobs::Hash::new(b"not here");
        registry
            .doc
            .set_hash(author_of(node.id()), key, hash, 8)
            .await
            .unwrap();
        assert!(registry.all_os_reports().await.unwrap().is_none());
        assert!(registry.os_reports().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_report_for_another_node_is_not_listed() {
        let key = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&key);
        let registry = node.registry().await;
        let other_member = stranger();
        registry
            .admit(other_member, &token(&key, cluster_id, other_member))
            .await
            .unwrap();

        // This node writes the report, not the member it is about.
        registry
            .register(other_member, Vec::new(), Vec::new())
            .await
            .unwrap();

        assert!(registry.list_nodes().await.unwrap().is_empty());
        assert!(
            registry
                .reported_addrs(other_member)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn an_invalid_report_does_not_hide_the_others() {
        let node = test_node().await;
        node.found(&root_key());
        let registry = node.registry().await;
        registry
            .register(node.id(), Vec::new(), Vec::new())
            .await
            .unwrap();

        let broken = prefixed_key(NODES_PREFIX, &stranger());
        write_as_other_member(&registry, &node.docs, broken, b"\xff".to_vec()).await;

        assert_eq!(registry.list_nodes().await.unwrap().len(), 1);
    }

    const DELEGATED: &str = "right(\"join\");\nright(\"remove-node\");\nall_spaces(true);";

    fn endorsed_token(
        key: &PrivateKey,
        token: &[u8],
        cluster_id: ClusterId,
        node_id: PublicKey,
    ) -> EndorsedJoinToken {
        EndorsedJoinToken::sign(
            key,
            token.to_vec(),
            &JoinClaims::new(cluster_id, node_id, Duration::from_secs(60)),
        )
    }

    /// The revocation ids of a delegated token of `root`.
    fn revocation_ids(root: &PrivateKey, key: &PrivateKey, token: &[u8]) -> BTreeSet<Vec<u8>> {
        state::auth::check_statement_token(
            token,
            &[root.public_key().clone()],
            key.public_key(),
            "join",
            0,
        )
        .unwrap()
        .into_iter()
        .collect()
    }

    #[tokio::test]
    async fn an_endorsed_value_under_the_plain_prefix_is_ignored() {
        let root = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&root);
        let registry = node.registry().await;
        let (key, token) = crate::signed::tests::delegated(&root, DELEGATED);
        let joining = stranger();

        let endorsed = endorsed_token(&key, &token, cluster_id, joining);
        write_as_other_member(
            &registry,
            &node.docs,
            prefixed_key(MEMBERS_PREFIX, &joining),
            endorsed.to_bytes().unwrap(),
        )
        .await;

        assert!(!registry.is_member(joining).await.unwrap());
    }

    #[tokio::test]
    async fn a_node_admitted_with_a_delegated_token_is_a_member() {
        let root = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&root);
        let registry = node.registry().await;
        let (key, token) = crate::signed::tests::delegated(&root, DELEGATED);
        let joining = stranger();

        registry
            .admit_endorsed(joining, &endorsed_token(&key, &token, cluster_id, joining))
            .await
            .unwrap();
        assert!(registry.is_member(joining).await.unwrap());

        // Revoking the key later keeps the node a member.
        registry.set_revoked(revocation_ids(&root, &key, &token));
        assert!(registry.is_member(joining).await.unwrap());

        // A token without the right admits nobody.
        let (other, weak) =
            crate::signed::tests::delegated(&root, "right(\"deploy\");\nall_spaces(true);");
        let refused = stranger();
        assert!(
            registry
                .admit_endorsed(refused, &endorsed_token(&other, &weak, cluster_id, refused))
                .await
                .is_err()
        );
        assert!(!registry.is_member(refused).await.unwrap());
    }

    #[tokio::test]
    async fn an_endorsed_removal_survives_the_revocation_of_its_key() {
        let root = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&root);
        let registry = node.registry().await;
        let (key, delegation) = crate::signed::tests::delegated(&root, DELEGATED);
        let x = stranger();
        registry
            .admit(x, &token(&root, cluster_id, x))
            .await
            .unwrap();

        let removal = AnyRemoval::Endorsed(EndorsedRemoval::sign(
            &key,
            delegation.clone(),
            &crate::removal::RemovalClaimsV2::new(cluster_id, x),
        ));
        assert_eq!(registry.verify_new_removal(&removal).unwrap(), x);
        assert!(registry.remove_any(&removal).await.unwrap());
        assert!(!registry.is_member(x).await.unwrap());

        registry.set_revoked(revocation_ids(&root, &key, &delegation));
        assert!(registry.verify_new_removal(&removal).is_err());
        assert!(registry.is_removed(x).await.unwrap());
        assert!(!registry.is_member(x).await.unwrap());
    }

    #[tokio::test]
    async fn admit_refuses_an_endorsed_token_of_a_revoked_key() {
        let root = root_key();
        let node = test_node().await;
        let cluster_id = node.found(&root);
        let registry = node.registry().await;
        let (key, token) = crate::signed::tests::delegated(&root, DELEGATED);
        let joining = stranger();

        registry.set_revoked(revocation_ids(&root, &key, &token));
        let error = registry
            .admit_endorsed(joining, &endorsed_token(&key, &token, cluster_id, joining))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("revoked"), "{error:#}");
        assert!(!registry.is_member(joining).await.unwrap());
    }
}
