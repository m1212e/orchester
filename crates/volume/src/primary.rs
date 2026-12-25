//! The node that serves a volume: it writes to its own copy, sends every
//! write to the others in order, and lets a flush succeed only once all in
//! sync have flushed.
//!
//! The reads and writes are blocking, for the threads that serve the disk;
//! each other node has a task of its own.
//!
//! A copy that is not whole is filled while writes go on: part by part it is
//! compared and, if different, sent. The writes keep their order around
//! that. A part may have later writes in it than were sent before it; they
//! follow and give the same again, so no lock is needed for reading it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::{Notify, watch};

use crate::store::{Part, Store};
use crate::wire::{self, CHUNK, FromReplica, ToReplica};
use crate::{Change, NodeId, Position, VolumeState, state::Refusal};

/// How much of the latest writes is kept, for nodes that were away for a
/// moment and as the most a slow one may be behind.
const RECENT_BYTES: usize = 64 << 20;
/// How many parts are being compared at a time.
const COMPARING: usize = 16;

/// How long the primary waits for the others.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    /// Until it goes on without a node it cannot reach.
    pub away: Duration,
    /// Until it takes a node that does not answer for one it cannot reach.
    pub silent: Duration,
    /// Between two attempts to reach a node.
    pub retry: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            away: Duration::from_secs(10),
            silent: Duration::from_secs(20),
            retry: Duration::from_secs(1),
        }
    }
}

/// What the primary needs of the cluster.
pub trait Cluster: Send + Sync + 'static {
    type Read: AsyncRead + Send + Unpin;
    type Write: AsyncWrite + Send + Unpin;

    /// Connects to the copy on a node.
    fn connect(
        &self,
        node: NodeId,
    ) -> impl Future<Output = anyhow::Result<(Self::Read, Self::Write)>> + Send;

    /// Has a majority of the members agree on a change. After an error it
    /// may have happened or not. After a refusal no earlier attempt can
    /// come into effect any more.
    fn change(
        &self,
        change: Change,
    ) -> impl Future<Output = anyhow::Result<Result<VolumeState, Refusal>>> + Send;
}

/// How the copies are doing.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Copies {
    pub epoch: u64,
    pub others: Vec<Copy>,
    /// Why the volume can not be used any more.
    pub failed: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Copy {
    pub node: NodeId,
    pub connected: bool,
    pub in_sync: bool,
    /// How many percent were compared, while the copy is filled.
    pub filled_percent: Option<u8>,
}

pub struct Primary<C> {
    store: Arc<Store>,
    cluster: Arc<C>,
    own: NodeId,
    epoch: u64,
    base: Option<Position>,
    size: u64,
    patience: Patience,
    shared: Mutex<Shared>,
    /// For the blocking callers.
    changed: Condvar,
    /// The nodes that should have a copy.
    wanted: watch::Sender<BTreeSet<NodeId>>,
}

struct Shared {
    /// The number of the last write.
    seq: u64,
    /// The latest writes, up to `seq`.
    recent: VecDeque<Arc<ToReplica>>,
    recent_bytes: usize,
    /// Up to where the others have to flush.
    flush: u64,
    peers: BTreeMap<NodeId, Peer>,
    failed: Option<String>,
}

struct Peer {
    /// A flush waits for it. True at least as long as the cluster counts
    /// the node as in sync.
    required: bool,
    /// The cluster is known to count it as in sync.
    counted: bool,
    link: Option<Link>,
    /// Since when it is away.
    since: Instant,
    wake: Arc<Notify>,
}

/// What was said over the current connection.
struct Link {
    /// The last write it got.
    sent: u64,
    flush_sent: Option<u64>,
    flushed: Option<u64>,
    fill: Option<Fill>,
    /// When it last answered, or was last asked with nothing left open.
    heard: Instant,
    /// It is too slow: the connection has to end.
    given_up: bool,
}

#[derive(Default)]
struct Fill {
    /// Everything before was compared.
    next: u64,
    comparing: usize,
    wants: Vec<u64>,
}

impl Link {
    fn waits_for_answer(&self) -> bool {
        self.flush_sent > self.flushed || self.fill.as_ref().is_some_and(|f| f.comparing > 0)
    }
}

/// What to send next.
enum Step {
    Flush(u64),
    Compare { offset: u64 },
    Data { offset: u64 },
    Wait,
}

impl<C: Cluster> Primary<C> {
    /// Starts to serve the volume after the cluster agreed on `state`, with
    /// this node as its primary.
    pub fn start(
        store: Store,
        cluster: Arc<C>,
        state: &VolumeState,
        wanted: BTreeSet<NodeId>,
        patience: Patience,
    ) -> anyhow::Result<Arc<Self>> {
        let own = state
            .primary
            .ok_or_else(|| anyhow::anyhow!("the volume has no primary"))?;
        anyhow::ensure!(
            store.fence(state.epoch)?,
            "Another node took the volume over"
        );
        if !state.formatted {
            // What is there belongs to a volume that was deleted.
            let size = store.size()?;
            if size > 0 {
                store.clear(0, size)?;
            }
        } else {
            anyhow::ensure!(
                store.position().is_some() && store.size()? > 0,
                "The copy of the volume on this node is gone, though it should be whole"
            );
        }
        store.grow(state.size_bytes)?;
        store.finish(Position {
            epoch: state.epoch,
            seq: 0,
        })?;
        let peers = state
            .in_sync
            .iter()
            .filter(|node| **node != own)
            .map(|node| (*node, Peer::new(true)))
            .collect();
        let primary = Arc::new(Self {
            size: store.size()?,
            store: Arc::new(store),
            own,
            cluster,
            epoch: state.epoch,
            base: state.base,
            patience,
            shared: Mutex::new(Shared {
                seq: 0,
                recent: VecDeque::new(),
                recent_bytes: 0,
                flush: 0,
                peers,
                failed: None,
            }),
            changed: Condvar::new(),
            wanted: watch::channel(BTreeSet::new()).0,
        });
        primary.set_wanted(wanted);
        tokio::spawn(primary.clone().keep_peers());
        Ok(primary)
    }

    /// Sets which nodes should have a copy.
    pub fn set_wanted(&self, mut wanted: BTreeSet<NodeId>) {
        wanted.remove(&self.own);
        self.wanted.send_if_modified(|current| {
            let changed = *current != wanted;
            *current = wanted;
            changed
        });
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn copies(&self) -> Copies {
        let shared = self.lock();
        let others = shared
            .peers
            .iter()
            .map(|(node, peer)| {
                let fill = peer.link.as_ref().and_then(|link| link.fill.as_ref());
                Copy {
                    node: *node,
                    connected: peer.link.is_some(),
                    in_sync: peer.required,
                    filled_percent: fill
                        .map(|fill| (fill.next * 100 / self.size.max(1)).min(100) as u8),
                }
            })
            .collect();
        Copies {
            epoch: self.epoch,
            others,
            failed: shared.failed.clone(),
        }
    }

    pub fn read(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        self.lock().usable()?;
        let len = (len as u64).min(self.size.saturating_sub(offset)) as usize;
        self.store.read(offset, len)
    }

    pub fn write(&self, offset: u64, data: Vec<u8>) -> std::io::Result<()> {
        let bytes = data.len();
        let mut shared = self.room_for(bytes)?;
        self.store.write(offset, &data)?;
        let seq = shared.seq + 1;
        shared.push(ToReplica::Write { seq, offset, data }, bytes);
        Ok(())
    }

    /// Empties a part of the disk.
    pub fn clear(&self, offset: u64, len: u64) -> std::io::Result<()> {
        let len = len.min(self.size.saturating_sub(offset));
        if len == 0 {
            return Ok(());
        }
        let mut shared = self.room_for(0)?;
        self.store.clear(offset, len)?;
        shared.push(ToReplica::Zero { offset, len }, 0);
        Ok(())
    }

    /// Returns once everything written before is on disk on all nodes in
    /// sync. Waits as long as that takes: until the nodes answer, or a
    /// majority agreed to go on without them.
    pub fn flush(&self) -> std::io::Result<()> {
        let target = {
            let mut shared = self.lock();
            shared.usable()?;
            shared.flush = shared.seq;
            shared.wake_peers();
            shared.seq
        };
        self.store.flush()?;
        let mut shared = self.lock();
        loop {
            shared.usable()?;
            let all = shared.peers.values().all(|peer| peer.has_flushed(target));
            if all {
                break;
            }
            shared = self
                .changed
                .wait(shared)
                .unwrap_or_else(PoisonError::into_inner);
        }
        self.store.set_position(Position {
            epoch: self.epoch,
            seq: target,
        })
    }

    /// Lets go of the volume after the last write, so that any node in sync
    /// can go on with it.
    pub async fn release(self: &Arc<Self>) -> anyhow::Result<()> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.flush()).await??;
        let position = Position {
            epoch: self.epoch,
            seq: self.lock().seq,
        };
        self.store.finish(position)?;
        let release = Change::Release {
            epoch: self.epoch,
            position,
        };
        match self.cluster.change(release).await? {
            Ok(_) | Err(Refusal::Nothing) => {
                self.fail("the volume was let go");
                Ok(())
            }
            Err(refusal) => {
                self.fail("another node took the volume over");
                anyhow::bail!("Could not let go of the volume: {refusal}")
            }
        }
    }

    /// Ends the volume here without letting go of it.
    pub fn stop(&self) {
        self.fail("the volume was stopped");
    }

    /// Notes that there is a file system on the disk now.
    pub async fn formatted(&self) -> anyhow::Result<()> {
        let epoch = self.epoch;
        match self.cluster.change(Change::Formatted { epoch }).await? {
            Ok(_) | Err(Refusal::Nothing) => Ok(()),
            Err(refusal) => anyhow::bail!("Another node took the volume over: {refusal:?}"),
        }
    }

    /// Returns once the volume can not be used any more.
    pub async fn ended(&self) {
        let mut wanted = self.wanted.subscribe();
        while self.lock().failed.is_none() {
            if wanted.changed().await.is_err() {
                return;
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        // Nothing is left half done under this lock.
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fail(&self, reason: &str) {
        let mut shared = self.lock();
        if shared.failed.is_none() {
            shared.failed = Some(reason.to_owned());
        }
        shared.wake_peers();
        drop(shared);
        self.changed.notify_all();
        self.wanted.send_modify(|_| ());
    }

    /// Waits until the latest writes and `bytes` more fit, so that no node
    /// is too far behind.
    fn room_for(&self, bytes: usize) -> std::io::Result<MutexGuard<'_, Shared>> {
        let mut shared = self.lock();
        let begin = Instant::now();
        loop {
            shared.usable()?;
            if shared.make_room(bytes) {
                return Ok(shared);
            }
            let left = self.patience.silent.saturating_sub(begin.elapsed());
            if left.is_zero() {
                shared.give_up_slowest();
            }
            shared = self
                .changed
                .wait_timeout(shared, left.max(Duration::from_millis(10)))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Runs one task for each node that has a copy or should have one.
    async fn keep_peers(self: Arc<Self>) {
        let mut wanted = self.wanted.subscribe();
        let mut tasks: BTreeMap<NodeId, tokio::task::JoinHandle<()>> = BTreeMap::new();
        loop {
            let nodes: Vec<NodeId> = {
                let mut shared = self.lock();
                if shared.failed.is_some() {
                    break;
                }
                for node in wanted.borrow_and_update().iter() {
                    shared
                        .peers
                        .entry(*node)
                        .or_insert_with(|| Peer::new(false));
                }
                shared.wake_peers();
                shared.peers.keys().copied().collect()
            };
            tasks.retain(|_, task| !task.is_finished());
            for node in nodes {
                tasks
                    .entry(node)
                    .or_insert_with(|| tokio::spawn(self.clone().keep_peer(node)));
            }
            // A task ends when its node lost its place, which it may have
            // got back since.
            tokio::select! {
                changed = wanted.changed() => if changed.is_err() { break },
                () = tokio::time::sleep(self.patience.retry) => {}
            }
        }
        for task in tasks.into_values() {
            task.abort();
        }
    }

    /// Keeps the copy on one node, until it should not have one any more.
    async fn keep_peer(self: Arc<Self>, node: NodeId) {
        while self.lock().failed.is_none() {
            if self.is_wanted(&node) {
                let result = tokio::select! {
                    result = self.connection(node) => result,
                    () = self.unwanted(node) => Ok(()),
                };
                {
                    let mut shared = self.lock();
                    if let Some(peer) = shared.peers.get_mut(&node)
                        && peer.link.take().is_some()
                    {
                        peer.since = Instant::now();
                    }
                }
                self.changed.notify_all();
                if let Err(e) = result {
                    tracing::debug!("the copy on {} is away: {e:#}", short(&node));
                }
            }
            let wanted = self.is_wanted(&node);
            let (required, since) = {
                let shared = self.lock();
                let Some(peer) = shared.peers.get(&node) else {
                    return;
                };
                (peer.required, peer.since)
            };
            if required && (!wanted || since.elapsed() >= self.patience.away) {
                if let Err(e) = self.go_on_without(node).await {
                    tracing::warn!("cannot go on without the copy on {}: {e:#}", short(&node));
                }
            } else if !wanted {
                self.lock().peers.remove(&node);
                return;
            }
            tokio::time::sleep(self.patience.retry).await;
        }
    }

    fn is_wanted(&self, node: &NodeId) -> bool {
        self.wanted.borrow().contains(node)
    }

    async fn unwanted(&self, node: NodeId) {
        let mut wanted = self.wanted.subscribe();
        // An error means that nothing changes any more.
        if wanted.wait_for(|w| !w.contains(&node)).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Has the cluster agree that the node is not in sync. Only then a
    /// flush may do without it.
    async fn go_on_without(&self, node: NodeId) -> anyhow::Result<()> {
        let epoch = self.epoch;
        if let Some(peer) = self.lock().peers.get_mut(&node) {
            // It may happen even if there is an error.
            peer.counted = false;
        }
        self.agree(Change::Drop { epoch, node }).await?;
        if let Some(peer) = self.lock().peers.get_mut(&node) {
            peer.required = false;
        }
        self.changed.notify_all();
        tracing::info!("the volume goes on without the copy on {}", short(&node));
        Ok(())
    }

    /// Makes a change of who is in sync. Ends the volume here if there is
    /// another primary.
    async fn agree(&self, change: Change) -> anyhow::Result<()> {
        match self.cluster.change(change).await? {
            Ok(_) | Err(Refusal::Nothing) => Ok(()),
            Err(refusal) => {
                self.fail("another node took the volume over");
                anyhow::bail!("the change was refused: {refusal:?}")
            }
        }
    }

    /// One connection to the copy on a node, until it breaks.
    async fn connection(&self, node: NodeId) -> anyhow::Result<()> {
        let silent = self.patience.silent;
        let (read, write) = tokio::time::timeout(silent, self.cluster.connect(node)).await??;
        let mut read = BufReader::new(read);
        let mut write = BufWriter::with_capacity(1 << 18, write);
        let hello = ToReplica::Hello {
            epoch: self.epoch,
            size_bytes: self.size,
        };
        wire::send(&mut write, &hello).await?;
        write.flush().await?;
        let position = match tokio::time::timeout(silent, wire::receive(&mut read)).await?? {
            FromReplica::Welcome { position } => position,
            FromReplica::Refused { epoch } => {
                self.fail("another node took the volume over");
                anyhow::bail!("there is a primary of epoch {epoch}");
            }
            other => anyhow::bail!("unexpected as the first answer: {other:?}"),
        };
        // The write after which the copy has the same as this one.
        let known = position.and_then(|position| {
            if position.epoch == self.epoch {
                Some((position.seq, Some(position.seq)))
            } else {
                // It notes its position in this epoch with the first flush.
                (self.base == Some(position)).then_some((0, None))
            }
        });
        let continues =
            known.is_some_and(|(seq, flushed)| self.lock().continue_at(node, seq, flushed));
        if !continues {
            // While it is filled the copy is a mix, which must not count.
            let required = self.lock().peers.get(&node).is_some_and(|p| p.required);
            if required {
                self.go_on_without(node).await?;
            }
            self.lock().fill(node);
        }
        let begin = match continues {
            true => ToReplica::Continue,
            false => ToReplica::Fill,
        };
        wire::send(&mut write, &begin).await?;
        write.flush().await?;
        tokio::try_join!(
            self.send_all(node, &mut write),
            self.receive_all(node, &mut read),
            self.join_in(node),
            self.watch_silence(node),
        )?;
        Ok(())
    }

    /// Sends the writes, the flushes and, for a copy that is filled, its
    /// parts.
    async fn send_all(
        &self,
        node: NodeId,
        to: &mut (impl AsyncWrite + Unpin),
    ) -> anyhow::Result<()> {
        let wake = self.with_link(node, |peer, _| peer.wake.clone())?;
        loop {
            let (writes, step, upto) = {
                let mut shared = self.lock();
                shared.next_step(node, self.size)?
            };
            for write in &writes {
                wire::send(to, &**write).await?;
            }
            match step {
                Step::Flush(seq) => wire::send(to, &ToReplica::Flush { seq }).await?,
                Step::Compare { offset } => self.compare(node, offset, to).await?,
                Step::Data { offset } => {
                    let data = self.read_part(offset).await?;
                    wire::send(to, &ToReplica::Data { offset, data }).await?;
                }
                Step::Wait => {
                    to.flush().await?;
                    if writes.is_empty() {
                        wake.notified().await;
                    }
                }
            }
            if !writes.is_empty() {
                self.with_link(node, |_, link| link.sent = upto)?;
                self.changed.notify_all();
            }
        }
    }

    async fn compare(
        &self,
        node: NodeId,
        offset: u64,
        to: &mut (impl AsyncWrite + Unpin),
    ) -> anyhow::Result<()> {
        let part = self.store.part_at(offset)?;
        if let Part::Hole { until } = part {
            // Up to a border, so that the next part is a whole one.
            let until = match until >= self.size {
                true => self.size,
                false => until / CHUNK * CHUNK,
            };
            if until > offset {
                let len = until - offset;
                wire::send(to, &ToReplica::Zero { offset, len }).await?;
                return self.with_fill(node, |fill| fill.next = until);
            }
        }
        let data = self.read_part(offset).await?;
        let len = data.len() as u64;
        let hash = *blake3::hash(&data).as_bytes();
        self.with_fill(node, |fill| {
            fill.next = offset + len;
            fill.comparing += 1;
        })?;
        wire::send(to, &ToReplica::Compare { offset, len, hash }).await
    }

    async fn read_part(&self, offset: u64) -> anyhow::Result<Vec<u8>> {
        let store = self.store.clone();
        let len = (self.size - offset).min(CHUNK) as usize;
        Ok(tokio::task::spawn_blocking(move || store.read(offset, len)).await??)
    }

    async fn receive_all(
        &self,
        node: NodeId,
        from: &mut (impl AsyncRead + Unpin),
    ) -> anyhow::Result<()> {
        loop {
            let answer = wire::receive(from).await?;
            self.with_link(node, |peer, link| {
                link.heard = Instant::now();
                match (answer, &mut link.fill) {
                    (FromReplica::Flushed { seq }, _) => link.flushed = Some(seq),
                    (FromReplica::Same { .. }, Some(fill)) if fill.comparing > 0 => {
                        fill.comparing -= 1;
                    }
                    (FromReplica::Want { offset }, Some(fill))
                        if fill.comparing > 0 && offset < self.size =>
                    {
                        fill.comparing -= 1;
                        fill.wants.push(offset);
                    }
                    (other, _) => anyhow::bail!("unexpected answer: {other:?}"),
                }
                peer.wake.notify_one();
                Ok(())
            })??;
            self.changed.notify_all();
        }
    }

    /// Once the copy has everything: counts it as in sync.
    async fn join_in(&self, node: NodeId) -> anyhow::Result<()> {
        let poll = Duration::from_millis(50);
        let target = loop {
            {
                let mut shared = self.lock();
                let seq = shared.seq;
                let peer = shared.peer(node)?;
                if peer.counted {
                    return Ok(());
                }
                let link = peer.link.as_mut().ok_or_else(gone)?;
                if link.fill.is_none() {
                    // From here on every flush waits for it, before the
                    // cluster hears that it is in sync.
                    peer.required = true;
                    peer.wake.notify_one();
                    shared.flush = seq;
                    break seq;
                }
            }
            tokio::time::sleep(poll).await;
        };
        while !self.with_link(node, |_, link| link.flushed >= Some(target))? {
            tokio::time::sleep(poll).await;
        }
        let epoch = self.epoch;
        while let Err(e) = self.agree(Change::Add { epoch, node }).await {
            self.lock().usable()?;
            tracing::warn!("cannot count {} as in sync yet: {e:#}", short(&node));
            tokio::time::sleep(self.patience.retry).await;
        }
        self.lock().peer(node)?.counted = true;
        tracing::info!("the copy on {} is in sync", short(&node));
        Ok(())
    }

    /// Ends the connection if the node is asked something and says nothing.
    async fn watch_silence(&self, node: NodeId) -> anyhow::Result<()> {
        loop {
            tokio::time::sleep(self.patience.silent / 10).await;
            self.lock().usable()?;
            let silent = self.with_link(node, |_, link| {
                if !link.waits_for_answer() {
                    link.heard = Instant::now();
                }
                link.given_up || link.heard.elapsed() > self.patience.silent
            })?;
            anyhow::ensure!(!silent, "it does not answer");
        }
    }

    fn with_link<T>(
        &self,
        node: NodeId,
        work: impl FnOnce(&PeerView, &mut Link) -> T,
    ) -> anyhow::Result<T> {
        let mut shared = self.lock();
        let peer = shared.peer(node)?;
        let view = PeerView {
            wake: peer.wake.clone(),
        };
        let link = peer.link.as_mut().ok_or_else(gone)?;
        Ok(work(&view, link))
    }

    fn with_fill(&self, node: NodeId, work: impl FnOnce(&mut Fill)) -> anyhow::Result<()> {
        self.with_link(node, |_, link| {
            if let Some(fill) = &mut link.fill {
                work(fill);
            }
        })
    }
}

struct PeerView {
    wake: Arc<Notify>,
}

fn gone() -> anyhow::Error {
    anyhow::anyhow!("the connection ended")
}

fn short(node: &NodeId) -> String {
    node[..5].iter().map(|b| format!("{b:02x}")).collect()
}

impl Peer {
    fn new(required: bool) -> Self {
        Self {
            required,
            counted: required,
            link: None,
            since: Instant::now(),
            wake: Arc::new(Notify::new()),
        }
    }

    fn has_flushed(&self, seq: u64) -> bool {
        !self.required
            || self
                .link
                .as_ref()
                .is_some_and(|link| link.flushed >= Some(seq))
    }
}

impl Shared {
    fn usable(&self) -> std::io::Result<()> {
        match &self.failed {
            Some(reason) => Err(std::io::Error::other(reason.clone())),
            None => Ok(()),
        }
    }

    fn peer(&mut self, node: NodeId) -> anyhow::Result<&mut Peer> {
        self.usable()?;
        self.peers.get_mut(&node).ok_or_else(gone)
    }

    fn wake_peers(&self) {
        for peer in self.peers.values() {
            peer.wake.notify_one();
        }
    }

    fn push(&mut self, write: ToReplica, bytes: usize) {
        self.seq += 1;
        self.recent.push_back(Arc::new(write));
        self.recent_bytes += bytes + ENTRY_BYTES;
        self.wake_peers();
    }

    /// The number of the write before the first of the recent ones.
    fn forgotten(&self) -> u64 {
        self.seq - self.recent.len() as u64
    }

    /// Forgets old writes until `bytes` more fit. `false` if a connected
    /// node still needs them.
    fn make_room(&mut self, bytes: usize) -> bool {
        let needed_after = self
            .peers
            .values()
            .filter_map(|peer| peer.link.as_ref().map(|link| link.sent))
            .min()
            .unwrap_or(u64::MAX);
        while self.recent_bytes + bytes > RECENT_BYTES && !self.recent.is_empty() {
            if self.forgotten() >= needed_after {
                return false;
            }
            if let Some(write) = self.recent.pop_front() {
                let len = match &*write {
                    ToReplica::Write { data, .. } => data.len(),
                    _ => 0,
                };
                self.recent_bytes -= len + ENTRY_BYTES;
            }
        }
        true
    }

    fn give_up_slowest(&mut self) {
        let slowest = self
            .peers
            .values_mut()
            .filter_map(|peer| peer.link.as_mut())
            .min_by_key(|link| link.sent);
        if let Some(link) = slowest {
            link.given_up = true;
        }
    }

    /// Goes on after the write `seq`, if all later ones are still there.
    fn continue_at(&mut self, node: NodeId, seq: u64, flushed: Option<u64>) -> bool {
        if seq < self.forgotten() || seq > self.seq {
            return false;
        }
        self.connect(node, seq, flushed, None);
        true
    }

    /// Fills the copy from now on.
    fn fill(&mut self, node: NodeId) {
        self.connect(node, self.seq, None, Some(Fill::default()));
    }

    fn connect(&mut self, node: NodeId, sent: u64, flushed: Option<u64>, fill: Option<Fill>) {
        if let Some(peer) = self.peers.get_mut(&node) {
            peer.link = Some(Link {
                sent,
                flush_sent: flushed,
                flushed,
                fill,
                heard: Instant::now(),
                given_up: false,
            });
        }
    }

    /// The writes a node did not get yet, what to send after them, and the
    /// number of the last write.
    fn next_step(
        &mut self,
        node: NodeId,
        size: u64,
    ) -> anyhow::Result<(Vec<Arc<ToReplica>>, Step, u64)> {
        let (seq, flush, forgotten) = (self.seq, self.flush, self.forgotten());
        let peer = self.peer(node)?;
        let required = peer.required;
        let link = peer.link.as_mut().ok_or_else(gone)?;
        let from = (link.sent - forgotten) as usize;
        let step = match &mut link.fill {
            Some(fill) => {
                if let Some(offset) = fill.wants.pop() {
                    Step::Data { offset }
                } else if fill.next < size && fill.comparing < COMPARING {
                    Step::Compare { offset: fill.next }
                } else {
                    if fill.next >= size && fill.comparing == 0 {
                        link.fill = None;
                    }
                    Step::Wait
                }
            }
            None if required && link.flush_sent < Some(flush) => {
                link.flush_sent = Some(seq);
                Step::Flush(seq)
            }
            None => Step::Wait,
        };
        let writes = self.recent.range(from..).cloned().collect();
        Ok((writes, step, seq))
    }
}

/// What a write takes besides its data.
const ENTRY_BYTES: usize = 128;
