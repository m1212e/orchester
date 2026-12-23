//! The cluster state: every node folds the signed operations in the state
//! document into the same snapshot (orchester.md §7, Part III "Where state
//! lives").
//!
//! The state document is an iroh-docs document of its own that holds only
//! `ops/<hex hash>` entries. The founder creates it and names it in the
//! registry under `state-doc`; every other node opens it from there.

use anyhow::Context;
use db::Db;
use iroh::{EndpointAddr, PublicKey};
#[cfg(test)]
use iroh_docs::DocTicket;
use iroh_docs::api::protocol::{AddrInfoOptions, ShareMode};
use iroh_docs::api::{Doc, DocsApi};
use iroh_docs::engine::LiveEvent;
use iroh_docs::store::Query;
use iroh_docs::{AuthorId, NamespaceId};
use n0_future::StreamExt;
use state::{Authority, OpHash, Outcome, SignedOperation, Snapshot};
use std::collections::btree_map::Entry as MapEntry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch};

use crate::gossip::messages::OpsMessage;
use crate::gossip::{Delivered, Topic, Topics};
use crate::node_registry::{LiveEvents, NodeRegistry};

const OPS_PREFIX: &[u8] = b"ops/";
const MAX_OPERATION_BYTES: u64 = 1024 * 1024;

/// This node's view of the cluster state: the operations it holds and the
/// snapshot folded from them, published on a watch channel.
#[derive(Debug, Clone)]
pub(crate) struct ClusterState {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    registry: NodeRegistry,
    /// The state document, once this node has it.
    doc: OnceLock<Doc>,
    /// Whether [`ClusterState::open`] ended.
    opened: watch::Sender<bool>,
    snapshot: watch::Sender<Arc<Snapshot>>,
    ops: Mutex<BTreeMap<OpHash, SignedOperation>>,
    /// The operations this node wrote, the only entries it can delete.
    mine: Mutex<BTreeSet<OpHash>>,
    /// Reading the document and submitting take turns, so a read that
    /// started before a submit cannot hide the submitted operation.
    turn: tokio::sync::Mutex<()>,
    /// Invalid and conflicting operations already logged.
    reported: Mutex<HashSet<OpHash>>,
    /// Where new operations are announced (D2.4), once set.
    topics: OnceLock<Topics>,
    /// When this node last synced because of an announcement, per hash.
    fetched: Mutex<HashMap<OpHash, Instant>>,
}

/// How often one announced hash may start a sync.
const FETCH_INTERVAL: Duration = Duration::from_secs(60);

impl ClusterState {
    /// An empty state, until [`ClusterState::open`] finds the document.
    pub(crate) fn new(registry: &NodeRegistry) -> Self {
        let (snapshot, _) = watch::channel(Arc::new(Snapshot::default()));
        Self {
            inner: Arc::new(Inner {
                registry: registry.clone(),
                doc: OnceLock::new(),
                opened: watch::channel(false).0,
                snapshot,
                ops: Mutex::new(BTreeMap::new()),
                mine: Mutex::new(BTreeSet::new()),
                turn: tokio::sync::Mutex::new(()),
                reported: Mutex::new(HashSet::new()),
                topics: OnceLock::new(),
                fetched: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Reads every `ops/` entry, folds, publishes, and keeps folding as
    /// entries arrive. The daemon itself builds the state before the control
    /// socket and opens it after the first sync.
    #[cfg(test)]
    pub(crate) async fn start(
        db: &Db,
        registry: &NodeRegistry,
        docs: &DocsApi,
    ) -> anyhow::Result<Self> {
        let state = Self::new(registry);
        state.open(db, docs).await?;
        Ok(state)
    }

    /// Announces the operations this node writes on `orchester/ops`, and
    /// fetches announced operations it does not have from their announcer
    /// (D2.4): iroh-docs syncs live already, but a node that missed a live
    /// update would otherwise wait for the next reconnect.
    pub(crate) fn announce_on(&self, topics: Topics) {
        let announcements = topics.subscribe(Topic::Ops);
        if self.inner.topics.set(topics).is_err() {
            tracing::warn!("announcements were set up twice; keeping the first");
            return;
        }
        tokio::spawn(self.clone().fetch_announced(announcements));
    }

    async fn fetch_announced(self, mut announcements: broadcast::Receiver<Delivered>) {
        loop {
            let (sender, payload) = match announcements.recv().await {
                Ok(message) => message,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            };
            let hash = match OpsMessage::from_bytes(&payload) {
                Ok(OpsMessage::Announce { hash }) => OpHash(hash),
                Err(e) => {
                    tracing::debug!(%sender, error = %e, "ignoring an unknown ops message");
                    continue;
                }
            };
            if !self.should_fetch(hash) {
                continue;
            }
            let Some(doc) = self.inner.doc.get() else {
                continue;
            };
            tracing::debug!(%hash, %sender, "fetching an announced operation");
            if let Err(e) = doc.start_sync(vec![EndpointAddr::new(sender)]).await {
                tracing::debug!(%sender, error = %e, "could not sync with the announcer");
            }
        }
    }

    /// Whether an announced operation is missing here and was not fetched
    /// in the last minute; records the fetch.
    fn should_fetch(&self, hash: OpHash) -> bool {
        if self
            .inner
            .ops
            .lock()
            .expect("ops lock is not poisoned")
            .contains_key(&hash)
        {
            return false;
        }
        let now = Instant::now();
        let mut fetched = self
            .inner
            .fetched
            .lock()
            .expect("fetched lock is not poisoned");
        fetched.retain(|_, at| now.duration_since(*at) < FETCH_INTERVAL);
        if fetched.contains_key(&hash) {
            return false;
        }
        fetched.insert(hash, now);
        true
    }

    /// Opens the state document: the one this node opened before, the one
    /// the founder named in the registry, or, on the founder, a new one. A
    /// node that finds none yet keeps the empty snapshot and opens the
    /// document as soon as the founder's entry arrives.
    pub(crate) async fn open(&self, db: &Db, docs: &DocsApi) -> anyhow::Result<()> {
        self.find_document(db, docs).await?;
        self.inner.opened.send_replace(true);
        Ok(())
    }

    /// Waits until a starting node folded what it holds, at most
    /// `patience`: the daemon answers requests before that.
    pub(crate) async fn wait_opened(&self, patience: Duration) {
        let mut opened = self.inner.opened.subscribe();
        let _ = tokio::time::timeout(patience, opened.wait_for(|opened| *opened)).await;
    }

    async fn find_document(&self, db: &Db, docs: &DocsApi) -> anyhow::Result<()> {
        let registry = &self.inner.registry;
        let store = db.registry();
        let named = registry.state_ticket().await?;

        let (doc, peers) = if let Some(id) = store.state_id()? {
            let doc = docs
                .open(NamespaceId::from(id))
                .await?
                .context("the state document is missing")?;
            (doc, named.map(|ticket| ticket.nodes).unwrap_or_default())
        } else if let Some(ticket) = named {
            let doc = docs.import_namespace(ticket.capability).await?;
            store.set_state_id(doc.id().as_bytes())?;
            (doc, ticket.nodes)
        } else if registry.is_founder()? {
            let doc = docs.create().await?;
            store.set_state_id(doc.id().as_bytes())?;
            (doc, Vec::new())
        } else {
            tracing::info!("the cluster has no state document yet; waiting for the founder's");
            tokio::spawn(self.clone().wait_for_document(docs.clone()));
            return Ok(());
        };

        if registry.is_founder()? && registry.state_ticket().await?.is_none() {
            let ticket = doc
                .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
                .await?;
            registry.set_state_ticket(&ticket).await?;
        }
        self.attach(doc, peers).await
    }

    /// Waits for the founder's `state-doc` entry, then opens the document.
    /// Its id is stored on the next start, which finds the entry.
    async fn wait_for_document(self, docs: DocsApi) {
        let opened = async {
            let mut events: LiveEvents = self.inner.registry.subscribe().await?;
            // The entry's content may also come from the content fetcher.
            let fetched = self.inner.registry.fetched_events();
            let mut fetched = std::pin::pin!(fetched);
            loop {
                if let Some(ticket) = self.inner.registry.state_ticket().await? {
                    let doc = docs.import_namespace(ticket.capability).await?;
                    return self.attach(doc, ticket.nodes).await;
                }
                tokio::select! {
                    event = events.next() => match event {
                        Some(event) => {
                            event?;
                        }
                        None => anyhow::bail!("the registry stopped"),
                    },
                    event = fetched.next() => if event.is_none() {
                        anyhow::bail!("the registry stopped");
                    }
                }
            }
        };
        match opened.await {
            Ok(()) => tracing::info!("opened the cluster's state document"),
            Err(e) => tracing::error!(error = %e, "could not open the cluster's state document"),
        }
    }

    /// Starts using `doc`: reads it, keeps reading it as entries arrive, and
    /// syncs it with the other members.
    async fn attach(&self, doc: Doc, mut peers: Vec<EndpointAddr>) -> anyhow::Result<()> {
        let events = doc.subscribe().await?;
        if self.inner.doc.set(doc.clone()).is_err() {
            anyhow::bail!("the state document is already open");
        }
        self.reread().await?;
        tokio::spawn(self.clone().follow(Box::pin(events)));

        let own_id = self.inner.registry.own_id()?;
        peers.retain(|peer| peer.id != own_id);
        for peer in self.inner.registry.peers(own_id).await? {
            if !peers.iter().any(|known| known.id == peer.id) {
                peers.push(peer);
            }
        }
        // Even without peers, so the others can sync with this node.
        doc.start_sync(peers).await?;
        Ok(())
    }

    /// Fetches from `providers` the content of the operations a sync left
    /// out of the state document, and folds them; returns how many it
    /// fetched.
    pub(crate) async fn fetch_missing(
        &self,
        downloader: &iroh_blobs::api::downloader::Downloader,
        providers: Vec<PublicKey>,
    ) -> anyhow::Result<usize> {
        let Some(doc) = self.inner.doc.get() else {
            return Ok(0);
        };
        let fetched =
            crate::content::fetch_missing(doc, self.inner.registry.blobs(), downloader, providers)
                .await?;
        if fetched > 0 {
            self.reread().await?;
        }
        Ok(fetched)
    }

    /// Reads the document again whenever an entry or its content arrives.
    async fn follow(self, mut events: LiveEvents) {
        while let Some(event) = events.next().await {
            let changed = matches!(
                event,
                Ok(LiveEvent::InsertLocal { .. }
                    | LiveEvent::InsertRemote { .. }
                    | LiveEvent::ContentReady { .. }
                    | LiveEvent::PendingContentReady)
            );
            if changed && let Err(e) = self.reread().await {
                tracing::warn!(error = %e, "could not read the state document");
            }
        }
    }

    /// Reads every `ops/` entry of every author and folds them.
    async fn reread(&self) -> anyhow::Result<()> {
        let Some(doc) = self.inner.doc.get() else {
            return Ok(());
        };
        let _turn = self.inner.turn.lock().await;
        let stream = doc.get_many(Query::key_prefix(OPS_PREFIX)).await?;
        let mut stream = std::pin::pin!(stream);
        let mut ops = BTreeMap::new();
        let mut mine = BTreeSet::new();
        let own = self.author()?;
        while let Some(entry) = stream.next().await.transpose()? {
            let Some(key) = hash_of_key(entry.key()) else {
                tracing::debug!("ignoring an entry that names no operation");
                continue;
            };
            if entry.content_len() > MAX_OPERATION_BYTES {
                tracing::warn!(%key, "ignoring an operation larger than 1 MiB");
                continue;
            }
            // Content synced from another node may still be downloading;
            // it counts once it is here.
            let Ok(bytes) = self
                .inner
                .registry
                .blobs()
                .blobs()
                .get_bytes(entry.content_hash())
                .await
            else {
                continue;
            };
            let Ok(operation) = SignedOperation::from_bytes(&bytes) else {
                tracing::debug!(%key, "ignoring an entry that is not an operation");
                continue;
            };
            if entry.author() == own {
                mine.insert(key);
            }
            keep(&mut ops, key, operation);
        }
        *self.inner.ops.lock().expect("ops lock is not poisoned") = ops;
        *self.inner.mine.lock().expect("mine lock is not poisoned") = mine;
        self.fold();
        self.prune(doc).await
    }

    /// Deletes this node's entries of the operations retention no longer
    /// keeps. Other members delete theirs by the same rule; entries of
    /// removed nodes stay, but never count.
    async fn prune(&self, doc: &Doc) -> anyhow::Result<()> {
        let dropped: Vec<OpHash> = {
            let ops = self.inner.ops.lock().expect("ops lock is not poisoned");
            let retained = state::retained(&ops, &self.authority());
            let mine = self.inner.mine.lock().expect("mine lock is not poisoned");
            mine.iter()
                .filter(|hash| !retained.contains(hash))
                .copied()
                .collect()
        };
        if dropped.is_empty() {
            return Ok(());
        }
        let author = self.author()?;
        for hash in &dropped {
            doc.del(author, key_of(*hash)).await?;
            self.inner
                .mine
                .lock()
                .expect("mine lock is not poisoned")
                .remove(hash);
        }
        tracing::info!(
            pruned = dropped.len(),
            "deleted operations the state document no longer keeps"
        );
        Ok(())
    }

    /// Verifies the signature (not the authorization) and that a delegation
    /// token has not expired at this node's clock, writes
    /// `ops/<hex hash>` as this node's author, and returns the hash.
    pub(crate) async fn submit(&self, operation: &SignedOperation) -> anyhow::Result<OpHash> {
        operation
            .verify()
            .map_err(|e| anyhow::anyhow!("The operation is not validly signed: {e:#}"))?;
        // Expiry at the door (§7): the fold judges a token by the clock its
        // signer set, so a backdated operation is refused here.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if state::auth::token_expired_at(operation, &self.authority(), now_ms) {
            anyhow::bail!("The delegation token has expired");
        }
        let bytes = operation.to_bytes();
        if bytes.len() as u64 > MAX_OPERATION_BYTES {
            anyhow::bail!("The operation is larger than 1 MiB");
        }
        let doc = self.inner.doc.get().context(
            "This node has not received the cluster's state document yet. Try again in a moment.",
        )?;
        let hash = operation.hash();

        let _turn = self.inner.turn.lock().await;
        doc.set_bytes(self.author()?, key_of(hash), bytes).await?;
        keep(
            &mut self.inner.ops.lock().expect("ops lock is not poisoned"),
            hash,
            operation.clone(),
        );
        self.inner
            .mine
            .lock()
            .expect("mine lock is not poisoned")
            .insert(hash);
        self.fold();
        self.prune(doc).await?;
        drop(_turn);
        if let Some(topics) = self.inner.topics.get() {
            let announce = OpsMessage::Announce { hash: hash.0 };
            if let Err(e) = topics.broadcast(Topic::Ops, announce.to_bytes()).await {
                tracing::debug!(%hash, error = %e, "could not announce the operation");
            }
        }
        Ok(hash)
    }

    pub(crate) fn snapshot(&self) -> Arc<Snapshot> {
        self.inner.snapshot.borrow().clone()
    }

    /// The operations signed with the token of the delegated key `name` that
    /// are applied now: what a revocation keeps (D4.4).
    pub(crate) fn kept_operations(&self, name: &str) -> anyhow::Result<Vec<OpHash>> {
        let snapshot = self.snapshot();
        let key = snapshot
            .keys
            .get(name)
            .with_context(|| format!("No key named {name}"))?;
        let ops = self.inner.ops.lock().expect("ops lock is not poisoned");
        Ok(ops
            .iter()
            .filter(|(hash, _)| snapshot.outcomes.get(hash) == Some(&Outcome::Applied))
            .filter(|(_, op)| {
                !op.token.is_empty()
                    && state::auth::revocation_ids(&op.token, &self.authority())
                        .contains(&key.revocation_id)
            })
            .map(|(hash, _)| *hash)
            .collect())
    }

    /// For what acts on cluster state (owners, the reconciler, DNS, power).
    #[allow(dead_code)]
    pub(crate) fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.inner.snapshot.subscribe()
    }

    /// Whether the current root key itself signed the operation `hash`.
    pub(crate) fn signed_by_current_root(&self, hash: &OpHash) -> bool {
        let root = self.inner.registry.root_key();
        let ops = self.inner.ops.lock().expect("ops lock is not poisoned");
        ops.get(hash).is_some_and(|op| {
            op.signer()
                .is_ok_and(|signer| signer.key_data() == root.key_data())
        })
    }

    /// The applied operations the current root key signed, or a delegated
    /// key with a token the current root key minted: what a root rotation
    /// keeps (D4.7), so nothing that runs stops with the rotation.
    pub(crate) fn root_signed_operations(&self) -> Vec<OpHash> {
        let snapshot = self.snapshot();
        let authority = self.authority();
        let ops = self.inner.ops.lock().expect("ops lock is not poisoned");
        ops.iter()
            .filter(|(hash, _)| snapshot.outcomes.get(hash) == Some(&Outcome::Applied))
            .filter(|(_, op)| {
                if op.token.is_empty() {
                    op.signer()
                        .is_ok_and(|signer| signer.key_data() == authority.root_key.key_data())
                } else {
                    state::auth::minted_by_current_root(&op.token, &authority)
                }
            })
            .map(|(hash, _)| *hash)
            .collect()
    }

    /// What the fold trusts: the registry's current root key and the
    /// retired ones with their keep lists (D4.6).
    fn authority(&self) -> Authority {
        let chain = self.inner.registry.root_chain();
        Authority {
            root_key: chain.current,
            retired: chain
                .retired
                .into_iter()
                .map(|(key, keep, _)| (key, keep))
                .collect(),
        }
    }

    /// Folds again, after the root key changed.
    pub(crate) fn refold(&self) {
        self.fold();
    }

    fn author(&self) -> anyhow::Result<AuthorId> {
        Ok(author_of(self.inner.registry.own_id()?))
    }

    /// Folds the operations held and publishes the snapshot.
    fn fold(&self) {
        let snapshot = {
            let ops = self.inner.ops.lock().expect("ops lock is not poisoned");
            state::fold(&ops, &self.authority())
        };
        self.report(&snapshot);
        // New delegated joins and removals are refused once their token is
        // revoked (D4.8).
        self.inner
            .registry
            .set_revoked(snapshot.revoked_ids.clone());
        self.inner.snapshot.send_replace(Arc::new(snapshot));
    }

    /// Logs each new invalid or conflicting operation once.
    fn report(&self, snapshot: &Snapshot) {
        let mut reported = self
            .inner
            .reported
            .lock()
            .expect("reported lock is not poisoned");
        for (hash, outcome) in &snapshot.outcomes {
            match outcome {
                Outcome::Applied => {}
                Outcome::Invalid { reason } => {
                    if reported.insert(*hash) {
                        tracing::warn!(%hash, %reason, "invalid operation");
                    }
                }
                Outcome::Conflict { current } => {
                    if reported.insert(*hash) {
                        let current = current.map(|c| c.to_string()).unwrap_or_default();
                        tracing::info!(%hash, %current, "conflicting operation");
                    }
                }
            }
        }
    }

    /// The state document, once this node has it.
    pub(crate) fn doc(&self) -> Option<&Doc> {
        self.inner.doc.get()
    }
}

/// Keeps one operation per key: two entries under the same key from
/// different authors are the same bytes, or one of them is wrong, so the one
/// whose bytes hash to the key wins.
fn keep(ops: &mut BTreeMap<OpHash, SignedOperation>, key: OpHash, operation: SignedOperation) {
    match ops.entry(key) {
        MapEntry::Vacant(vacant) => {
            vacant.insert(operation);
        }
        MapEntry::Occupied(mut occupied) => {
            if occupied.get().hash() != key && operation.hash() == key {
                occupied.insert(operation);
            }
        }
    }
}

fn key_of(hash: OpHash) -> Vec<u8> {
    let mut key = OPS_PREFIX.to_vec();
    key.extend_from_slice(hash.to_string().as_bytes());
    key
}

fn hash_of_key(key: &[u8]) -> Option<OpHash> {
    std::str::from_utf8(key.strip_prefix(OPS_PREFIX)?)
        .ok()?
        .parse()
        .ok()
}

/// The docs author of a node: its node key.
fn author_of(node_id: PublicKey) -> AuthorId {
    AuthorId::from(node_id.as_bytes())
}

/// The ticket a node shares for the state document.
#[cfg(test)]
async fn ticket_of(doc: &Doc) -> DocTicket {
    doc.share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
        .await
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster_id::ClusterId;
    use crate::join::{JoinClaims, JoinToken};
    use crate::signed::tests::root_key;
    use crate::test_support::{TestNode, test_node, test_node_with_lookup};
    use ssh_key::PrivateKey;
    use state::{Hlc, Operation, sign_with};
    use std::time::Duration;
    use types::{Container, ContainerSpec};

    fn deploy(name: &str, seq: u64) -> Operation {
        Operation::Deploy {
            root: name.parse().unwrap(),
            containers: vec![Container {
                space: name.parse().unwrap(),
                name: "web".to_owned(),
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
            }],
            seq,
        }
    }

    fn signed(key: &PrivateKey, operation: &Operation) -> SignedOperation {
        sign_with(key, operation, vec![], Hlc::now(None))
    }

    /// A founder with its registry and state, reachable by other test nodes.
    async fn founder(key: &PrivateKey) -> (TestNode, ClusterId, NodeRegistry, ClusterState) {
        let node = test_node().await;
        let cluster_id = node.found(key);
        let registry = node.registry().await;
        registry
            .register(
                node.id(),
                Vec::new(),
                node.endpoint.addr().ip_addrs().copied().collect(),
            )
            .await
            .unwrap();
        let state = ClusterState::start(&node.db, &registry, &node.docs)
            .await
            .unwrap();
        (node, cluster_id, registry, state)
    }

    /// Lets a new node join through `through`, as `orchester join` and the
    /// first daemon start do.
    async fn join(
        through: &NodeRegistry,
        key: &PrivateKey,
        cluster_id: ClusterId,
    ) -> (TestNode, NodeRegistry) {
        let node = test_node().await;
        let token = JoinToken::sign(
            key,
            &JoinClaims::new(cluster_id, node.id(), Duration::from_secs(60)),
        );
        through.admit(node.id(), &token).await.unwrap();
        let ticket = through.share().await.unwrap().to_string();
        node.db
            .enter_cluster(key.public_key(), cluster_id.as_bytes(), Some(&ticket))
            .unwrap();
        let (registry, first_sync) =
            NodeRegistry::open(&node.db, &node.docs, &node.blobs, &node.key)
                .await
                .unwrap();
        registry
            .finish_first_sync(&node.db, first_sync.unwrap(), &node.endpoint)
            .await
            .unwrap();
        (node, registry)
    }

    /// Polls `check` for up to 10 s.
    async fn eventually(mut check: impl FnMut() -> bool) -> bool {
        for _ in 0..100 {
            if check() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        check()
    }

    #[tokio::test]
    async fn an_announced_operation_is_fetched_from_the_announcer() {
        let key = root_key();
        let a_lookup = iroh::address_lookup::MemoryLookup::new();
        let b_lookup = iroh::address_lookup::MemoryLookup::new();
        let a = test_node_with_lookup(Some(a_lookup.clone())).await;
        let b = test_node_with_lookup(Some(b_lookup.clone())).await;
        a_lookup.add_endpoint_info(b.endpoint.addr());
        b_lookup.add_endpoint_info(a.endpoint.addr());

        // A founds the cluster and its state document; B knows A as the
        // founder, holds the document, but syncs it with nobody.
        let cluster_id = a.found(&key);
        let a_registry = a.registry().await;
        let a_state = ClusterState::start(&a.db, &a_registry, &a.docs)
            .await
            .unwrap();
        b.db.enter_cluster(key.public_key(), cluster_id.as_bytes(), None)
            .unwrap();
        let b_registry = b.registry().await;
        let b_state = ClusterState::new(&b_registry);
        let ticket = ticket_of(a_state.doc().unwrap()).await;
        let b_doc = b.docs.import_namespace(ticket.capability).await.unwrap();
        b_state.attach(b_doc, Vec::new()).await.unwrap();

        // Gossip between them: B lists A, so it joins A on every topic.
        b_registry
            .register_as(&b.docs, &a.key, Vec::new())
            .await
            .unwrap();
        let a_topics = Topics::join(&a.gossip, cluster_id, a.key.clone(), a_registry.clone())
            .await
            .unwrap();
        let b_topics = Topics::join(&b.gossip, cluster_id, b.key.clone(), b_registry)
            .await
            .unwrap();
        a_state.announce_on(a_topics.clone());
        b_state.announce_on(b_topics.clone());
        // Wait until the ops topic carries messages from A to B.
        let mut probe = b_topics.subscribe(Topic::Ops);
        let connected = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                a_topics
                    .broadcast(Topic::Ops, b"probe".to_vec())
                    .await
                    .unwrap();
                if tokio::time::timeout(Duration::from_millis(200), probe.recv())
                    .await
                    .is_ok()
                {
                    return;
                }
            }
        })
        .await;
        assert!(connected.is_ok(), "the ops topic never connected A and B");

        let hash = a_state
            .submit(&signed(&key, &deploy("my-app", 1)))
            .await
            .unwrap();

        assert!(
            eventually(|| b_state.snapshot().outcomes.get(&hash) == Some(&Outcome::Applied)).await,
            "B never fetched the announced operation"
        );
    }

    #[tokio::test]
    async fn an_operation_a_sync_left_without_content_is_fetched_and_folded() {
        let key = root_key();
        let provider = test_node().await;
        let lookup = iroh::address_lookup::MemoryLookup::new();
        lookup.add_endpoint_info(provider.endpoint.addr());
        let node = test_node_with_lookup(Some(lookup)).await;
        let cluster_id = ClusterId::founded_by(provider.id());
        node.db
            .enter_cluster(key.public_key(), cluster_id.as_bytes(), None)
            .unwrap();
        let registry = node.registry().await;
        let state = ClusterState::new(&registry);
        let doc = node.docs.create().await.unwrap();
        state.attach(doc.clone(), Vec::new()).await.unwrap();
        // The provider holds an operation; this node only its entry, as a
        // sync whose download failed leaves it.
        let operation = signed(&key, &deploy("my-app", 1));
        let bytes = operation.to_bytes();
        let tag = provider.blobs.add_bytes(bytes.clone()).await.unwrap();
        let author = node.docs.author_default().await.unwrap();
        doc.set_hash(
            author,
            key_of(operation.hash()),
            tag.hash,
            bytes.len() as u64,
        )
        .await
        .unwrap();
        let app = "my-app".parse().unwrap();
        assert!(!state.snapshot().deployments.contains_key(&app));

        let downloader = crate::content::downloader(registry.blobs(), &node.endpoint);
        let fetched = state
            .fetch_missing(&downloader, vec![provider.id()])
            .await
            .unwrap();

        assert_eq!(fetched, 1);
        assert!(state.snapshot().deployments.contains_key(&app));
    }

    #[tokio::test]
    async fn requests_wait_until_a_starting_node_opened_its_state() {
        let key = root_key();
        let node = test_node().await;
        node.found(&key);
        let state = ClusterState::new(&node.registry().await);
        let submit = {
            let state = state.clone();
            let operation = signed(&key, &deploy("my-app", 1));
            tokio::spawn(async move {
                state.wait_opened(Duration::from_secs(30)).await;
                state.submit(&operation).await
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!submit.is_finished());

        state.open(&node.db, &node.docs).await.unwrap();
        submit.await.unwrap().unwrap();
        assert!(
            state
                .snapshot()
                .deployments
                .contains_key(&"my-app".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn a_submitted_operation_is_folded_into_the_snapshot() {
        let key = root_key();
        let (_node, _, _, state) = founder(&key).await;
        let operation = signed(&key, &deploy("my-app", 1));

        let hash = state.submit(&operation).await.unwrap();

        assert_eq!(hash, operation.hash());
        let snapshot = state.snapshot();
        assert!(
            snapshot
                .deployments
                .contains_key(&"my-app".parse().unwrap())
        );
        assert_eq!(snapshot.outcomes[&hash], Outcome::Applied);
    }

    #[tokio::test]
    async fn an_operation_synced_from_another_node_is_folded() {
        let key = root_key();
        let (_founder, cluster_id, registry, state) = founder(&key).await;
        let (member, member_registry) = join(&registry, &key, cluster_id).await;
        let member_state = ClusterState::start(&member.db, &member_registry, &member.docs)
            .await
            .unwrap();

        let hash = state
            .submit(&signed(&key, &deploy("my-app", 1)))
            .await
            .unwrap();

        assert!(
            eventually(|| member_state.snapshot().outcomes.get(&hash) == Some(&Outcome::Applied))
                .await,
            "the member never folded the operation"
        );
        assert!(
            member_state
                .snapshot()
                .deployments
                .contains_key(&"my-app".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn an_entry_stored_under_the_wrong_hash_is_ignored() {
        let key = root_key();
        let (node, _, _registry, state) = founder(&key).await;
        let operation = signed(&key, &deploy("my-app", 1));
        let other = OpHash([7; 32]);

        state
            .doc()
            .unwrap()
            .set_bytes(author_of(node.id()), key_of(other), operation.to_bytes())
            .await
            .unwrap();

        assert!(
            eventually(|| state.snapshot().outcomes.contains_key(&other)).await,
            "the entry was never read"
        );
        let snapshot = state.snapshot();
        assert!(matches!(snapshot.outcomes[&other], Outcome::Invalid { .. }));
        assert!(snapshot.deployments.is_empty());
    }

    #[tokio::test]
    async fn submit_refuses_a_bad_signature() {
        let key = root_key();
        let (_node, _, _, state) = founder(&key).await;
        let mut operation = signed(&key, &deploy("my-app", 1));
        operation.payload = postcard::to_stdvec(&deploy("other", 1)).unwrap();

        let error = state.submit(&operation).await.unwrap_err();

        assert!(error.to_string().contains("not validly signed"), "{error}");
        let stream = state
            .doc()
            .unwrap()
            .get_many(Query::key_prefix(OPS_PREFIX))
            .await
            .unwrap();
        assert_eq!(std::pin::pin!(stream).count().await, 0);
        assert!(state.snapshot().outcomes.is_empty());
    }

    #[tokio::test]
    async fn the_state_document_is_the_one_the_founder_named() {
        let key = root_key();
        let (founder_node, cluster_id, registry, state) = founder(&key).await;
        let (member, member_registry) = join(&registry, &key, cluster_id).await;

        // The member names a document of its own.
        let own = member.docs.create().await.unwrap();
        member_registry
            .set_state_ticket(&ticket_of(&own).await)
            .await
            .unwrap();
        let member_state = ClusterState::start(&member.db, &member_registry, &member.docs)
            .await
            .unwrap();

        let founders = state.doc().unwrap().id();
        assert_eq!(member_state.doc().unwrap().id(), founders);
        assert_eq!(
            member_registry
                .state_ticket()
                .await
                .unwrap()
                .unwrap()
                .capability
                .id(),
            founders
        );
        // The founder keeps its own document after a restart, too.
        let again = ClusterState::start(&founder_node.db, &registry, &founder_node.docs)
            .await
            .unwrap();
        assert_eq!(again.doc().unwrap().id(), founders);
    }

    #[tokio::test]
    async fn a_node_deletes_its_own_pruned_entries() {
        let key = root_key();
        let (node, _, _registry, state) = founder(&key).await;
        let mut hashes = Vec::new();
        for seq in 1..=7 {
            let mut operation = deploy("my-app", seq);
            if let Operation::Deploy { containers, .. } = &mut operation {
                containers[0].spec.image = format!("nginx:{seq}");
            }
            hashes.push(state.submit(&signed(&key, &operation)).await.unwrap());
        }
        let doc = state.doc().unwrap().clone();
        let author = author_of(node.id());
        let own_entry = |hash: OpHash| {
            let doc = doc.clone();
            async move { doc.get_exact(author, key_of(hash), false).await.unwrap() }
        };

        // seq 1 and 2 fell out of the five kept versions.
        for hash in &hashes[..2] {
            assert!(own_entry(*hash).await.is_none(), "{hash} is still stored");
        }
        for hash in &hashes[2..] {
            assert!(own_entry(*hash).await.is_some(), "{hash} was deleted");
        }
        let snapshot = state.snapshot();
        assert_eq!(snapshot.deployments[&"my-app".parse().unwrap()].seq, 7);
    }
}
