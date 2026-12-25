//! Replicated volumes (§15) on this node: the copies it holds, the volumes
//! it serves, and its part in what the members agree on. The data itself
//! goes through `volume`; the process that serves a volume to its container
//! reaches the other nodes through this daemon.

mod places;
mod registers;

pub(crate) use places::{Attached, CopyReport, CopyState};

use anyhow::Context;
use iroh::PublicKey;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, watch};
use tokio::task::AbortHandle;
use types::{ContainerId, ContainerPath, Liveness};
use volume::local::{FromDaemon, ToDaemon};
use volume::primary::Copies;
use volume::register::{Answer, Ask};
use volume::replica::Replica;
use volume::state::Refusal;
use volume::store::Store;
use volume::{Change, NodeId, VolumeId, VolumeState, wire};

use crate::node::Node;
use crate::power::idle::WorkGuard;
use registers::{Members, Outcome, Registers};

/// ALPN of the protocol for volumes, for members only.
pub(crate) const ALPN: &[u8] = b"orchester/volume/0";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an answer about a volume may take over an open connection.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the node looks at the volumes it knows.
const LOOK_EVERY: Duration = Duration::from_secs(30);
/// How often it looks at where the copies of the volumes it serves should
/// be.
const PLACE_EVERY: Duration = Duration::from_secs(2);
/// How long a copy that is not in sync stays if nobody fills it.
const FORGOTTEN_AFTER: Duration = Duration::from_secs(24 * 3600);

/// The first message of each stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
enum Call {
    /// Answered with an `Answer`.
    Ask { volume: VolumeId, ask: Ask },
    /// What follows is for this node's copy (`volume::replica`).
    Copy { volume: VolumeId },
}

/// Where the daemon keeps everything about volumes.
#[derive(Debug, Clone)]
pub(crate) struct Paths {
    pub(crate) socket: PathBuf,
    dir: PathBuf,
}

impl Paths {
    pub(crate) fn new(config: &orchester_config::AppConfig) -> Self {
        let data = std::path::absolute(&config.data_dir).unwrap_or_else(|_| "/".into());
        Self {
            socket: data.join("volumes.sock"),
            dir: data.join("volumes"),
        }
    }

    /// The directory for this node's copy of a volume.
    pub(crate) fn copy(&self, volume: &VolumeId) -> PathBuf {
        self.dir.join("copies").join(&volume.0)
    }
}

/// The id of a container's volume.
pub(crate) fn volume_id(container: &ContainerPath, replica: u32, name: &str) -> VolumeId {
    let container = ContainerId::of(&container.space, &container.name, replica);
    VolumeId(format!("{}/{name}", container.0))
}

/// What an id names. `None` for one that is not well formed, which must not
/// become a path.
pub(crate) fn parts(volume: &VolumeId) -> Option<(ContainerPath, u32, String)> {
    let (container, name) = volume.0.rsplit_once('/')?;
    let (space, container, replica) = ContainerId(container.to_owned()).parts()?;
    let well_formed = types::is_valid_segment(name)
        && volume_id(
            &ContainerPath::new(space.clone(), container.clone()),
            replica,
            name,
        ) == *volume;
    well_formed.then(|| {
        (
            ContainerPath::new(space, container),
            replica,
            name.to_owned(),
        )
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
pub(crate) struct Replication(Arc<Inner>);

struct Inner {
    node: Node,
    own: PublicKey,
    paths: Paths,
    registers: Registers<Links>,
    links: Links,
    /// The copies that primaries write to, or that a process here serves.
    copies: tokio::sync::Mutex<HashMap<VolumeId, HeldCopy>>,
    /// The volumes that processes on this node serve.
    serving: Mutex<BTreeMap<VolumeId, Served>>,
    /// What this node last learned to count.
    known: Mutex<BTreeMap<VolumeId, VolumeState>>,
    /// Woken when what this node reports may have changed.
    news: Notify,
    started: Instant,
}

/// A copy in use.
#[derive(Default)]
struct HeldCopy {
    replica: Option<Replica>,
    /// The connection that writes to it.
    session: Option<AbortHandle>,
    /// How many processes of this node serve it, or are about to: no other
    /// node may write to it then.
    claims: usize,
}

struct Served {
    wanted: watch::Sender<BTreeSet<NodeId>>,
    copies: Option<Copies>,
    /// Several during a change from one process to the next.
    connections: usize,
    _awake: WorkGuard,
}

/// The connection to another member. Locked while it is made.
type Link = Arc<tokio::sync::Mutex<Option<Connection>>>;

/// Connections to the other members, one each.
#[derive(Clone)]
struct Links {
    endpoint: iroh::Endpoint,
    links: Arc<Mutex<HashMap<PublicKey, Link>>>,
}

impl Links {
    fn link(&self, node: PublicKey) -> Link {
        lock(&self.links).entry(node).or_default().clone()
    }

    async fn connection(&self, node: PublicKey) -> anyhow::Result<Connection> {
        let mut link = self.link(node).lock_owned().await;
        if let Some(open) = link.as_ref().filter(|c| c.close_reason().is_none()) {
            return Ok(open.clone());
        }
        let endpoint = self.endpoint.clone();
        // It goes on if whoever asked does not wait that long.
        let made = tokio::spawn(async move {
            let made = endpoint.connect(node, ALPN);
            let made = tokio::time::timeout(CONNECT_TIMEOUT, made)
                .await
                .context("The node does not answer")??;
            *link = Some(made.clone());
            anyhow::Ok(made)
        });
        made.await?
    }

    /// A stream to `node` that begins with `call`.
    async fn call(
        connection: &Connection,
        call: &Call,
    ) -> anyhow::Result<(SendStream, RecvStream)> {
        let (mut send, receive) = connection.open_bi().await?;
        wire::send(&mut send, call).await?;
        Ok((send, receive))
    }

    /// Makes a new connection next time. Streams on this one go on.
    async fn forget(&self, node: PublicKey, silent: &Connection) {
        let link = self.link(node);
        let mut link = link.lock().await;
        if link
            .as_ref()
            .is_some_and(|open| open.stable_id() == silent.stable_id())
        {
            *link = None;
        }
    }
}

impl Members for Links {
    async fn ask(&self, node: NodeId, volume: VolumeId, ask: Ask) -> anyhow::Result<Answer> {
        let node = PublicKey::from_bytes(&node)?;
        let connection = self.connection(node).await?;
        let answered = async {
            let call = Call::Ask { volume, ask };
            let (_send, mut receive) = Self::call(&connection, &call).await?;
            wire::receive(&mut receive).await
        };
        match tokio::time::timeout(ANSWER_TIMEOUT, answered).await {
            Ok(answer) => answer,
            // After a network was cut, a connection can stay open that
            // nothing goes over any more.
            Err(_) => {
                self.forget(node, &connection).await;
                anyhow::bail!("The node is connected, but does not answer")
            }
        }
    }
}

/// Answers the other members. Refuses until the node has opened its
/// volumes.
#[derive(Clone, Default)]
pub(crate) struct VolumeProtocol(Arc<std::sync::OnceLock<Replication>>);

impl std::fmt::Debug for VolumeProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VolumeProtocol")
    }
}

impl VolumeProtocol {
    pub(crate) fn get(&self) -> Option<&Replication> {
        self.0.get()
    }
}

impl ProtocolHandler for VolumeProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let Some(replication) = self.get().cloned() else {
            connection.close(1u32.into(), b"not ready yet");
            return Ok(());
        };
        while let Ok((send, receive)) = connection.accept_bi().await {
            let replication = replication.clone();
            tokio::spawn(async move {
                if let Err(e) = replication.answer(send, receive).await {
                    tracing::debug!("a stream about a volume ended: {e:#}");
                }
            });
        }
        Ok(())
    }
}

/// Opens the node's volumes, once its registry is synced, and keeps them.
pub(crate) async fn run(node: Node, paths: Paths, protocol: VolumeProtocol) {
    let replication = match Replication::open(node, paths) {
        Ok(replication) => replication,
        Err(e) => {
            tracing::error!("replicated volumes do not work on this node: {e:#}");
            return;
        }
    };
    let listener = match listen(&replication.0.paths.socket) {
        Ok(listener) => listener,
        Err(e) => {
            tracing::error!("replicated volumes do not work on this node: {e:#}");
            return;
        }
    };
    let _ = protocol.0.set(replication.clone());
    tokio::join!(
        replication.serve_processes(listener),
        replication.keep_places(),
        replication.look_after(),
        replication.report(),
    );
}

fn listen(socket: &Path) -> anyhow::Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::remove_file(socket) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let listener = UnixListener::bind(socket)
        .with_context(|| format!("Could not listen on {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

impl Replication {
    fn open(node: Node, paths: Paths) -> anyhow::Result<Self> {
        let own = node.registry.own_id()?;
        let links = Links {
            endpoint: node.endpoint.clone(),
            links: Arc::default(),
        };
        let registers = Registers::open(&paths.dir.join("agreed"), *own.as_bytes(), links.clone())?;
        // Until the node asked the others, what it accepted last is the best
        // it knows.
        let known = registers
            .accepted()
            .into_iter()
            .map(|(volume, _, state)| (volume, state))
            .collect();
        Ok(Self(Arc::new(Inner {
            node,
            own,
            paths,
            registers,
            links,
            copies: Default::default(),
            serving: Default::default(),
            known: Mutex::new(known),
            news: Notify::new(),
            started: Instant::now(),
        })))
    }

    /// Answers another member's stream.
    async fn answer(&self, mut send: SendStream, mut receive: RecvStream) -> anyhow::Result<()> {
        match wire::receive(&mut receive).await? {
            Call::Ask { volume, ask } => {
                parts(&volume).context("not a volume")?;
                let answer = self.0.registers.answer(volume, ask).await?;
                wire::send(&mut send, &answer).await?;
                send.finish()?;
                let _ = send.stopped().await;
                Ok(())
            }
            Call::Copy { volume } => self.serve_copy(volume, receive, send).await,
        }
    }

    /// Lets a primary write to this node's copy, in place of the connection
    /// before.
    async fn serve_copy(
        &self,
        volume: VolumeId,
        receive: RecvStream,
        send: SendStream,
    ) -> anyhow::Result<()> {
        parts(&volume).context("not a volume")?;
        let _awake = self.0.node.own_work.begin();
        let task = {
            let mut copies = self.0.copies.lock().await;
            let held = copies.entry(volume.clone()).or_default();
            anyhow::ensure!(held.claims == 0, "the volume is served here");
            if let Some(session) = held.session.take() {
                session.abort();
            }
            let replica = match &held.replica {
                Some(replica) => replica.clone(),
                None => {
                    let store = Store::open(&self.0.paths.copy(&volume))?;
                    held.replica.insert(Replica::new(store)).clone()
                }
            };
            let task = tokio::spawn(async move { replica.serve(receive, send).await });
            held.session = Some(task.abort_handle());
            task
        };
        let id = task.id();
        let result = task.await;
        let mut copies = self.0.copies.lock().await;
        if let Some(held) = copies.get(&volume)
            && held
                .session
                .as_ref()
                .is_some_and(|session| session.id() == id)
        {
            copies.remove(&volume);
        }
        match result {
            Err(e) if e.is_cancelled() => Ok(()),
            result => result?,
        }
    }

    /// Answers the processes that serve volumes on this node.
    async fn serve_processes(&self, listener: UnixListener) {
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    tracing::warn!(error = %e, "could not accept a volume's process");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let this = self.clone();
            tokio::spawn(async move {
                if let Err(e) = this.serve_process(stream).await {
                    tracing::debug!("a connection of a volume's process ended: {e:#}");
                }
            });
        }
    }

    async fn serve_process(&self, mut stream: UnixStream) -> anyhow::Result<()> {
        match wire::receive(&mut stream).await? {
            ToDaemon::Serving { volume } => {
                parts(&volume).context("not a volume")?;
                self.claim(&volume).await;
                let result = self.keep_process(&volume, stream).await;
                self.unclaim(&volume).await;
                result
            }
            ToDaemon::Connect { volume, node } => {
                let call = Call::Copy { volume };
                let opened = async {
                    let node = PublicKey::from_bytes(&node)?;
                    let connection = self.0.links.connection(node).await?;
                    Links::call(&connection, &call).await
                };
                match opened.await {
                    Ok((send, receive)) => {
                        wire::send(&mut stream, &FromDaemon::Connected).await?;
                        volume::local::join(stream.into_split(), (receive, send)).await;
                        Ok(())
                    }
                    Err(e) => fail(&mut stream, e).await,
                }
            }
            ToDaemon::Change { volume, change } => match self.change(&volume, change).await {
                Ok(outcome) => {
                    let answer = match outcome.refused {
                        None => Ok(outcome.state),
                        Some(refusal) => Err(refusal),
                    };
                    wire::send(&mut stream, &FromDaemon::Changed(answer)).await
                }
                Err(e) => fail(&mut stream, e).await,
            },
        }
    }

    /// Keeps other nodes from writing to this node's copy.
    async fn claim(&self, volume: &VolumeId) {
        let mut copies = self.0.copies.lock().await;
        let held = copies.entry(volume.clone()).or_default();
        held.claims += 1;
        held.replica = None;
        if let Some(session) = held.session.take() {
            session.abort();
        }
        drop(copies);
        let wanted = self.wanted(volume, &BTreeSet::new()).await;
        lock(&self.0.serving)
            .entry(volume.clone())
            .or_insert_with(|| Served {
                wanted: watch::channel(wanted).0,
                copies: None,
                connections: 0,
                _awake: self.0.node.own_work.begin(),
            })
            .connections += 1;
    }

    async fn unclaim(&self, volume: &VolumeId) {
        {
            let mut serving = lock(&self.0.serving);
            if let Some(served) = serving.get_mut(volume) {
                served.connections -= 1;
                if served.connections == 0 {
                    serving.remove(volume);
                }
            }
        }
        let mut copies = self.0.copies.lock().await;
        if let Some(held) = copies.get_mut(volume) {
            held.claims -= 1;
            if held.claims == 0 {
                copies.remove(volume);
            }
        }
        self.0.news.notify_one();
    }

    /// Tells the process where copies should be, and takes its word on how
    /// they are.
    async fn keep_process(&self, volume: &VolumeId, stream: UnixStream) -> anyhow::Result<()> {
        let (mut read, mut write) = stream.into_split();
        let mut wanted = {
            let serving = lock(&self.0.serving);
            let served = serving.get(volume).context("not served any more")?;
            served.wanted.subscribe()
        };
        wanted.mark_changed();
        let tell = async {
            while wanted.changed().await.is_ok() {
                let serve = FromDaemon::Serve {
                    node: *self.0.own.as_bytes(),
                    wanted: wanted.borrow_and_update().clone(),
                };
                wire::send(&mut write, &serve).await?;
            }
            anyhow::Ok(())
        };
        let listen = async {
            loop {
                let copies: Copies = wire::receive(&mut read).await?;
                if let Some(served) = lock(&self.0.serving).get_mut(volume) {
                    served.copies = Some(copies);
                }
                self.0.news.notify_one();
            }
        };
        tokio::select! {
            result = tell => result,
            result = listen => result,
        }
    }

    async fn members(&self) -> anyhow::Result<BTreeSet<NodeId>> {
        let members = crate::health::member_ids(&self.0.node.registry).await?;
        Ok(members.iter().map(|node| *node.as_bytes()).collect())
    }

    fn liveness(&self, node: &NodeId) -> Liveness {
        let Ok(node) = PublicKey::from_bytes(node) else {
            return Liveness::Dead;
        };
        if node == self.0.own {
            return Liveness::Alive;
        }
        let tracker = &self.0.node.health;
        let tracker = tracker.lock().expect("tracker lock is not poisoned");
        tracker.liveness(node)
    }

    /// Has the members agree on a change that this node asks for.
    async fn change(&self, volume: &VolumeId, change: Change) -> anyhow::Result<Outcome> {
        parts(volume).context("not a volume")?;
        let members = self.members().await?;
        let own = *self.0.own.as_bytes();
        // A dead node cannot be asked, and one that seems so finishes no
        // flush once another one took over.
        let gone = |state: &VolumeState| {
            state.primary.is_none_or(|primary| {
                primary == own
                    || !members.contains(&primary)
                    || self.liveness(&primary) == Liveness::Dead
            })
        };
        let decide = |state: &VolumeState| {
            let change = match &change {
                Change::Attach { size_bytes, .. } => Change::Attach {
                    node: own,
                    previous_gone: gone(state),
                    size_bytes: *size_bytes,
                },
                Change::Delete { .. } => Change::Delete {
                    previous_gone: gone(state),
                },
                other => other.clone(),
            };
            change.apply(Some(state))
        };
        let outcome = self.0.registers.change(volume, &members, decide).await?;
        self.learn(volume, &outcome.state);
        if let (None, Change::Attach { .. } | Change::Release { .. }) = (&outcome.refused, &change)
        {
            tracing::info!(volume = %volume.0, epoch = outcome.state.epoch, ?change, "a volume changed hands");
        }
        Ok(outcome)
    }

    /// Asks a majority how things are.
    async fn read(&self, volume: &VolumeId) -> anyhow::Result<Outcome> {
        let members = self.members().await?;
        let nothing = |_: &VolumeState| Err(Refusal::Nothing);
        let outcome = self.0.registers.change(volume, &members, nothing).await?;
        self.learn(volume, &outcome.state);
        Ok(outcome)
    }

    fn learn(&self, volume: &VolumeId, state: &VolumeState) {
        let mut known = lock(&self.0.known);
        let before = known.get(volume);
        if before.is_none_or(|before| before.version < state.version) {
            known.insert(volume.clone(), state.clone());
            self.0.news.notify_one();
        }
    }

    /// Deletes a volume for good. The nodes with copies delete them when
    /// they hear of it.
    pub(crate) async fn delete(&self, volume: &VolumeId) -> anyhow::Result<()> {
        anyhow::ensure!(
            !lock(&self.0.serving).contains_key(volume),
            "The volume is still in use on this node"
        );
        let delete = Change::Delete {
            previous_gone: false,
        };
        match self.change(volume, delete).await?.refused {
            None | Some(Refusal::Nothing) => Ok(()),
            Some(refusal) => anyhow::bail!("The volume cannot be deleted: {refusal}"),
        }
    }

    /// The nodes that should have a copy of a volume this node serves,
    /// where `before` should so far.
    async fn wanted(&self, volume: &VolumeId, before: &BTreeSet<NodeId>) -> BTreeSet<NodeId> {
        let in_sync = lock(&self.0.known)
            .get(volume)
            .map(|state| state.in_sync.clone())
            .unwrap_or_default();
        let snapshot = self.0.node.state.snapshot();
        let count = places::copies_wanted(&snapshot, volume);
        let choice = async {
            let members = crate::health::member_ids(&self.0.node.registry).await?;
            let reports = self.0.node.registry.reports::<CopyReport>().await?;
            let holding = places::holding(&reports, volume);
            let tracker = self
                .0
                .node
                .health
                .lock()
                .expect("tracker lock is not poisoned")
                .clone();
            anyhow::Ok(places::choose(&places::Situation {
                volume,
                own: self.0.own,
                members: &members,
                takes_new: &|node| {
                    let state = snapshot.node_states.get(node.as_bytes());
                    tracker.liveness(node) == Liveness::Alive
                        && !tracker.is_asleep(node)
                        && state.is_none_or(|info| info.state == types::NodeState::Active)
                },
                given_up: &|node| tracker.dead_for(node, Instant::now()) >= places::REPLACE_AFTER,
                leaves: &|node| {
                    let state = snapshot.node_states.get(node.as_bytes());
                    state.is_some_and(|info| info.state == types::NodeState::Draining)
                },
                in_sync: &in_sync,
                before,
                holding: &holding,
                count,
            }))
        };
        choice.await.unwrap_or_else(|e| {
            tracing::warn!(
                "cannot tell where the copies of {} should be: {e:#}",
                volume.0
            );
            before.union(&in_sync).copied().collect()
        })
    }

    async fn keep_places(&self) {
        let mut every = tokio::time::interval(PLACE_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            let served: Vec<(VolumeId, BTreeSet<NodeId>)> = lock(&self.0.serving)
                .iter()
                .map(|(volume, served)| (volume.clone(), served.wanted.borrow().clone()))
                .collect();
            for (volume, before) in served {
                let wanted = self.wanted(&volume, &before).await;
                if let Some(served) = lock(&self.0.serving).get(&volume) {
                    served.wanted.send_if_modified(|current| {
                        let changed = *current != wanted;
                        *current = wanted;
                        changed
                    });
                }
            }
        }
    }

    /// Looks after the volumes this node knows of: that the members are
    /// those who agree on them, that none waits for a process that is gone,
    /// and that no copy stays that nobody needs.
    async fn look_after(&self) {
        let mut every = tokio::time::interval(LOOK_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            let mut volumes: BTreeSet<VolumeId> = self
                .0
                .registers
                .accepted()
                .into_iter()
                .map(|(volume, ..)| volume)
                .collect();
            volumes.extend(copies_in(&self.0.paths.dir.join("copies")));
            for volume in volumes {
                if let Err(e) = self.look_at(&volume).await {
                    tracing::debug!("could not look after the volume {}: {e:#}", volume.0);
                }
            }
        }
    }

    async fn look_at(&self, volume: &VolumeId) -> anyhow::Result<()> {
        let copy = self.0.paths.copy(volume);
        let has_copy = copy.join("disk").exists();
        let own = *self.0.own.as_bytes();
        let is_primary = lock(&self.0.known)
            .get(volume)
            .is_some_and(|state| state.primary == Some(own));
        // One node is enough for those whose copies are elsewhere.
        let first = self
            .members()
            .await?
            .into_iter()
            .find(|node| self.liveness(node) == Liveness::Alive);
        if !has_copy && !is_primary && first != Some(own) {
            return Ok(());
        }
        let mut outcome = self.read(volume).await?;
        // Each round is one step towards the members of today.
        for _ in 0..4 {
            if outcome.settled {
                break;
            }
            outcome = self.read(volume).await?;
        }
        let state = outcome.state;

        let mut copies = self.0.copies.lock().await;
        if copies.contains_key(volume) {
            return Ok(());
        }
        let is_served = has_copy && Store::open(&copy).is_err();
        if is_served {
            return Ok(());
        }
        if state.primary == Some(own) {
            // Its process is gone, for example with a restart of the machine.
            drop(copies);
            self.change(volume, Change::GiveUp { epoch: state.epoch })
                .await?;
            return Ok(());
        }
        let unneeded = state.in_sync.is_empty()
            || (state.in_sync.len() > 1 && self.0.started.elapsed() > FORGOTTEN_AFTER);
        if has_copy && !state.in_sync.contains(&own) && unneeded {
            // Nobody may begin with it meanwhile.
            copies.insert(
                volume.clone(),
                HeldCopy {
                    claims: 1,
                    ..HeldCopy::default()
                },
            );
            drop(copies);
            let dir = self.0.paths.dir.join("copies");
            let removed = tokio::task::spawn_blocking(move || remove_copy(&dir, &copy)).await;
            self.0.copies.lock().await.remove(volume);
            removed??;
            tracing::info!(volume = %volume.0, "deleted a copy nobody needs");
        }
        Ok(())
    }

    /// Reports what this node knows whenever that changes.
    async fn report(&self) {
        let mut reported = None;
        loop {
            let report = CopyReport {
                node_id: *self.0.own.as_bytes(),
                volumes: self.copy_states(),
            };
            if reported.as_ref() != Some(&report) {
                match self.0.node.registry.report(&report).await {
                    Ok(()) => reported = Some(report),
                    Err(e) => tracing::warn!(error = %e, "could not report the volumes"),
                }
            }
            // Not every percent is worth a message to all nodes.
            tokio::time::sleep(Duration::from_secs(1)).await;
            let again = Duration::from_secs(30);
            let _ = tokio::time::timeout(again, self.0.news.notified()).await;
        }
    }

    fn copy_states(&self) -> Vec<CopyState> {
        let known = lock(&self.0.known).clone();
        let serving = lock(&self.0.serving);
        known
            .into_iter()
            .filter(|(_, state)| !state.in_sync.is_empty())
            .filter_map(|(volume, state)| {
                let (container, replica, name) = parts(&volume)?;
                let copies = serving
                    .get(&volume)
                    .and_then(|served| served.copies.as_ref());
                let filling = copies
                    .into_iter()
                    .flat_map(|copies| &copies.others)
                    .filter(|copy| !copy.in_sync)
                    .map(|copy| (copy.node, copy.filled_percent.map(|p| p / 10 * 10)))
                    .collect();
                Some(CopyState {
                    container,
                    replica,
                    name,
                    has_copy: self.0.paths.copy(&volume).join("disk").exists(),
                    state,
                    attached: copies.is_some(),
                    filling,
                })
            })
            .collect()
    }
}

async fn fail(stream: &mut UnixStream, error: anyhow::Error) -> anyhow::Result<()> {
    let message = format!("{error:#}");
    wire::send(stream, &FromDaemon::Failed { message }).await
}

/// The volumes with a directory below `dir`.
fn copies_in(dir: &Path) -> Vec<VolumeId> {
    fn collect(base: &Path, dir: &Path, found: &mut Vec<VolumeId>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.join("disk").is_file() {
                let id = path.strip_prefix(base).ok().and_then(Path::to_str);
                found.extend(id.map(|id| VolumeId(id.to_owned())));
            } else if path.is_dir() {
                collect(base, &path, found);
            }
        }
    }
    let mut found = Vec::new();
    collect(dir, dir, &mut found);
    found
}

/// Deletes a copy and the directories above it that are empty then.
fn remove_copy(base: &Path, copy: &Path) -> anyhow::Result<()> {
    std::fs::remove_dir_all(copy)?;
    for dir in copy.ancestors().skip(1).take_while(|dir| *dir != base) {
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_well_formed_id_becomes_a_path() {
        let container: ContainerPath = "my-app/api/db".parse().unwrap();
        let id = volume_id(&container, 2, "data");
        assert_eq!(id.0, "my-app/api/db/2/data");
        assert_eq!(parts(&id), Some((container, 2, "data".to_owned())));
        for bad in [
            "",
            "data",
            "../db/0/data",
            "/a/db/0/data",
            "a/db/0/..",
            "a/db/00/data",
            "a//db/0/data",
        ] {
            assert_eq!(parts(&VolumeId(bad.into())), None, "{bad}");
        }
    }

    #[test]
    fn copies_are_found_and_deleted_with_their_empty_directories() {
        let dir = tempfile::tempdir().unwrap();
        for id in ["a/db/0/data", "a/db/1/data"] {
            Store::open(&dir.path().join(id)).unwrap();
        }
        assert_eq!(copies_in(dir.path()).len(), 2);
        remove_copy(dir.path(), &dir.path().join("a/db/0/data")).unwrap();
        assert_eq!(copies_in(dir.path()), [VolumeId("a/db/1/data".into())]);
        remove_copy(dir.path(), &dir.path().join("a/db/1/data")).unwrap();
        assert!(!dir.path().join("a").exists());
    }
}
