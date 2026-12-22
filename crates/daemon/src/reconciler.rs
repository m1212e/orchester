//! The node runs what is placed on it (D8.5): it compares the replicas its
//! placements name with what the runtime runs, and starts, restarts and
//! stops containers until they match.

use iroh::PublicKey;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};
use types::{ContainerId, ContainerPath, ContainerSpec, ContainerStatus, RunSpec};

use crate::health::Usage;
use crate::node::Node;
use crate::node_registry::{ContainerReport, NodeContainers};

/// How often the node compares what runs with what is placed on it.
const RECONCILE_EVERY: Duration = Duration::from_secs(1);
/// How often the node rewrites its `status/` report without a change.
const REPORT_EVERY: Duration = Duration::from_secs(30);
/// How long the node waits before it tries again to start a replica that
/// failed to start.
const RETRY_AFTER: Duration = Duration::from_secs(10);

/// The label holding the fencing token a container runs under.
pub(crate) const FENCING_LABEL: &str = "orchester.fencing";
/// The label holding the hex blake3 hash of the postcard `ContainerSpec`.
pub(crate) const SPEC_HASH_LABEL: &str = "orchester.spec-hash";
/// The label holding the deployment's restart count.
pub(crate) const RESTARTS_LABEL: &str = "orchester.restarts";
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
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Action {
    Start(DesiredReplica),
    Restart(DesiredReplica),
    Stop(ContainerPath, u32),
}

/// The blake3 hash of the postcard `ContainerSpec`.
pub(crate) fn spec_hash(spec: &ContainerSpec) -> [u8; 32] {
    let bytes = postcard::to_stdvec(spec).expect("a spec always serializes");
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
    Some(RunningReplica {
        container: ContainerPath::new(space, name),
        replica,
        fencing,
        spec_hash,
        restarts,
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

/// The host's network and this node's address in it, while it has one.
type Network = (
    std::sync::Arc<dyn crate::net::host::NetHost>,
    /* the node's address, the containers' gateway */ Ipv4Addr,
);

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

/// What the reconciling task keeps between rounds.
struct Reconciler {
    node: Node,
    own_id: PublicKey,
    running: BTreeMap<Key, RunningReplica>,
    /// Replicas that failed to start, why, when to try again, and the
    /// fencing token they were placed under.
    failed: BTreeMap<Key, (String, Instant, u64)>,
    last_report: Option<Instant>,
    /// The running replicas' overlay addresses (D6.4).
    addresses: AddressBook,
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
        node,
        own_id,
        running: BTreeMap::new(),
        failed: BTreeMap::new(),
        last_report: None,
        addresses: AddressBook::default(),
    };
    reconciler.rebuild().await;
    let mut every = tokio::time::interval(RECONCILE_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        match reconciler.round().await {
            Ok(changed) => {
                let due = reconciler
                    .last_report
                    .is_none_or(|last| last.elapsed() >= REPORT_EVERY);
                if changed || due {
                    reconciler.report().await;
                }
            }
            Err(e) => tracing::warn!(error = %e, "could not reconcile the containers"),
        }
    }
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
                    self.running.insert(key, running);
                }
                None => {
                    tracing::info!(id = %container.id.0, "removing a container without orchester's labels");
                    let _ = self.node.runtime.stop_container(&container.id).await;
                    if let Err(e) = self.node.runtime.delete_container(&container.id).await {
                        tracing::warn!(id = %container.id.0, error = %e, "could not delete a container");
                    }
                }
            }
        }
    }

    /// The replicas the resolved placements put on this node, joined with
    /// the snapshot.
    async fn desired(&self) -> anyhow::Result<Vec<DesiredReplica>> {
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
        Ok(self
            .node
            .placements
            .all()
            .await?
            .into_iter()
            .filter(|placement| placement.node_id() == Some(self.own_id))
            .filter_map(|placement| {
                let (spec, restarts) = containers.get(&placement.container)?;
                (placement.replica < spec.replicas).then(|| DesiredReplica {
                    container: placement.container,
                    replica: placement.replica,
                    fencing: placement.fencing,
                    spec: (*spec).clone(),
                    restarts: *restarts,
                })
            })
            .collect())
    }

    /// The host's network, once `orch0` is up (D6.2).
    fn network(&self) -> Option<Network> {
        let host = self.node.net_host.clone()?;
        let gateway = (*self.node.tun.borrow())?;
        Some((host, gateway))
    }

    /// One round; returns whether anything changed.
    async fn round(&mut self) -> anyhow::Result<bool> {
        let desired = self.desired().await?;
        let network = self.network();
        let mut changed = false;
        // Replicas started before the network was up, or in a subnet this
        // node lost (D6.1), start again with an address in its subnet.
        if let Some((_, gateway)) = &network {
            let misfits: Vec<Key> = self
                .running
                .keys()
                .filter(|key| {
                    self.addresses
                        .get(key)
                        .is_none_or(|address| address.octets()[..3] != gateway.octets()[..3])
                })
                .cloned()
                .collect();
            for (container, replica) in misfits {
                tracing::info!(%container, replica, "restarting a replica to give it an overlay address");
                self.stop(&container, replica).await;
                changed = true;
            }
        }
        let running: Vec<RunningReplica> = self.running.values().cloned().collect();
        let now = Instant::now();
        for action in actions(&desired, &running) {
            match action {
                Action::Stop(container, replica) => {
                    self.stop(&container, replica).await;
                    changed = true;
                }
                Action::Start(desired) | Action::Restart(desired) => {
                    let key = (desired.container.clone(), desired.replica);
                    if self
                        .failed
                        .get(&key)
                        .is_some_and(|(_, retry, _)| *retry > now)
                    {
                        continue;
                    }
                    if self.running.contains_key(&key) {
                        self.stop(&desired.container, desired.replica).await;
                    }
                    self.start(&desired, network.as_ref()).await;
                    changed = true;
                }
            }
        }
        // Forget failures of replicas no longer placed here.
        let before = self.failed.len();
        self.failed.retain(|(container, replica), _| {
            desired
                .iter()
                .any(|d| d.container == *container && d.replica == *replica)
        });
        changed |= self.failed.len() != before;
        self.count_usage(&desired);
        Ok(changed)
    }

    async fn start(&mut self, desired: &DesiredReplica, network: Option<&Network>) {
        let key = (desired.container.clone(), desired.replica);
        let id = container_id(&desired.container, desired.replica);
        let mut spec = run_spec(desired);
        // Secret placeholders resolve against the replica's space (D13.1);
        // the values go only into the environment the runtime gets.
        match self.environment(desired) {
            Ok(env) => {
                spec.env = env
                    .iter()
                    .map(|(name, value)| (name.clone(), value.as_str().to_owned()))
                    .collect();
            }
            Err(message) => {
                tracing::warn!(id = %id.0, error = %message, "could not start a replica");
                self.failed.insert(
                    key,
                    (message, Instant::now() + RETRY_AFTER, desired.fencing),
                );
                return;
            }
        }
        tracing::info!(id = %id.0, fencing = desired.fencing, "starting a replica");
        let runtime = &self.node.runtime;
        let v6_prefix = self.node.v6_prefix;
        let addresses = &mut self.addresses;
        let own_work = self.node.own_work.clone();
        let started = async {
            let _pulling = own_work.begin();
            runtime.pull_image(&spec.image).await?;
            if let Some((host, gateway)) = network {
                let subnet = gateway.octets();
                let address = addresses
                    .assign(&key, [subnet[0], subnet[1], subnet[2]])
                    .ok_or_else(|| {
                        types::RuntimeError::Other(
                            "every address of this node's subnet is taken".to_owned(),
                        )
                    })?;
                let v6 = |v4| crate::net::v6::mirror(v6_prefix, v4);
                host.container_network(
                    &helper_id(&key.0, key.1),
                    address,
                    *gateway,
                    v6(address),
                    v6(*gateway),
                )
                .await
                .map_err(|e| types::RuntimeError::Other(format!("{e:#}")))?;
                spec.network = true;
                // The node's resolver answers on its address (D11.2).
                spec.resolv_conf = Some(crate::dns::zone::resolv_conf(
                    *gateway,
                    &desired.container.space,
                ));
                spec.labels
                    .insert(ADDRESS_LABEL.to_owned(), address.to_string());
            }
            runtime.create_container(&id, &spec).await?;
            runtime.start_container(&id).await
        }
        .await;
        match started {
            Ok(()) => {
                self.failed.remove(&key);
                self.running.insert(
                    key,
                    RunningReplica {
                        container: desired.container.clone(),
                        replica: desired.replica,
                        fencing: desired.fencing,
                        spec_hash: spec_hash(&desired.spec),
                        restarts: desired.restarts,
                    },
                );
            }
            Err(e) => {
                tracing::warn!(id = %id.0, error = %e, "could not start a replica");
                // What was made of it goes, so the next try starts afresh.
                let _ = runtime.delete_container(&id).await;
                self.release_network(&key).await;
                self.failed.insert(
                    key,
                    (e.to_string(), Instant::now() + RETRY_AFTER, desired.fencing),
                );
            }
        }
    }

    /// The replica's environment with its secret placeholders resolved,
    /// or why it cannot start (the text never holds a value).
    fn environment(
        &self,
        desired: &DesiredReplica,
    ) -> Result<BTreeMap<String, zeroize::Zeroizing<String>>, String> {
        let snapshot = self.node.state.snapshot();
        let secrets = &self.node.secrets;
        // A secret the snapshot holds that this node cannot decrypt (yet).
        let undecryptable = std::cell::Cell::new(false);
        crate::placeholders::resolve(&desired.spec.env, &desired.container.space, |path| {
            let value = secrets.decrypt(snapshot.secrets.get(path)?).ok();
            undecryptable.set(undecryptable.get() || value.is_none());
            value
        })
        .map_err(|e| match e {
            crate::placeholders::PlaceholderError::Unknown { name } if undecryptable.get() => {
                format!("this node cannot decrypt secret {name} yet")
            }
            e => e.to_string(),
        })
    }

    async fn stop(&mut self, container: &ContainerPath, replica: u32) {
        let id = container_id(container, replica);
        tracing::info!(id = %id.0, "stopping a replica");
        if let Err(e) = self.node.runtime.stop_container(&id).await {
            tracing::debug!(id = %id.0, error = %e, "could not stop a replica; deleting it");
        }
        match self.node.runtime.delete_container(&id).await {
            Ok(()) => {
                let key = (container.clone(), replica);
                self.running.remove(&key);
                self.release_network(&key).await;
            }
            Err(e) => tracing::warn!(id = %id.0, error = %e, "could not delete a replica"),
        }
    }

    /// Removes a replica's network and frees its address (D6.4).
    async fn release_network(&mut self, key: &Key) {
        if self.addresses.get(key).is_none() {
            return;
        }
        if let Some(host) = &self.node.net_host
            && let Err(e) = host
                .delete_container_network(&helper_id(&key.0, key.1))
                .await
        {
            tracing::warn!(container = %key.0, replica = key.1, error = %e, "could not remove a replica's network");
        }
        self.addresses.release(key);
    }

    /// What the running replicas take, for the heartbeats (D9.1).
    fn count_usage(&self, desired: &[DesiredReplica]) {
        let cpu_millicores = self
            .running
            .keys()
            .filter_map(|(container, replica)| {
                desired
                    .iter()
                    .find(|d| d.container == *container && d.replica == *replica)
            })
            .filter_map(|d| d.spec.resources.as_ref()?.cpu_millicores)
            .fold(0u32, u32::saturating_add);
        *self.node.usage.lock().expect("usage lock is not poisoned") = Usage {
            cpu_millicores,
            containers: self.running.len() as u32,
        };
    }

    /// Writes `status/<id>`: the running replicas with their runtime
    /// status, and those that failed to start.
    async fn report(&mut self) {
        let mut containers = Vec::new();
        for ((container, replica), running) in &self.running {
            let id = container_id(container, *replica);
            let (status, message) = match self.node.runtime.container_status(&id).await {
                Ok(status) => (status, None),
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
        for ((container, replica), (message, _, fencing)) in &self.failed {
            if self.running.contains_key(&(container.clone(), *replica)) {
                continue;
            }
            containers.push(ContainerReport {
                container: container.clone(),
                replica: *replica,
                fencing: *fencing,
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
            image: image.to_owned(),
            replicas: 2,
            volumes: Vec::new(),
            env: Default::default(),
            ports: Vec::new(),
            resources: None,
            pin: None,
            proxy: None,
            backend: None,
            command: None,
            power: None,
            egress: Default::default(),
        }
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

    fn running_as(desired: &DesiredReplica) -> RunningReplica {
        RunningReplica {
            container: desired.container.clone(),
            replica: desired.replica,
            fencing: desired.fencing,
            spec_hash: spec_hash(&desired.spec),
            restarts: desired.restarts,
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
