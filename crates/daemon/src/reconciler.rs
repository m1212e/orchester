//! The node runs what is placed on it (D8.5): it compares the replicas its
//! placements name with what the runtime runs, and starts, restarts and
//! stops containers until they match.

use iroh::PublicKey;
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;
use types::{
    ContainerId, ContainerPath, ContainerRuntime, ContainerSpec, ContainerStatus, Egress, Health,
    Restart, RunSpec, RunVolume, RuntimeError, VolumeMode,
};

use crate::health::Usage;
use crate::node::Node;
use crate::node_registry::{ContainerReport, NodeContainers};
use crate::placement::Placement;
use crate::probes::{self, Check};
use crate::rollout::{self, NodeRollout, Progress, ReplicaVersion, Version};

/// How often the node compares what runs with what is placed on it.
const RECONCILE_EVERY: Duration = Duration::from_secs(1);
/// How often the node rewrites its `status/` report without a change.
const REPORT_EVERY: Duration = Duration::from_secs(30);
/// How long the node waits before it tries again to start a replica that
/// failed to start.
const RETRY_AFTER: Duration = Duration::from_secs(10);
/// How often the node looks for replicas that exited.
const CHECK_EVERY: Duration = Duration::from_secs(2);
/// The longest the node waits before it starts a replica that keeps
/// exiting again.
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// A replica that ran this long starts over with no wait when it exits.
const SETTLED_AFTER: Duration = Duration::from_secs(600);
/// A replica without a health check that ran this long counts as ready
/// when a deployment replaces the next one.
const STEADY_AFTER: Duration = Duration::from_secs(10);
/// How long a replica that others can stand in for keeps running after its
/// name and the ports of nodes stopped leading to it: until the last ones
/// that looked it up forgot its address.
const DRAIN_FOR: Duration = Duration::from_secs(7);
/// How long containers have to end when the node left its cluster.
const STOP_WITHIN: Duration = Duration::from_secs(10);
/// How long after its start the node waits at most before it starts what it
/// ran before (see [`Recalled`]).
const RECALL_AFTER: Duration = Duration::from_secs(30);
/// How long the node has to see a majority of the members until then: by
/// that time their placements arrived.
const RECALL_SETTLES: Duration = Duration::from_secs(5);
/// How long a replica that may have moved away with its volume waits at most
/// for a sync that says so.
const MOVE_NEWS_WITHIN: Duration = Duration::from_secs(30);
/// How often the node asks for that sync.
const ASK_EVERY: Duration = Duration::from_secs(2);
/// How long a node that starts waits at most for its overlay network before
/// it starts replicas without it.
const NETWORK_WITHIN: Duration = Duration::from_secs(30);
/// How long an image pull may take.
const PULL_WITHIN: Duration = Duration::from_secs(1800);
/// How many images the node pulls at once.
const PULLS_AT_ONCE: usize = 4;

/// The label holding the fencing token a container runs under.
pub(crate) const FENCING_LABEL: &str = "orchester.fencing";
/// The label holding the hex form of [`spec_hash`].
pub(crate) const SPEC_HASH_LABEL: &str = "orchester.spec-hash";
/// The label holding the deployment's restart count.
pub(crate) const RESTARTS_LABEL: &str = "orchester.restarts";
/// The label holding what happens when the container ends.
const RESTART_LABEL: &str = "orchester.restart";
/// The label holding how long the container has to end, in seconds.
const STOP_LABEL: &str = "orchester.stop-seconds";
/// The label holding the replica's overlay address (D6.4).
pub(crate) const ADDRESS_LABEL: &str = "orchester.address";

/// A replica placed on this node: a resolved placement naming it, joined
/// with the snapshot.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DesiredReplica {
    pub container: ContainerPath,
    pub replica: u32,
    pub fencing: u64,
    pub spec: ContainerSpec,
    pub restarts: u32,
}

/// A replica the runtime runs, as its labels describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunningReplica {
    pub container: ContainerPath,
    pub replica: u32,
    pub fencing: u64,
    pub spec_hash: [u8; 32],
    pub restarts: u32,
    pub restart: Restart,
    pub stop_seconds: u32,
}

impl RunningReplica {
    fn version(&self) -> Version {
        Version {
            spec_hash: self.spec_hash,
            restarts: self.restarts,
        }
    }

    fn grace(&self) -> Duration {
        Duration::from_secs(self.stop_seconds.into())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Action {
    Start(DesiredReplica),
    Restart(DesiredReplica),
    Stop(ContainerPath, u32),
}

/// The blake3 hash of what a replica runs: the postcard `ContainerSpec`
/// without the fields it does not notice.
pub(crate) fn spec_hash(spec: &ContainerSpec) -> [u8; 32] {
    let bytes = postcard::to_stdvec(&spec.as_run()).expect("a spec always serializes");
    *blake3::hash(&bytes).as_bytes()
}

/// What to do so the runtime runs `desired`. Pure.
/// Stops come first, then starts and restarts, each by container and
/// replica.
pub(crate) fn actions(desired: &[DesiredReplica], running: &[RunningReplica]) -> Vec<Action> {
    let wanted: BTreeMap<(&ContainerPath, u32), &DesiredReplica> = desired
        .iter()
        .map(|d| ((&d.container, d.replica), d))
        .collect();
    let runs: BTreeMap<(&ContainerPath, u32), &RunningReplica> = running
        .iter()
        .map(|r| ((&r.container, r.replica), r))
        .collect();
    let mut stops = Vec::new();
    let mut starts = Vec::new();
    for ((container, replica), running) in &runs {
        match wanted.get(&(*container, *replica)) {
            None => stops.push(Action::Stop((*container).clone(), *replica)),
            // It moved away and back: what runs here is from before.
            Some(desired) if desired.fencing > running.fencing => {
                stops.push(Action::Stop((*container).clone(), *replica));
                starts.push(Action::Start((*desired).clone()));
            }
            Some(desired)
                if spec_hash(&desired.spec) != running.spec_hash
                    || desired.restarts != running.restarts =>
            {
                starts.push(Action::Restart((*desired).clone()));
            }
            Some(_) => {}
        }
    }
    for (key, desired) in &wanted {
        if !runs.contains_key(key) {
            starts.push(Action::Start((*desired).clone()));
        }
    }
    let key = |action: &Action| match action {
        Action::Start(d) | Action::Restart(d) => (d.container.clone(), d.replica),
        Action::Stop(container, replica) => (container.clone(), *replica),
    };
    starts.sort_by_key(key);
    stops.extend(starts);
    stops
}

/// The labels a container started for `desired` carries.
fn labels(desired: &DesiredReplica) -> BTreeMap<String, String> {
    BTreeMap::from([
        (FENCING_LABEL.to_owned(), desired.fencing.to_string()),
        (
            SPEC_HASH_LABEL.to_owned(),
            data_encoding::HEXLOWER.encode(&spec_hash(&desired.spec)),
        ),
        (RESTARTS_LABEL.to_owned(), desired.restarts.to_string()),
        (
            RESTART_LABEL.to_owned(),
            match desired.spec.restart {
                Restart::Always => "always",
                Restart::OnFailure => "on-failure",
                Restart::Never => "never",
            }
            .to_owned(),
        ),
        (STOP_LABEL.to_owned(), desired.spec.stop_seconds.to_string()),
    ])
}

/// The replica a container runs, read back from its id and labels.
fn running_from(id: &ContainerId, labels: &BTreeMap<String, String>) -> Option<RunningReplica> {
    let (space, name, replica) = id.parts()?;
    let fencing = labels.get(FENCING_LABEL)?.parse().ok()?;
    let restarts = labels.get(RESTARTS_LABEL)?.parse().ok()?;
    let spec_hash = data_encoding::HEXLOWER
        .decode(labels.get(SPEC_HASH_LABEL)?.as_bytes())
        .ok()?
        .try_into()
        .ok()?;
    let restart = match labels.get(RESTART_LABEL).map(String::as_str) {
        Some("on-failure") => Restart::OnFailure,
        Some("never") => Restart::Never,
        _ => Restart::Always,
    };
    let stop_seconds = labels.get(STOP_LABEL).and_then(|text| text.parse().ok());
    Some(RunningReplica {
        container: ContainerPath::new(space, name),
        replica,
        fencing,
        spec_hash,
        restarts,
        restart,
        stop_seconds: stop_seconds.unwrap_or(10),
    })
}

fn run_spec(desired: &DesiredReplica) -> RunSpec {
    let resources = desired.spec.resources.as_ref();
    RunSpec {
        space: desired.container.space.clone(),
        name: desired.container.name.clone(),
        replica: desired.replica,
        image: desired.spec.image.clone(),
        command: desired.spec.command.clone(),
        env: desired.spec.env.clone(),
        memory_mb: resources.and_then(|r| r.memory_mb),
        cpu_millicores: resources.and_then(|r| r.cpu_millicores),
        network: false,
        volumes: desired
            .spec
            .volumes
            .iter()
            .map(|volume| RunVolume {
                name: volume.name.clone(),
                target: volume.mount.clone(),
                read_only: volume.read_only,
                host_path: volume.host_path.clone(),
                replicated_gb: (volume.mode == VolumeMode::Dynamic).then(|| volume.size_gb()),
            })
            .collect(),
        files: desired.spec.files.clone(),
        config: None,
        resolv_conf: None,
        labels: labels(desired),
    }
}

fn container_id(container: &ContainerPath, replica: u32) -> ContainerId {
    ContainerId::of(&container.space, &container.name, replica)
}

fn helper_id(container: &ContainerPath, replica: u32) -> helper::protocol::HelperContainerId {
    helper::protocol::HelperContainerId {
        space: container.space.clone(),
        name: container.name.clone(),
        replica,
    }
}

type Key = (ContainerPath, u32);

/// The overlay addresses of the replicas this node runs (D6.4): each gets
/// the lowest free one from `.2` in the node's subnet, and keeps it while
/// it runs.
#[derive(Debug, Default)]
pub(crate) struct AddressBook {
    addresses: BTreeMap<Key, Ipv4Addr>,
}

impl AddressBook {
    /// The address of the replica `key` in `subnet`: the one it has, else
    /// the lowest free one; `None` when all of `.2`–`.254` are taken.
    pub(crate) fn assign(&mut self, key: &Key, subnet: [u8; 3]) -> Option<Ipv4Addr> {
        let address = |last: u8| Ipv4Addr::new(subnet[0], subnet[1], subnet[2], last);
        if let Some(&kept) = self.addresses.get(key)
            && kept.octets()[..3] == subnet
        {
            return Some(kept);
        }
        let taken: std::collections::BTreeSet<Ipv4Addr> = self
            .addresses
            .iter()
            .filter(|(other, _)| *other != key)
            .map(|(_, address)| *address)
            .collect();
        let free = (2..=254).map(address).find(|a| !taken.contains(a))?;
        self.addresses.insert(key.clone(), free);
        Some(free)
    }

    /// The replica's address, if it has one.
    pub(crate) fn get(&self, key: &Key) -> Option<Ipv4Addr> {
        self.addresses.get(key).copied()
    }

    /// Records an address read back from a running container.
    pub(crate) fn insert(&mut self, key: Key, address: Ipv4Addr) {
        self.addresses.insert(key, address);
    }

    /// Frees the replica's address once it stopped.
    pub(crate) fn release(&mut self, key: &Key) {
        self.addresses.remove(key);
    }
}

/// How long to wait before a replica that exited `before` times in a row
/// starts again.
fn backoff(before: u32) -> Duration {
    match before {
        0 => Duration::ZERO,
        n => Duration::from_secs(2u64.saturating_pow(n)).min(MAX_BACKOFF),
    }
}

/// A replica's side of the container network (D6.2).
#[derive(Clone)]
struct Attachment {
    host: Arc<dyn crate::net::host::NetHost>,
    firewall: Arc<crate::net::firewall::Firewall>,
    /// The node's address, the containers' gateway.
    gateway: Ipv4Addr,
    address: Ipv4Addr,
    v6_prefix: std::net::Ipv6Addr,
}

impl Attachment {
    /// Makes the replica's network namespace, or makes it again.
    async fn connect(&self, key: &Key) -> Result<(), RuntimeError> {
        let v6 = |v4| crate::net::v6::mirror(self.v6_prefix, v4);
        self.host
            .container_network(
                &helper_id(&key.0, key.1),
                self.address,
                self.gateway,
                v6(self.address),
                v6(self.gateway),
            )
            .await
            .map(|_| ())
            .map_err(|e| RuntimeError::Other(format!("{e:#}")))
    }

    /// Puts the firewall rules for the replica in place.
    async fn guard(&self, key: &Key, spec: &ContainerSpec) -> Result<(), RuntimeError> {
        if let Some(trouble) = self.firewall.port_trouble(&key.0, &spec.ports).await {
            return Err(RuntimeError::Other(trouble));
        }
        let local = crate::net::firewall::Local {
            path: key.0.clone(),
            egress: spec.egress.clone(),
            ports: spec.ports.clone(),
        };
        self.firewall
            .admit(self.address, local)
            .await
            .map_err(|e| RuntimeError::Other(format!("could not apply the firewall rules: {e:#}")))
    }
}

/// A replica being started, in a task of its own: a slow image pull must
/// not hold up the others.
struct Starting {
    task: tokio::task::Id,
    /// What it will run as.
    replica: RunningReplica,
    /// How to tell whether it works.
    health: Option<Health>,
    /// Ends it while it still pulls the image or waits for connections to
    /// go elsewhere.
    cancel: Arc<Notify>,
    /// Whether what it replaces is about to end.
    leaving: Leaving,
}

/// Tells the reconciler that a replica is about to end, so that it reports
/// so and no new connection leads there.
#[derive(Clone, Default)]
struct Leaving {
    leaves: Arc<AtomicBool>,
    tell: Arc<Notify>,
}

impl Leaving {
    async fn drain(&self) {
        self.leaves.store(true, Ordering::Relaxed);
        self.tell.notify_one();
        tokio::time::sleep(DRAIN_FOR).await;
    }
}

/// How a task ended.
enum Ended {
    Started(Started),
    Stopped(Key, Result<(), RuntimeError>),
}

/// How a task that starts a replica ended.
struct Started {
    key: Key,
    /// Whether what ran before it is gone.
    replaced: bool,
    result: Result<(), StartError>,
}

enum StartError {
    /// The replica is not wanted (like this) any more.
    Cancelled,
    Failed(String),
}

impl From<RuntimeError> for StartError {
    fn from(e: RuntimeError) -> Self {
        Self::Failed(e.to_string())
    }
}

/// What the node remembers about a replica that exited.
#[derive(Debug, Clone)]
struct Exits {
    /// How often it exited without settling in between.
    count: u32,
    /// When it last started.
    started: Instant,
    /// While it is down or does not work: when to start it again.
    again: Option<Instant>,
    /// When it last exited.
    exited: Option<Instant>,
}

impl Exits {
    fn started(now: Instant) -> Self {
        Self {
            count: 0,
            started: now,
            again: None,
            exited: None,
        }
    }

    /// Plans the next start; returns how long that takes.
    fn plan(&mut self, now: Instant) -> Duration {
        if self.started.elapsed() >= SETTLED_AFTER {
            self.count = 0;
        }
        let wait = backoff(self.count);
        self.count = self.count.saturating_add(1);
        self.again = Some(now + wait);
        self.exited = Some(now);
        wait
    }
}

/// The placements this node knew when it started. While it was down the
/// others may have moved them, and started them elsewhere: it starts none
/// of them before it could learn that. New placements do not wait.
struct Recalled {
    placements: BTreeSet<(Key, u64)>,
    since: Instant,
    /// Since when it sees a majority of the members.
    majority_since: Option<Instant>,
}

/// Whether the node may start what it ran before: at once when it is the
/// only member, else once it saw a majority for a while. A node that sees
/// none waits only so long: its containers matter more than a second copy.
fn may_recall(alone: bool, saw_majority_for: Option<Duration>, waited: Duration) -> bool {
    alone || saw_majority_for.is_some_and(|seen| seen >= RECALL_SETTLES) || waited >= RECALL_AFTER
}

/// What this node knows about where the replicas belong.
struct MoveNews {
    alone: bool,
    /// When the last sync that succeeded had started.
    last_sync: Option<Instant>,
    /// The replicas with a placement whose content is not here.
    missing: BTreeSet<Key>,
}

impl MoveNews {
    /// Whether a replica that went down at `down` may be on another node
    /// that took its replicated volume over, which this node, cut off
    /// meanwhile, does not know yet. Starting it here would take the volume
    /// back from there.
    fn may_have_moved(&self, key: &Key, down: Instant, now: Instant) -> bool {
        !self.alone
            && now.saturating_duration_since(down) < MOVE_NEWS_WITHIN
            && (self.missing.contains(key) || self.last_sync.is_none_or(|sync| sync < down))
    }
}

/// Whether the node should not start replicas yet, `running_for` after its
/// start: one without an overlay address starts again once there is one.
fn waits_for_network(has_network: bool, is_up: bool, running_for: Duration) -> bool {
    has_network && !is_up && running_for < NETWORK_WITHIN
}

/// What the reconciling task keeps between rounds.
struct Reconciler {
    began: Instant,
    /// When it last asked for a sync, to learn what moved away.
    asked: Option<Instant>,
    /// `None` before the first round.
    recalled: Option<Recalled>,
    node: Node,
    own_id: PublicKey,
    running: BTreeMap<Key, RunningReplica>,
    /// Replicas being started, or started again.
    starting: BTreeMap<Key, Starting>,
    /// Replicas being stopped, by the task that does it.
    stopping: BTreeMap<Key, tokio::task::Id>,
    tasks: JoinSet<Ended>,
    /// The health checks of the running replicas.
    checks: BTreeMap<Key, Check>,
    /// The answers awaited, and when their replica started.
    asks: JoinSet<(Key, Instant, Result<(), String>)>,
    /// Replicas that ended and stay so, and whether they did their job.
    ended: BTreeMap<Key, bool>,
    /// Jobs that were not running when the daemon started, and of which it
    /// cannot tell that they did their job.
    interrupted: BTreeSet<Key>,
    /// Replicas that keep their version until another has the new one.
    waiting: BTreeMap<Key, u32>,
    /// Woken when a replica is about to end.
    leaving: Arc<Notify>,
    last_rollout: Option<(NodeRollout, Instant)>,
    pulls: Arc<Semaphore>,
    /// Replicas that failed to start, why, when to try again, and as what
    /// they were to run: a corrected deployment does not wait.
    failed: BTreeMap<Key, (String, Instant, RunningReplica)>,
    exits: BTreeMap<Key, Exits>,
    last_check: Option<Instant>,
    last_report: Option<Instant>,
    /// The running replicas' overlay addresses (D6.4).
    addresses: AddressBook,
    /// Whether the firewall knows what ran before the daemon started.
    guarded: bool,
}

/// Runs what is placed on this node: rebuilds what runs from the runtime's
/// list, then reconciles every second and reports in `status/<id>` after
/// every change and every 30 s.
pub(crate) async fn run(node: Node) {
    let own_id = match node.registry.own_id() {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "cannot run containers without a node id");
            return;
        }
    };
    let mut reconciler = Reconciler {
        began: Instant::now(),
        asked: None,
        recalled: None,
        node,
        own_id,
        running: BTreeMap::new(),
        starting: BTreeMap::new(),
        stopping: BTreeMap::new(),
        tasks: JoinSet::new(),
        checks: BTreeMap::new(),
        asks: JoinSet::new(),
        ended: BTreeMap::new(),
        interrupted: BTreeSet::new(),
        waiting: BTreeMap::new(),
        leaving: Arc::default(),
        last_rollout: None,
        pulls: Arc::new(Semaphore::new(PULLS_AT_ONCE)),
        failed: BTreeMap::new(),
        exits: BTreeMap::new(),
        last_check: None,
        last_report: None,
        addresses: AddressBook::default(),
        guarded: false,
    };
    reconciler.rebuild().await;
    let mut every = tokio::time::interval(RECONCILE_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = every.tick() => match reconciler.round().await {
                Ok(changed) => {
                    let due = reconciler
                        .last_report
                        .is_none_or(|last| last.elapsed() >= REPORT_EVERY);
                    if changed || due {
                        reconciler.report().await;
                    }
                    reconciler.report_rollout().await;
                }
                Err(e) => tracing::warn!(error = %e, "could not reconcile the containers"),
            },
            Some(ended) = reconciler.tasks.join_next_with_id() => {
                match ended {
                    Ok((_, Ended::Started(started))) => reconciler.finish(started).await,
                    Ok((_, Ended::Stopped(key, result))) => reconciler.stopped(key, result).await,
                    Err(e) => {
                        tracing::error!(error = %e, "a task that starts or stops a replica failed");
                        let id = e.id();
                        reconciler.starting.retain(|_, starting| starting.task != id);
                        reconciler.stopping.retain(|_, task| *task != id);
                    }
                }
                reconciler.report().await;
            }
            Some(answered) = reconciler.asks.join_next() => {
                let changed = match answered {
                    Ok((key, since, answer)) => reconciler.answered(&key, since, answer),
                    Err(e) => {
                        tracing::error!(error = %e, "a health check failed to run");
                        false
                    }
                };
                if changed {
                    reconciler.report().await;
                    reconciler.report_rollout().await;
                }
            }
            () = reconciler.leaving.clone().notified_owned() => reconciler.report().await,
        }
    }
}

/// Stops and deletes every container orchester runs on this machine: it
/// was removed from the cluster, so nothing is placed on it any more.
pub(crate) async fn stop_everything(
    runtime: &dyn ContainerRuntime,
    net_host: Option<&dyn crate::net::host::NetHost>,
) {
    let listed = match runtime.list_containers().await {
        Ok(listed) => listed,
        Err(e) => {
            tracing::warn!(error = %e, "could not list the containers to stop them");
            return;
        }
    };
    let stops = listed.into_iter().map(|container| async move {
        let _ = runtime.stop_container(&container.id, STOP_WITHIN).await;
        if let Err(e) = runtime.delete_container(&container.id).await {
            tracing::warn!(id = %container.id.0, error = %e, "could not delete a container");
        }
        if let (Some(host), Some((space, name, replica))) = (net_host, container.id.parts()) {
            let id = helper_id(&ContainerPath::new(space, name), replica);
            let _ = host.delete_container_network(&id).await;
        }
    });
    n0_future::join_all(stops).await;
}

/// What a replica that starts replaces.
struct Replaces {
    grace: Duration,
    /// Set if others take over its connections first.
    drains: Option<Leaving>,
}

/// Brings `desired` up: pulls its image, stops what it replaces, and
/// creates and starts it. What it replaces keeps running until the image is
/// here.
async fn bring_up(
    node: Node,
    desired: DesiredReplica,
    texts: Texts,
    network: Option<Attachment>,
    replaces: Option<Replaces>,
    pulls: Arc<Semaphore>,
    cancel: Arc<Notify>,
) -> Started {
    let key = (desired.container.clone(), desired.replica);
    let id = container_id(&desired.container, desired.replica);
    let mut replaced = false;
    let result = async {
        {
            let _pulling = node.own_work.begin();
            let pull = async {
                let _turn = pulls
                    .acquire()
                    .await
                    .expect("the semaphore is never closed");
                let image = &desired.spec.image;
                let pull = match &texts.credentials {
                    Some(credentials) => node.runtime.pull_private_image(
                        image,
                        &desired.container.space,
                        credentials,
                    ),
                    None => node.runtime.pull_image(image),
                };
                tokio::time::timeout(PULL_WITHIN, pull)
                    .await
                    .map_err(|_| {
                        RuntimeError::Other(format!(
                            "pulling {} took longer than {} min",
                            desired.spec.image,
                            PULL_WITHIN.as_secs() / 60
                        ))
                    })?
                    .map_err(|e| with_hint(e, image, texts.credentials.is_some()))
            };
            tokio::select! {
                pulled = pull => pulled?,
                () = cancel.notified() => return Err(StartError::Cancelled),
            }
        }
        if let Some(replaces) = replaces {
            if let Some(leaving) = replaces.drains {
                tokio::select! {
                    () = leaving.drain() => {}
                    () = cancel.notified() => return Err(StartError::Cancelled),
                }
            }
            stop_and_delete(&node, &id, replaces.grace).await?;
            replaced = true;
        }
        crate::volumes::check_modes(&node, &desired.container, desired.replica, &desired.spec)
            .await
            .map_err(|e| StartError::Failed(format!("{e:#}")))?;
        let mut spec = run_spec(&desired);
        // The values of secrets go only into what the runtime gets.
        spec.env = plain(&texts.env);
        spec.files = plain(&texts.files);
        crate::ingress::attach(&node, &desired.container, &desired.spec, &mut spec)
            .await
            .map_err(|e| StartError::Failed(format!("{e:#}")))?;
        if let Some(network) = &network {
            network.connect(&key).await?;
            spec.network = true;
            // The node's resolver answers on its address (D11.2).
            spec.resolv_conf = Some(crate::dns::zone::resolv_conf(
                network.gateway,
                &desired.container.space,
            ));
            spec.labels
                .insert(ADDRESS_LABEL.to_owned(), network.address.to_string());
        }
        let made = async {
            node.runtime.create_container(&id, &spec).await?;
            // Never a moment without its rules (D6.5).
            if let Some(network) = &network {
                network.guard(&key, &desired.spec).await?;
            }
            node.runtime.start_container(&id).await
        }
        .await;
        if made.is_err() {
            // What was made of it goes, so the next try starts afresh.
            let _ = node.runtime.delete_container(&id).await;
            replaced = true;
        }
        Ok(made?)
    }
    .await;
    Started {
        key,
        replaced,
        result,
    }
}

/// Says how to log in, if a pull failed because nobody did.
fn with_hint(error: RuntimeError, image: &str, logged_in: bool) -> RuntimeError {
    let text = error.to_string();
    let refused = ["401", "403", "authorization failed", "access denied"]
        .iter()
        .any(|sign| text.contains(sign));
    if !refused {
        return error;
    }
    let registry = types::registry_of(image);
    RuntimeError::Other(match logged_in {
        true => format!(
            "{text}. Does the account of `orchester registry login {registry}` have access?"
        ),
        false => format!("{text}. If it is private: `orchester registry login {registry}`"),
    })
}

/// What a container needs from the secrets: its environment and files with
/// their placeholders resolved, and what its image is pulled with.
struct Texts {
    credentials: Option<types::RegistryCredentials>,
    env: BTreeMap<String, zeroize::Zeroizing<String>>,
    files: BTreeMap<String, zeroize::Zeroizing<String>>,
}

fn plain(texts: &BTreeMap<String, zeroize::Zeroizing<String>>) -> BTreeMap<String, String> {
    texts
        .iter()
        .map(|(name, value)| (name.clone(), value.as_str().to_owned()))
        .collect()
}

/// Starts a replica that exited again, as it is: with what it wrote and
/// its log, and without asking the registry for its image. One that does
/// not work is stopped first.
async fn bring_back(node: Node, key: Key, network: Option<Attachment>, grace: Duration) -> Started {
    let id = container_id(&key.0, key.1);
    let result = async {
        node.runtime.stop_container(&id, grace).await?;
        // The namespace does not survive a reboot.
        if let Some(network) = &network {
            network.connect(&key).await?;
        }
        node.runtime.start_container(&id).await
    }
    .await;
    let failed = result.is_err();
    if failed {
        // Made anew on the next try.
        let _ = node.runtime.delete_container(&id).await;
    }
    Started {
        key,
        replaced: failed,
        result: result.map_err(StartError::from),
    }
}

async fn stop_and_delete(
    node: &Node,
    id: &ContainerId,
    grace: Duration,
) -> Result<(), RuntimeError> {
    tracing::info!(id = %id.0, "stopping a replica");
    if let Err(e) = node.runtime.stop_container(id, grace).await {
        tracing::debug!(id = %id.0, error = %e, "could not stop a replica; deleting it");
    }
    node.runtime.delete_container(id).await
}

impl Reconciler {
    /// Reads what runs from the runtime's labels; a container without them
    /// is stopped and deleted.
    async fn rebuild(&mut self) {
        let listed = loop {
            match self.node.runtime.list_containers().await {
                Ok(listed) => break listed,
                Err(e) => {
                    tracing::warn!(error = %e, "could not list the containers; trying again");
                    tokio::time::sleep(RETRY_AFTER).await;
                }
            }
        };
        let finished = self.finished_before().await;
        for container in listed {
            match running_from(&container.id, &container.labels) {
                Some(running) => {
                    let key = (running.container.clone(), running.replica);
                    if let Some(address) = container
                        .labels
                        .get(ADDRESS_LABEL)
                        .and_then(|a| a.parse().ok())
                    {
                        self.addresses.insert(key.clone(), address);
                    }
                    if running.restart == Restart::OnFailure
                        && container.status != ContainerStatus::Running
                        && !finished.contains(&(key.clone(), running.version()))
                    {
                        self.interrupted.insert(key.clone());
                    }
                    self.running.insert(key, running);
                }
                None => {
                    tracing::info!(id = %container.id.0, "removing a container without orchester's labels");
                    if let Err(e) = stop_and_delete(&self.node, &container.id, STOP_WITHIN).await {
                        tracing::warn!(id = %container.id.0, error = %e, "could not delete a container");
                    }
                }
            }
        }
    }

    /// The jobs that did what they had to, as this node reported before the
    /// daemon stopped.
    async fn finished_before(&self) -> BTreeSet<(Key, Version)> {
        let reports = match self.node.registry.reports::<NodeRollout>().await {
            Ok(reports) => reports,
            Err(e) => {
                tracing::warn!(error = %e, "could not read which jobs finished");
                return BTreeSet::new();
            }
        };
        reports
            .get(&self.own_id)
            .into_iter()
            .flat_map(|report| &report.replicas)
            .filter(|replica| replica.progress == Progress::Finished)
            .map(|r| ((r.container.clone(), r.replica), r.version))
            .collect()
    }

    /// The replicas the placements put on this node, joined with the
    /// snapshot.
    fn desired(&self, placements: &[Placement]) -> Vec<DesiredReplica> {
        let snapshot = self.node.state.snapshot();
        let containers: BTreeMap<ContainerPath, (&ContainerSpec, u32)> = snapshot
            .deployments
            .values()
            .flat_map(|deployment| {
                deployment
                    .containers
                    .iter()
                    .map(|c| (c.path(), (&c.spec, deployment.restarts)))
            })
            .collect();
        placements
            .iter()
            .filter(|placement| placement.node_id() == Some(self.own_id))
            .filter_map(|placement| {
                let (spec, restarts) = containers.get(&placement.container)?;
                (placement.replica < spec.replicas).then(|| DesiredReplica {
                    container: placement.container.clone(),
                    replica: placement.replica,
                    fencing: placement.fencing,
                    spec: (*spec).clone(),
                    restarts: *restarts,
                })
            })
            .collect()
    }

    /// The node's overlay address, once `orch0` is up (D6.2).
    fn gateway(&self) -> Option<Ipv4Addr> {
        self.node.net_host.as_ref()?;
        *self.node.tun.borrow()
    }

    /// The replica's side of the network at `address`, while there is one.
    fn attachment(&self, address: Ipv4Addr) -> Option<Attachment> {
        Some(Attachment {
            host: self.node.net_host.clone()?,
            firewall: self.node.firewall.clone()?,
            gateway: self.gateway()?,
            address,
            v6_prefix: self.node.v6_prefix,
        })
    }

    /// One round; returns whether anything changed.
    async fn round(&mut self) -> anyhow::Result<bool> {
        // Before the placements are read, so they are at least as new.
        let news = self.move_news().await?;
        let placements = self.node.placements.all().await?;
        let desired = self.desired(&placements);
        self.begin_guarding(&desired);
        self.check_recalled(&desired).await?;
        let mut changed = self.check_exits().await;
        self.ask_after_health(&desired);

        // Replicas started before the network was up, or in a subnet this
        // node lost (D6.1), start again with an address in its subnet.
        if let Some(gateway) = self.gateway() {
            let misfits: Vec<Key> = self
                .running
                .keys()
                .filter(|key| !self.is_busy(key))
                .filter(|key| {
                    self.addresses
                        .get(key)
                        .is_none_or(|address| address.octets()[..3] != gateway.octets()[..3])
                })
                .cloned()
                .collect();
            for (container, replica) in &misfits {
                tracing::info!(%container, replica, "restarting a replica to give it an overlay address");
            }
            changed |= !misfits.is_empty();
            self.stop(misfits, |_| false);
        }

        // What is being started but is not wanted any more, or not so.
        for (key, starting) in &self.starting {
            let wanted = desired
                .iter()
                .find(|d| d.container == key.0 && d.replica == key.1)
                .is_some_and(|d| running_as(d) == starting.replica);
            if !wanted {
                starting.cancel.notify_one();
            }
        }

        let running: Vec<RunningReplica> = self.running.values().cloned().collect();
        let mut stops = Vec::new();
        let mut starts = Vec::new();
        let mut updates = Vec::new();
        for action in actions(&desired, &running) {
            match action {
                Action::Stop(container, replica) => stops.push((container, replica)),
                Action::Start(desired) => starts.push(desired),
                Action::Restart(desired) => updates.push(desired),
            }
        }
        let waiting = self.hold_back(&mut updates, &placements).await?;
        changed |= waiting != self.waiting;
        self.waiting = waiting;
        starts.extend(updates);
        // A replica is left alone until the task that works on it ends.
        stops.retain(|key| !self.is_busy(key));
        changed |= !stops.is_empty();
        let deployed: BTreeMap<ContainerPath, u32> = self
            .node
            .state
            .snapshot()
            .deployments
            .values()
            .flat_map(|deployment| &deployment.containers)
            .map(|c| (c.path(), c.spec.replicas))
            .collect();
        self.stop(stops, |(container, replica)| {
            let others = |replicas: &u32| *replicas > u32::from(replica < replicas);
            deployed.get(container).is_some_and(others)
        });
        let now = Instant::now();
        // The replicas down with a replicated volume, and since when.
        let down: BTreeMap<Key, Instant> = desired
            .iter()
            .filter(|desired| desired.spec.has_replicated_volume())
            .filter_map(|desired| {
                let key = (desired.container.clone(), desired.replica);
                let exited = self.exits.get(&key).and_then(|exits| exits.exited);
                let failed = self
                    .failed
                    .get(&key)
                    .and_then(|(_, retry, _)| retry.checked_sub(RETRY_AFTER));
                Some((key, exited.max(failed)?))
            })
            .collect();
        let moved: BTreeSet<Key> = down
            .iter()
            .filter(|(key, since)| news.may_have_moved(key, **since, now))
            .map(|(key, _)| key.clone())
            .collect();
        let no_network = waits_for_network(
            self.node.net_host.is_some(),
            self.gateway().is_some(),
            self.began.elapsed(),
        );
        for desired in &starts {
            let key = (desired.container.clone(), desired.replica);
            let waits = no_network
                || self.is_recalled(&key, desired.fencing)
                || moved.contains(&key)
                || self.is_busy(&key)
                || self
                    .failed
                    .get(&key)
                    .is_some_and(|(_, retry, tried)| *retry > now && *tried == running_as(desired));
            if !waits {
                changed |= self.start(desired);
            }
        }
        self.start_exited_again(now, &moved);
        self.ask_for_news(&moved, now).await;

        // Forget what is not placed here any more.
        let before = self.failed.len();
        let placed = |(container, replica): &Key| {
            desired
                .iter()
                .any(|d| d.container == *container && d.replica == *replica)
        };
        self.failed.retain(|key, _| placed(key));
        let stays = |key: &Key| placed(key) && self.running.contains_key(key);
        self.exits.retain(|key, _| stays(key));
        self.checks.retain(|key, _| stays(key));
        self.ended.retain(|key, _| stays(key));
        self.interrupted.retain(stays);
        changed |= self.failed.len() != before;
        self.count_usage(&desired);
        Ok(changed)
    }

    async fn move_news(&self) -> anyhow::Result<MoveNews> {
        let registry = &self.node.registry;
        let last_sync = registry.last_sync();
        let members = crate::health::member_ids(registry).await?;
        let missing = registry.missing_for_plans().await?;
        Ok(MoveNews {
            alone: members.iter().all(|member| *member == self.own_id),
            last_sync,
            missing: missing
                .iter()
                .filter_map(|key| crate::placement::parse_key(key))
                .collect(),
        })
    }

    /// Asks for a sync if a replica that wants to start waits for one.
    async fn ask_for_news(&mut self, moved: &BTreeSet<Key>, now: Instant) {
        let asked = |at: Instant| now.duration_since(at) < ASK_EVERY;
        if moved.is_empty() || self.asked.is_some_and(asked) {
            return;
        }
        self.asked = Some(now);
        if let Err(e) = self.node.registry.start_sync(self.own_id).await {
            tracing::debug!(error = %e, "could not ask for a sync");
        }
    }

    /// Whether a task is starting or stopping the replica.
    fn is_busy(&self, key: &Key) -> bool {
        self.starting.contains_key(key) || self.stopping.contains_key(key)
    }

    /// Takes from `updates` the replicas that work and have to wait until
    /// others were replaced; returns for each of them the replica it waits
    /// for. One that does not work waits for nobody.
    async fn hold_back(
        &self,
        updates: &mut Vec<DesiredReplica>,
        placements: &[Placement],
    ) -> anyhow::Result<BTreeMap<Key, u32>> {
        let mut waiting = BTreeMap::new();
        if updates.is_empty() {
            return Ok(waiting);
        }
        let reports = self.node.registry.reports::<NodeRollout>().await?;
        let away = {
            let tracker = self
                .node
                .health
                .lock()
                .expect("tracker lock is not poisoned");
            placements
                .iter()
                .filter_map(Placement::node_id)
                .filter(|node| {
                    tracker.liveness(*node) == types::Liveness::Dead || tracker.is_asleep(*node)
                })
                .collect::<BTreeSet<PublicKey>>()
        };
        updates.retain(|desired| {
            let key = (desired.container.clone(), desired.replica);
            if !self.is_working(&key) {
                return true;
            }
            let blocker = rollout::waits_for(
                &desired.container,
                desired.replica,
                running_as(desired).version(),
                desired.spec.parallel_updates,
                placements,
                &reports,
                |node| away.contains(&node),
            );
            if let Some(blocker) = blocker {
                waiting.insert(key, blocker);
            }
            blocker.is_none()
        });
        Ok(waiting)
    }

    /// Whether nothing is known against a running replica.
    fn is_working(&self, key: &Key) -> bool {
        let falls_over = self.exits.get(key).is_some_and(|exits| {
            exits.again.is_some() || (exits.count > 0 && exits.started.elapsed() < STEADY_AFTER)
        });
        self.running.contains_key(key)
            && !falls_over
            && !self.ended.contains_key(key)
            && self
                .checks
                .get(key)
                .is_none_or(|check| check.state == probes::State::Healthy)
    }

    /// Asks the replicas whose turn it is whether they work.
    fn ask_after_health(&mut self, desired: &[DesiredReplica]) {
        let now = Instant::now();
        for desired in desired {
            let key = (desired.container.clone(), desired.replica);
            if self.is_busy(&key) || self.ended.contains_key(&key) {
                continue;
            }
            // A replica that waits for its update is checked as before: the
            // new check may ask for what only the new version has.
            if self.running.get(&key) != Some(&running_as(desired)) {
                continue;
            }
            match (
                desired.spec.health().ok().flatten(),
                self.checks.get_mut(&key),
            ) {
                (Some(health), Some(check)) => check.health = health,
                (Some(health), None) => {
                    self.checks.insert(key, Check::running(health, now));
                }
                (None, _) => {
                    self.checks.remove(&key);
                }
            }
        }
        for (key, check) in &mut self.checks {
            let down = self
                .exits
                .get(key)
                .is_some_and(|exits| exits.again.is_some())
                && check.state != probes::State::Unhealthy;
            let busy = self.starting.contains_key(key) || self.stopping.contains_key(key);
            if down || busy || !check.due(now) {
                continue;
            }
            let (node, key, health, since) = (
                self.node.clone(),
                key.clone(),
                check.health.clone(),
                check.since,
            );
            let address = self.addresses.get(&key);
            self.asks.spawn(async move {
                let id = container_id(&key.0, key.1);
                let answer = probes::ask(node.runtime.as_ref(), &id, address, &health).await;
                (key, since, answer)
            });
        }
    }

    /// Notes the answer of a replica that started at `since`; returns
    /// whether that changed how it is.
    fn answered(&mut self, key: &Key, since: Instant, answer: Result<(), String>) -> bool {
        let now = Instant::now();
        let Some(check) = self
            .checks
            .get_mut(key)
            .filter(|check| check.since == since)
        else {
            return false;
        };
        let changed = check.answered(answer, now);
        let (state, restart) = (check.state, check.health.restart);
        let trouble = check.trouble.clone().unwrap_or_default();
        if self.starting.contains_key(key) || self.stopping.contains_key(key) {
            return changed;
        }
        let exits = self
            .exits
            .entry(key.clone())
            .or_insert_with(|| Exits::started(now));
        match state {
            probes::State::Unhealthy if restart && exits.again.is_none() => {
                let wait = exits.plan(now);
                tracing::warn!(container = %key.0, replica = key.1, error = %trouble, again_in_secs = wait.as_secs(), "a replica does not work");
            }
            // It works again before its restart was due.
            probes::State::Healthy if changed => exits.again = None,
            _ => {}
        }
        changed
    }

    /// Remembers in the first round what is placed here, and forgets it
    /// once [`may_recall`] allows it.
    async fn check_recalled(&mut self, desired: &[DesiredReplica]) -> anyhow::Result<()> {
        let recalled = self.recalled.get_or_insert_with(|| Recalled {
            placements: desired
                .iter()
                .map(|d| ((d.container.clone(), d.replica), d.fencing))
                .chain(
                    self.running
                        .iter()
                        .map(|(key, running)| (key.clone(), running.fencing)),
                )
                .collect(),
            since: Instant::now(),
            majority_since: None,
        });
        if recalled.placements.is_empty() {
            return Ok(());
        }
        if !self.node.sees_majority().await? {
            recalled.majority_since = None;
        } else if recalled.majority_since.is_none() {
            recalled.majority_since = Some(Instant::now());
        }
        let members = crate::health::member_ids(&self.node.registry).await?;
        if may_recall(
            members.iter().all(|member| *member == self.own_id),
            recalled.majority_since.map(|since| since.elapsed()),
            recalled.since.elapsed(),
        ) {
            recalled.placements.clear();
        }
        Ok(())
    }

    /// Whether the replica was placed here under `fencing` when the node
    /// started, and the node cannot tell yet whether it still is.
    fn is_recalled(&self, key: &Key, fencing: u64) -> bool {
        self.recalled.as_ref().is_some_and(|recalled| {
            recalled
                .placements
                .iter()
                .any(|(known, under)| known == key && *under == fencing)
        })
    }

    /// Tells the firewall what ran before the daemon started, once. A
    /// container whose deployment changed meanwhile is restarted soon;
    /// until then it reaches the overlay only.
    fn begin_guarding(&mut self, desired: &[DesiredReplica]) {
        if std::mem::replace(&mut self.guarded, true) {
            return;
        }
        let Some(firewall) = &self.node.firewall else {
            return;
        };
        let local = self
            .running
            .iter()
            .filter_map(|(key, running)| {
                let spec = desired
                    .iter()
                    .find(|d| d.container == key.0 && d.replica == key.1)
                    .filter(|d| spec_hash(&d.spec) == running.spec_hash)
                    .map(|d| &d.spec);
                let local = crate::net::firewall::Local {
                    path: key.0.clone(),
                    egress: spec.map_or(Egress::Overlay, |spec| spec.egress.clone()),
                    ports: spec.map(|spec| spec.ports.clone()).unwrap_or_default(),
                };
                Some((self.addresses.get(key)?, local))
            })
            .collect();
        firewall.begin(local);
    }

    /// Looks every 5 s which replicas exited and plans when they start
    /// again; returns whether one did.
    async fn check_exits(&mut self) -> bool {
        if self.running.is_empty()
            || self
                .last_check
                .is_some_and(|last| last.elapsed() < CHECK_EVERY)
        {
            return false;
        }
        self.last_check = Some(Instant::now());
        let listed = match self.node.runtime.list_containers().await {
            Ok(listed) => listed,
            Err(e) => {
                tracing::warn!(error = %e, "could not list the containers");
                return false;
            }
        };
        let statuses: BTreeMap<String, ContainerStatus> =
            listed.into_iter().map(|c| (c.id.0, c.status)).collect();
        let mut changed = false;
        let mut lost = Vec::new();
        for (key, running) in &self.running {
            if self.starting.contains_key(key)
                || self.stopping.contains_key(key)
                || self.ended.contains_key(key)
            {
                continue;
            }
            let id = container_id(&key.0, key.1);
            match statuses.get(&id.0) {
                Some(status @ (ContainerStatus::Stopped | ContainerStatus::Failed)) => {
                    let did_its_job = *status == ContainerStatus::Stopped;
                    let stays = match running.restart {
                        Restart::Always => false,
                        Restart::OnFailure => did_its_job && !self.interrupted.contains(key),
                        Restart::Never => true,
                    };
                    if stays {
                        tracing::info!(id = %id.0, ?status, "a replica ended");
                        self.ended.insert(key.clone(), did_its_job);
                        self.checks.remove(key);
                        changed = true;
                        continue;
                    }
                    let now = Instant::now();
                    let exits = self
                        .exits
                        .entry(key.clone())
                        .or_insert_with(|| Exits::started(now));
                    // Its failed checks are over with the process.
                    if let Some(check) = self.checks.get_mut(key) {
                        *check = Check::starting(check.health.clone(), now);
                    }
                    if exits.again.is_some() {
                        continue;
                    }
                    let wait = exits.plan(now);
                    tracing::warn!(id = %id.0, ?status, again_in_secs = wait.as_secs(), "a replica exited");
                    changed = true;
                }
                Some(_) => {}
                None => {
                    tracing::warn!(id = %id.0, "a replica is gone from the runtime");
                    lost.push(key.clone());
                }
            }
        }
        for key in lost {
            self.forget(&key).await;
            changed = true;
        }
        changed
    }

    /// Starts the exited replicas whose wait is over.
    fn start_exited_again(&mut self, now: Instant, moved: &BTreeSet<Key>) {
        let due: Vec<Key> = self
            .exits
            .iter()
            .filter(|(key, exits)| {
                exits.again.is_some_and(|again| again <= now)
                    && self
                        .running
                        .get(*key)
                        .is_some_and(|running| !self.is_recalled(key, running.fencing))
                    && !self.is_busy(key)
                    && !moved.contains(*key)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in due {
            let network = match self.addresses.get(&key) {
                Some(address) => match self.attachment(address) {
                    Some(network) => Some(network),
                    // It needs the network, which is not up yet.
                    None => continue,
                },
                None => None,
            };
            tracing::info!(container = %key.0, replica = key.1, "starting an exited replica again");
            let replica = self.running[&key].clone();
            let health = self.checks.get(&key).map(|check| check.health.clone());
            let work = bring_back(self.node.clone(), key.clone(), network, replica.grace());
            let task = self.tasks.spawn(async { Ended::Started(work.await) }).id();
            self.starting.insert(
                key,
                Starting {
                    task,
                    replica,
                    health,
                    cancel: Arc::default(),
                    leaving: Leaving::default(),
                },
            );
        }
    }

    /// Starts `desired` in a task of its own, in place of what runs under
    /// its key; returns whether that changed what the node reports.
    fn start(&mut self, desired: &DesiredReplica) -> bool {
        let key = (desired.container.clone(), desired.replica);
        let id = container_id(&desired.container, desired.replica);
        // Secret placeholders resolve against the replica's space (D13.1).
        let texts = match self.texts(desired) {
            Ok(texts) => texts,
            Err(message) => return self.failed_to_start(key, message, running_as(desired)),
        };
        let network = match self.gateway() {
            Some(gateway) => {
                let subnet = gateway.octets();
                match self
                    .addresses
                    .assign(&key, [subnet[0], subnet[1], subnet[2]])
                {
                    Some(address) => self.attachment(address),
                    None => {
                        let message = "every address of this node's subnet is taken".to_owned();
                        return self.failed_to_start(key, message, running_as(desired));
                    }
                }
            }
            None => None,
        };
        tracing::info!(id = %id.0, fencing = desired.fencing, "starting a replica");
        let cancel = Arc::new(Notify::new());
        let leaving = Leaving {
            tell: self.leaving.clone(),
            ..Leaving::default()
        };
        let replaces = self.running.get(&key).map(|running| Replaces {
            grace: running.grace(),
            drains: (desired.spec.replicas > 1
                && self.addresses.get(&key).is_some()
                && self.is_working(&key))
            .then(|| leaving.clone()),
        });
        let work = bring_up(
            self.node.clone(),
            desired.clone(),
            texts,
            network,
            replaces,
            self.pulls.clone(),
            cancel.clone(),
        );
        let task = self.tasks.spawn(async { Ended::Started(work.await) }).id();
        self.starting.insert(
            key,
            Starting {
                task,
                replica: running_as(desired),
                health: desired.spec.health().ok().flatten(),
                cancel,
                leaving,
            },
        );
        false
    }

    fn failed_to_start(&mut self, key: Key, message: String, tried: RunningReplica) -> bool {
        tracing::warn!(container = %key.0, replica = key.1, error = %message, "could not start a replica");
        self.failed
            .insert(key, (message, Instant::now() + RETRY_AFTER, tried));
        true
    }

    /// Records how starting a replica ended.
    async fn finish(&mut self, started: Started) {
        let Started {
            key,
            replaced,
            result,
        } = started;
        let Some(starting) = self.starting.remove(&key) else {
            return;
        };
        match result {
            Ok(()) => {
                self.failed.remove(&key);
                let now = Instant::now();
                match self.exits.get_mut(&key) {
                    // Started again as it was: the count goes on.
                    Some(exits) if self.running.get(&key) == Some(&starting.replica) => {
                        exits.started = now;
                        exits.again = None;
                    }
                    _ => {
                        self.exits.insert(key.clone(), Exits::started(now));
                    }
                }
                self.ended.remove(&key);
                self.interrupted.remove(&key);
                match starting.health {
                    Some(health) => {
                        self.checks
                            .insert(key.clone(), Check::starting(health, now));
                    }
                    None => {
                        self.checks.remove(&key);
                    }
                }
                self.running.insert(key, starting.replica);
            }
            Err(error) => {
                if replaced || !self.running.contains_key(&key) {
                    self.forget(&key).await;
                }
                if let StartError::Failed(message) = error {
                    self.failed_to_start(key, message, starting.replica);
                }
            }
        }
    }

    /// The replica's environment and files with their secret placeholders
    /// resolved, or why it cannot start (the text never holds a value).
    fn texts(&self, desired: &DesiredReplica) -> Result<Texts, String> {
        let snapshot = self.node.state.snapshot();
        let secrets = &self.node.secrets;
        // A secret the snapshot holds that this node cannot decrypt (yet).
        let undecryptable = std::cell::Cell::new(false);
        let decrypt = |path: &types::SecretPath| {
            let value = secrets.decrypt(snapshot.secrets.get(path)?).ok();
            undecryptable.set(undecryptable.get() || value.is_none());
            value
        };
        let resolve =
            |texts| crate::placeholders::resolve(texts, &desired.container.space, decrypt);
        let resolved = resolve(&desired.spec.env).and_then(|env| {
            let files = resolve(&desired.spec.files)?;
            Ok(Texts {
                credentials: crate::placeholders::credentials_for(
                    &desired.spec.image,
                    &desired.container.space,
                    decrypt,
                ),
                env,
                files,
            })
        });
        resolved.map_err(|e| match e {
            crate::placeholders::PlaceholderError::Unknown { name } if undecryptable.get() => {
                format!("this node cannot decrypt secret {name} yet")
            }
            e => e.to_string(),
        })
    }

    /// Stops and deletes replicas, each in a task of its own: it may take a
    /// while. `others` says whether other replicas take over what a replica
    /// does, which gets time to end its connections then.
    fn stop(&mut self, keys: Vec<Key>, others: impl Fn(&Key) -> bool) {
        for key in keys {
            let Some(running) = self.running.get(&key) else {
                continue;
            };
            let drains =
                self.addresses.get(&key).is_some() && self.is_working(&key) && others(&key);
            let (node, grace) = (self.node.clone(), running.grace());
            let stopped = key.clone();
            let task = self.tasks.spawn(async move {
                if drains {
                    tokio::time::sleep(DRAIN_FOR).await;
                }
                let id = container_id(&stopped.0, stopped.1);
                let result = stop_and_delete(&node, &id, grace).await;
                Ended::Stopped(stopped, result)
            });
            self.stopping.insert(key, task.id());
        }
    }

    /// Records how stopping a replica ended.
    async fn stopped(&mut self, key: Key, result: Result<(), RuntimeError>) {
        self.stopping.remove(&key);
        match result {
            Ok(()) => self.forget(&key).await,
            Err(e) => {
                tracing::warn!(container = %key.0, replica = key.1, error = %e, "could not delete a replica");
            }
        }
    }

    /// Forgets a replica that is not there any more.
    async fn forget(&mut self, key: &Key) {
        self.running.remove(key);
        self.exits.remove(key);
        self.checks.remove(key);
        self.ended.remove(key);
        self.interrupted.remove(key);
        self.release_network(key).await;
    }

    /// Removes a replica's network and frees its address (D6.4).
    async fn release_network(&mut self, key: &Key) {
        let Some(address) = self.addresses.get(key) else {
            return;
        };
        if let Some(host) = &self.node.net_host
            && let Err(e) = host
                .delete_container_network(&helper_id(&key.0, key.1))
                .await
        {
            tracing::warn!(container = %key.0, replica = key.1, error = %e, "could not remove a replica's network");
        }
        if let Some(firewall) = &self.node.firewall {
            firewall.forget(address);
        }
        self.addresses.release(key);
    }

    /// What the replicas take that run or are about to, for the heartbeats
    /// (D9.1).
    fn count_usage(&self, desired: &[DesiredReplica]) {
        let taking: std::collections::BTreeSet<&Key> =
            self.running.keys().chain(self.starting.keys()).collect();
        let cpu_millicores = taking
            .iter()
            .filter_map(|(container, replica)| {
                desired
                    .iter()
                    .find(|d| d.container == *container && d.replica == *replica)
            })
            .filter_map(|d| d.spec.resources.as_ref()?.cpu_millicores)
            .fold(0u32, u32::saturating_add);
        *self.node.usage.lock().expect("usage lock is not poisoned") = Usage {
            cpu_millicores,
            containers: taking.len() as u32,
        };
    }

    /// Why a replica in the runtime is not as it should be, if so.
    fn trouble(&self, key: &Key) -> Option<String> {
        if let Some((message, _, _)) = self.failed.get(key) {
            return Some(format!("could not update it: {message}"));
        }
        let check = self.checks.get(key);
        let trouble = check.and_then(|check| check.trouble.clone());
        if let Some(again) = self.exits.get(key).and_then(|exits| exits.again) {
            let wait = again.saturating_duration_since(Instant::now()).as_secs();
            let why = trouble.unwrap_or_else(|| "exited".to_owned());
            return Some(format!("{why}; starting it again in {wait} s"));
        }
        if check.is_some_and(|check| check.state != probes::State::Healthy) {
            return trouble;
        }
        let blocker = self.waiting.get(key)?;
        Some(format!(
            "runs the version before; waits for replica {blocker}"
        ))
    }

    /// What a replica is, given what the runtime says of its container.
    fn status(&self, key: &Key, runtime: ContainerStatus) -> ContainerStatus {
        if runtime != ContainerStatus::Running {
            return runtime;
        }
        let leaves = |starting: &Starting| starting.leaving.leaves.load(Ordering::Relaxed);
        if self.stopping.contains_key(key) || self.starting.get(key).is_some_and(leaves) {
            return ContainerStatus::Stopping;
        }
        match self.checks.get(key).map(|check| check.state) {
            Some(probes::State::Starting) => ContainerStatus::Starting,
            Some(probes::State::Unhealthy) => ContainerStatus::Unhealthy,
            Some(probes::State::Healthy) | None => ContainerStatus::Running,
        }
    }

    /// How far a running replica is with what it runs.
    fn progress(&self, key: &Key) -> Progress {
        if let Some(did_its_job) = self.ended.get(key) {
            return match did_its_job {
                true => Progress::Finished,
                false => Progress::Started,
            };
        }
        let steady = self.checks.contains_key(key)
            || self
                .exits
                .get(key)
                .is_none_or(|exits| exits.started.elapsed() >= STEADY_AFTER);
        match steady && self.is_working(key) && !self.is_busy(key) {
            true => Progress::Ready,
            false => Progress::Started,
        }
    }

    /// Writes `rollout/<id>` when it changed, and every 30 s.
    async fn report_rollout(&mut self) {
        let report = NodeRollout {
            node_id: *self.own_id.as_bytes(),
            replicas: self
                .running
                .iter()
                .map(|(key, running)| ReplicaVersion {
                    container: key.0.clone(),
                    replica: key.1,
                    version: running.version(),
                    progress: self.progress(key),
                })
                .collect(),
        };
        let known = self
            .last_rollout
            .as_ref()
            .is_some_and(|(last, at)| *last == report && at.elapsed() < REPORT_EVERY);
        if known {
            return;
        }
        match self.node.registry.report(&report).await {
            Ok(()) => self.last_rollout = Some((report, Instant::now())),
            Err(e) => tracing::warn!(error = %e, "could not report the versions of the containers"),
        }
    }

    /// Writes `status/<id>`: the running replicas with their runtime
    /// status, and those that failed to start.
    async fn report(&mut self) {
        let mut containers = Vec::new();
        for ((container, replica), running) in &self.running {
            let id = container_id(container, *replica);
            let (status, message) = match self.node.runtime.container_status(&id).await {
                Ok(status) => {
                    let key = (container.clone(), *replica);
                    (self.status(&key, status), self.trouble(&key))
                }
                Err(e) => (ContainerStatus::Unknown, Some(e.to_string())),
            };
            containers.push(ContainerReport {
                container: container.clone(),
                replica: *replica,
                fencing: running.fencing,
                status,
                message,
                address: self.addresses.get(&(container.clone(), *replica)),
            });
        }
        for ((container, replica), (message, _, tried)) in &self.failed {
            if self.running.contains_key(&(container.clone(), *replica)) {
                continue;
            }
            containers.push(ContainerReport {
                container: container.clone(),
                replica: *replica,
                fencing: tried.fencing,
                status: ContainerStatus::Failed,
                message: Some(message.clone()),
                address: None,
            });
        }
        // The running replicas with an address are this node's DNS
        // records (D11.1).
        let records: Vec<crate::dns::zone::Record> = containers
            .iter()
            .filter(|c| c.status == ContainerStatus::Running)
            .filter_map(|c| Some((c.container.clone(), c.replica, c.address?)))
            .collect();
        self.node.own_records.send_if_modified(|known| {
            let changed = *known != records;
            *known = records;
            changed
        });
        let report = NodeContainers {
            node_id: *self.own_id.as_bytes(),
            containers,
        };
        match self.node.registry.report_containers(&report).await {
            Ok(()) => self.last_report = Some(Instant::now()),
            Err(e) => tracing::warn!(error = %e, "could not report the containers"),
        }
        if let Err(e) = crate::volumes::report(&self.node).await {
            tracing::debug!(error = %e, "could not report the volumes");
        }
    }
}

/// `desired` as a running replica.
fn running_as(desired: &DesiredReplica) -> RunningReplica {
    RunningReplica {
        container: desired.container.clone(),
        replica: desired.replica,
        fencing: desired.fencing,
        spec_hash: spec_hash(&desired.spec),
        restarts: desired.restarts,
        restart: desired.spec.restart,
        stop_seconds: desired.spec.stop_seconds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(name: &str) -> ContainerPath {
        ContainerPath::new("my-app".parse().unwrap(), name)
    }

    fn spec(image: &str) -> ContainerSpec {
        ContainerSpec {
            replicas: 2,
            ..ContainerSpec::new(image)
        }
    }

    #[test]
    fn a_returning_node_waits_for_the_others_before_it_starts_what_it_ran() {
        let secs = Duration::from_secs;
        assert!(may_recall(true, None, secs(0)));
        assert!(!may_recall(false, None, secs(29)));
        assert!(!may_recall(false, Some(secs(1)), secs(6)));
        assert!(may_recall(false, Some(secs(5)), secs(7)));
        assert!(may_recall(false, None, secs(30)));
    }

    #[test]
    fn a_node_waits_for_its_network_but_not_forever() {
        let soon = Duration::from_secs(1);

        assert!(waits_for_network(true, false, soon));
        assert!(!waits_for_network(true, true, soon));
        assert!(!waits_for_network(false, false, soon));
        assert!(!waits_for_network(true, false, NETWORK_WITHIN));
    }

    #[test]
    fn a_replica_whose_volume_may_have_moved_waits_for_a_sync() {
        let key = (path("db"), 0);
        let down = Instant::now();
        let later = down + Duration::from_secs(1);
        let news = |last_sync, missing: &[Key]| MoveNews {
            alone: false,
            last_sync,
            missing: missing.iter().cloned().collect(),
        };

        assert!(news(None, &[]).may_have_moved(&key, down, later));
        let before = down.checked_sub(Duration::from_secs(1));
        assert!(news(before, &[]).may_have_moved(&key, down, later));
        assert!(!news(Some(later), &[]).may_have_moved(&key, down, later));
        // The sync brought a placement, but not what it says.
        assert!(news(Some(later), std::slice::from_ref(&key)).may_have_moved(&key, down, later));
        // Nobody answers: better here than nowhere.
        assert!(!news(None, &[]).may_have_moved(&key, down, down + MOVE_NEWS_WITHIN));
        let alone = MoveNews {
            alone: true,
            ..news(None, &[])
        };
        assert!(!alone.may_have_moved(&key, down, later));
    }

    fn desired(name: &str, replica: u32, fencing: u64) -> DesiredReplica {
        DesiredReplica {
            container: path(name),
            replica,
            fencing,
            spec: spec("nginx:1"),
            restarts: 0,
        }
    }

    #[test]
    fn starts_what_is_missing_and_stops_what_is_extra() {
        let web = desired("web", 0, 1);
        let api = desired("api", 1, 3);
        let extra = running_as(&desired("old", 0, 2));
        let running = vec![running_as(&web), extra.clone()];

        let actions = actions(&[web, api.clone()], &running);

        assert_eq!(actions.len(), 2, "{actions:?}");
        assert!(actions.contains(&Action::Start(api)));
        assert!(actions.contains(&Action::Stop(extra.container, extra.replica)));
        assert_eq!(super::actions(&[], &[]), Vec::new());
    }

    #[test]
    fn a_changed_spec_or_a_redeploy_restarts() {
        let web = desired("web", 0, 1);
        let api = desired("api", 0, 1);
        let quiet = desired("quiet", 0, 1);
        let running = vec![running_as(&web), running_as(&api), running_as(&quiet)];
        let changed = DesiredReplica {
            spec: spec("nginx:2"),
            ..web
        };
        let redeployed = DesiredReplica { restarts: 1, ..api };

        let actions = actions(&[changed.clone(), redeployed.clone(), quiet], &running);

        assert_eq!(
            actions,
            vec![Action::Restart(redeployed), Action::Restart(changed)]
        );
    }

    #[test]
    fn a_replica_that_moved_away_is_stopped() {
        // It ran here under fencing 2, moved away (3) and came back (4).
        let back = desired("web", 0, 4);
        let stale = RunningReplica {
            fencing: 2,
            ..running_as(&back)
        };
        // A replica placed elsewhere now is not desired here at all.
        let gone = running_as(&desired("web", 1, 2));

        let actions = actions(std::slice::from_ref(&back), &[stale, gone]);

        assert!(
            actions.contains(&Action::Stop(path("web"), 0)),
            "{actions:?}"
        );
        assert!(
            actions.contains(&Action::Stop(path("web"), 1)),
            "{actions:?}"
        );
        let stop = actions
            .iter()
            .position(|a| *a == Action::Stop(path("web"), 0))
            .unwrap();
        let start = actions
            .iter()
            .position(|a| *a == Action::Start(back.clone()));
        assert!(start.is_none_or(|start| start > stop), "{actions:?}");
    }

    #[test]
    fn addresses_are_unique_and_reused_after_stop() {
        let subnet = [10, 213, 7];
        let mut book = AddressBook::default();
        let key = |name: &str, replica| (path(name), replica);

        let web0 = book.assign(&key("web", 0), subnet).unwrap();
        let web1 = book.assign(&key("web", 1), subnet).unwrap();
        let api0 = book.assign(&key("api", 0), subnet).unwrap();

        assert_eq!(web0, Ipv4Addr::new(10, 213, 7, 2), "the lowest from .2");
        assert_eq!(web1, Ipv4Addr::new(10, 213, 7, 3));
        assert_eq!(api0, Ipv4Addr::new(10, 213, 7, 4));
        assert_eq!(
            book.assign(&key("web", 1), subnet),
            Some(web1),
            "stable while it runs"
        );
        assert_eq!(book.get(&key("web", 1)), Some(web1));

        book.release(&key("web", 1));
        assert_eq!(book.get(&key("web", 1)), None);
        let db0 = book.assign(&key("db", 0), subnet).unwrap();
        assert_eq!(db0, web1, "a stopped replica's address is reused");

        let mut full = AddressBook::default();
        for replica in 0..253 {
            assert!(full.assign(&key("web", replica), subnet).is_some());
        }
        assert_eq!(full.assign(&key("web", 253), subnet), None, ".2–.254 only");
    }

    #[test]
    fn a_replica_that_keeps_exiting_waits_longer_each_time() {
        let waits: Vec<u64> = (0..12).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(waits[..5], [0, 2, 4, 8, 16]);
        assert!(waits.is_sorted());
        assert_eq!(waits[11], MAX_BACKOFF.as_secs());
        assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    }

    #[test]
    fn a_running_replica_is_read_back_from_its_labels() {
        let web = DesiredReplica {
            restarts: 2,
            ..desired("web", 1, 7)
        };
        let spec = run_spec(&web);

        let running = running_from(&spec.container_id(), &spec.labels);

        assert_eq!(running, Some(running_as(&web)));
        assert_eq!(
            running_from(&spec.container_id(), &BTreeMap::new()),
            None,
            "a container without labels is not orchester's"
        );
    }
}
