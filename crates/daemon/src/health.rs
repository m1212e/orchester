//! Failure detection (§8, D9.1): every node sends a heartbeat on
//! `orchester/health` every 2 s, and tracks the others' liveness with a
//! pure state machine, with hysteresis against flapping.

use iroh::PublicKey;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use types::Liveness;

use crate::gossip::messages::HealthMessage;
use crate::gossip::{Topic, Topics};
use crate::node_registry::NodeRegistry;

/// How often a node sends a heartbeat.
const INTERVAL: Duration = Duration::from_secs(2);
/// Missed intervals before an alive node is suspect.
const SUSPECT_AFTER: u32 = 3;
/// Further missed intervals before a suspect node is dead.
const DEAD_AFTER: u32 = 8;
/// Heartbeats in a row a suspect or dead node needs to be alive again.
const RECOVER_AFTER: u32 = 2;
/// How often the tracker looks for missed heartbeats.
const TICK: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LivenessConfig {
    pub(crate) interval: Duration,
    pub(crate) suspect_after: u32,
    pub(crate) dead_after: u32,
    pub(crate) recover_after: u32,
}

impl Default for LivenessConfig {
    fn default() -> Self {
        Self {
            interval: INTERVAL,
            suspect_after: SUSPECT_AFTER,
            dead_after: DEAD_AFTER,
            recover_after: RECOVER_AFTER,
        }
    }
}

/// What a node can take on, as its heartbeats report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Capacity {
    pub(crate) free_memory_mb: u64,
    pub(crate) free_cpu_millicores: u32,
    pub(crate) containers: u32,
}

/// What the replicas this node runs take (D8.5), kept by the reconciler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Usage {
    /// The sum of the running replicas' `cpu_millicores`.
    pub(crate) cpu_millicores: u32,
    pub(crate) containers: u32,
}

/// The usage, shared between the reconciler and the heartbeats.
pub(crate) type SharedUsage = Arc<Mutex<Usage>>;

/// This node's capacity with nothing running: the kernel's
/// `MemAvailable`, every CPU, and no containers.
#[cfg(test)]
pub(crate) fn capacity_now() -> Capacity {
    capacity_with(Usage::default())
}

/// This node's capacity: the kernel's `MemAvailable`, the CPUs × 1000 less
/// what the running replicas ask for, and their number (D8.5).
pub(crate) fn capacity_with(usage: Usage) -> Capacity {
    let free_memory_mb = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|meminfo| mem_available_mb(&meminfo))
        .unwrap_or(0);
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    Capacity {
        free_memory_mb,
        free_cpu_millicores: cpus
            .saturating_mul(1000)
            .saturating_sub(usage.cpu_millicores),
        containers: usage.containers,
    }
}

fn mem_available_mb(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024)
}

#[derive(Debug, Clone)]
struct Peer {
    liveness: Liveness,
    /// The last heartbeat, or when tracking began for a node never heard.
    last_heard: Option<Instant>,
    since: Instant,
    /// Heartbeats in a row, each within two intervals of the one before,
    /// while not alive.
    streak: u32,
    capacity: Option<Capacity>,
}

/// The liveness of every member as this node sees it.
#[derive(Debug, Clone)]
pub(crate) struct Tracker {
    config: LivenessConfig,
    own_id: PublicKey,
    peers: BTreeMap<PublicKey, Peer>,
}

impl Tracker {
    pub(crate) fn new(own_id: PublicKey, config: LivenessConfig) -> Self {
        Self {
            config,
            own_id,
            peers: BTreeMap::new(),
        }
    }

    fn new_peer(now: Instant) -> Peer {
        Peer {
            liveness: Liveness::Suspect,
            last_heard: None,
            since: now,
            streak: 0,
            capacity: None,
        }
    }

    pub(crate) fn heartbeat(&mut self, node: PublicKey, now: Instant, capacity: Capacity) {
        if node == self.own_id {
            return;
        }
        let config = self.config;
        let peer = self
            .peers
            .entry(node)
            .or_insert_with(|| Self::new_peer(now));
        peer.capacity = Some(capacity);
        if peer.liveness != Liveness::Alive {
            match peer.last_heard {
                // A member never heard from is suspect only until its
                // first heartbeat.
                None => peer.liveness = Liveness::Alive,
                Some(last) => {
                    let in_time = now.saturating_duration_since(last) <= config.interval * 2;
                    peer.streak = if in_time { peer.streak + 1 } else { 1 };
                    if peer.streak >= config.recover_after {
                        peer.liveness = Liveness::Alive;
                    }
                }
            }
            if peer.liveness == Liveness::Alive {
                peer.streak = 0;
            }
        }
        peer.last_heard = Some(now);
    }

    /// Moves states on missed intervals; forgets nodes that are no longer
    /// members and starts tracking new ones as `Suspect`.
    pub(crate) fn tick(&mut self, members: &[PublicKey], now: Instant) {
        let config = self.config;
        self.peers.retain(|id, _| members.contains(id));
        for member in members {
            if *member != self.own_id {
                self.peers
                    .entry(*member)
                    .or_insert_with(|| Self::new_peer(now));
            }
        }
        let suspect = config.interval * config.suspect_after;
        let dead = config.interval * (config.suspect_after + config.dead_after);
        for peer in self.peers.values_mut() {
            let silent = match peer.last_heard {
                Some(last) => now.saturating_duration_since(last),
                // Never heard: suspect from the start, dead after
                // `dead_after` intervals.
                None => now.saturating_duration_since(peer.since) + suspect,
            };
            let next = if silent > dead {
                Liveness::Dead
            } else if silent > suspect {
                match peer.liveness {
                    Liveness::Dead => Liveness::Dead,
                    _ => Liveness::Suspect,
                }
            } else {
                peer.liveness
            };
            if next != peer.liveness {
                peer.liveness = next;
                peer.streak = 0;
            }
        }
    }

    pub(crate) fn liveness(&self, node: PublicKey) -> Liveness {
        if node == self.own_id {
            return Liveness::Alive;
        }
        self.peers
            .get(&node)
            .map_or(Liveness::Suspect, |peer| peer.liveness)
    }

    /// The members that are alive, this node first.
    #[allow(dead_code)] // The majority (D9.2) and D8's owners read it.
    pub(crate) fn alive(&self) -> Vec<PublicKey> {
        std::iter::once(self.own_id)
            .chain(
                self.peers
                    .iter()
                    .filter(|(_, peer)| peer.liveness == Liveness::Alive)
                    .map(|(id, _)| *id),
            )
            .collect()
    }

    /// Whether more than half of the members are alive, this node included
    /// (D9.2): true alone, false for one of two.
    pub(crate) fn sees_majority(&self, members: &[PublicKey]) -> bool {
        let mut counted: Vec<PublicKey> = members.to_vec();
        if !counted.contains(&self.own_id) {
            counted.push(self.own_id);
        }
        counted.sort();
        counted.dedup();
        let alive = counted
            .iter()
            .filter(|id| self.liveness(**id) == Liveness::Alive)
            .count();
        alive > counted.len() / 2
    }

    /// The capacity a node last reported.
    pub(crate) fn capacity(&self, node: PublicKey) -> Option<Capacity> {
        self.peers.get(&node).and_then(|peer| peer.capacity)
    }
}

/// The tracker, shared between the health task and its readers.
pub(crate) type SharedTracker = Arc<Mutex<Tracker>>;

/// The member ids in the registry.
pub(crate) async fn member_ids(registry: &NodeRegistry) -> anyhow::Result<Vec<PublicKey>> {
    Ok(registry
        .list_nodes()
        .await?
        .iter()
        .filter_map(|report| PublicKey::from_bytes(&report.node_id).ok())
        .collect())
}

/// Sends a heartbeat every interval, feeds received ones into the tracker
/// and ticks it every second.
pub(crate) async fn run(
    topics: Topics,
    registry: NodeRegistry,
    tracker: SharedTracker,
    usage: SharedUsage,
) {
    let mut received = topics.subscribe(Topic::Health);
    let mut beat = tokio::time::interval(INTERVAL);
    let mut tick = tokio::time::interval(TICK);
    let mut sequence: u64 = 0;
    loop {
        tokio::select! {
            _ = beat.tick() => {
                sequence += 1;
                let capacity =
                    capacity_with(*usage.lock().expect("usage lock is not poisoned"));
                let heartbeat = HealthMessage::Heartbeat {
                    sequence,
                    free_memory_mb: capacity.free_memory_mb,
                    free_cpu_millicores: capacity.free_cpu_millicores,
                    containers: capacity.containers,
                };
                if let Err(e) = topics.broadcast(Topic::Health, heartbeat.to_bytes()).await {
                    tracing::debug!(error = %e, "could not send a heartbeat");
                }
            }
            _ = tick.tick() => match member_ids(&registry).await {
                Ok(members) => tracker
                    .lock()
                    .expect("tracker lock is not poisoned")
                    .tick(&members, Instant::now()),
                Err(e) => tracing::debug!(error = %e, "could not list the members"),
            },
            message = received.recv() => match message {
                Ok((sender, payload)) => match HealthMessage::from_bytes(&payload) {
                    Ok(HealthMessage::Heartbeat { free_memory_mb, free_cpu_millicores, containers, .. }) => {
                        tracker.lock().expect("tracker lock is not poisoned").heartbeat(
                            sender,
                            Instant::now(),
                            Capacity { free_memory_mb, free_cpu_millicores, containers },
                        );
                    }
                    Err(e) => tracing::debug!(%sender, error = %e, "dropping a health message"),
                },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    const S: Duration = Duration::from_secs(1);

    fn setup() -> (Tracker, PublicKey, Instant) {
        let own = SecretKey::generate().public();
        let other = SecretKey::generate().public();
        (
            Tracker::new(own, LivenessConfig::default()),
            other,
            Instant::now(),
        )
    }

    /// Heartbeats every interval from `from` for `count` intervals, ticking
    /// every second; returns the time after the last one.
    fn beat(tracker: &mut Tracker, node: PublicKey, from: Instant, count: u32) -> Instant {
        let mut now = from;
        for _ in 0..count {
            tracker.heartbeat(node, now, Capacity::default());
            tracker.tick(&[node], now);
            now += INTERVAL;
        }
        now - INTERVAL
    }

    fn tick_until(tracker: &mut Tracker, node: PublicKey, from: Instant, until: Instant) {
        let mut now = from;
        while now <= until {
            tracker.tick(&[node], now);
            now += S;
        }
    }

    #[test]
    fn a_silent_node_becomes_suspect_then_dead() {
        let (mut tracker, node, t0) = setup();
        let last = beat(&mut tracker, node, t0, 3);
        assert_eq!(tracker.liveness(node), Liveness::Alive);

        // Two missed intervals are fine; the third makes it suspect.
        tick_until(&mut tracker, node, last, last + 6 * S);
        assert_eq!(tracker.liveness(node), Liveness::Alive);
        tick_until(&mut tracker, node, last + 6 * S, last + 7 * S);
        assert_eq!(tracker.liveness(node), Liveness::Suspect);

        // Eight more intervals (16 s) make it dead.
        tick_until(&mut tracker, node, last + 7 * S, last + 22 * S);
        assert_eq!(tracker.liveness(node), Liveness::Suspect);
        tick_until(&mut tracker, node, last + 22 * S, last + 23 * S);
        assert_eq!(tracker.liveness(node), Liveness::Dead);
        assert_eq!(tracker.alive(), vec![tracker.own_id]);
    }

    #[test]
    fn a_dead_node_needs_two_heartbeats_to_be_alive_again() {
        let (mut tracker, node, t0) = setup();
        let last = beat(&mut tracker, node, t0, 2);
        tick_until(&mut tracker, node, last, last + 30 * S);
        assert_eq!(tracker.liveness(node), Liveness::Dead);

        let back = last + 31 * S;
        tracker.heartbeat(node, back, Capacity::default());
        tracker.tick(&[node], back);
        assert_eq!(tracker.liveness(node), Liveness::Dead);

        tracker.heartbeat(node, back + INTERVAL, Capacity::default());
        tracker.tick(&[node], back + INTERVAL);
        assert_eq!(tracker.liveness(node), Liveness::Alive);
        assert!(tracker.alive().contains(&node));
    }

    #[test]
    fn one_late_heartbeat_does_not_flap() {
        let (mut tracker, node, t0) = setup();
        let last = beat(&mut tracker, node, t0, 2);
        tick_until(&mut tracker, node, last, last + 8 * S);
        assert_eq!(tracker.liveness(node), Liveness::Suspect);

        let late = last + 9 * S;
        tracker.heartbeat(node, late, Capacity::default());
        tick_until(&mut tracker, node, late, late + 5 * S);
        assert_eq!(tracker.liveness(node), Liveness::Suspect);

        // Another one long after the first does not count as two in a row.
        let later = late + 6 * S;
        tracker.heartbeat(node, later, Capacity::default());
        tracker.tick(&[node], later);
        assert_eq!(tracker.liveness(node), Liveness::Suspect);
    }

    #[test]
    fn capacity_reads_mem_available() {
        let meminfo =
            "MemTotal:       16384000 kB\nMemFree:  100 kB\nMemAvailable:    8192000 kB\n";
        assert_eq!(mem_available_mb(meminfo), Some(8000));
        assert!(capacity_now().free_cpu_millicores >= 1000);
    }

    #[test]
    fn majority_counts_self_and_needs_more_than_half() {
        let own = SecretKey::generate().public();
        let others: Vec<PublicKey> = (0..3).map(|_| SecretKey::generate().public()).collect();
        let mut tracker = Tracker::new(own, LivenessConfig::default());
        let t0 = Instant::now();
        tracker.heartbeat(others[0], t0, Capacity::default());
        let cluster = |n: usize| -> Vec<PublicKey> {
            std::iter::once(own)
                .chain(others[..n - 1].iter().copied())
                .collect()
        };
        tracker.tick(&cluster(4), t0);

        // others[0] is alive, others[1] and others[2] are suspect.
        assert!(tracker.sees_majority(&cluster(1)), "1 of 1");
        assert!(!tracker.sees_majority(&[own, others[1]]), "1 of 2");
        assert!(tracker.sees_majority(&cluster(3)), "2 of 3");
        assert!(!tracker.sees_majority(&cluster(4)), "2 of 4");
        assert!(tracker.sees_majority(&cluster(2)), "2 of 2");
    }

    #[test]
    fn a_new_member_starts_suspect() {
        let (mut tracker, node, t0) = setup();
        assert_eq!(tracker.liveness(node), Liveness::Suspect);
        tracker.tick(&[node], t0);
        assert_eq!(tracker.liveness(node), Liveness::Suspect);
        assert_eq!(tracker.liveness(tracker.own_id), Liveness::Alive);

        // Never heard from: dead after `dead_after` intervals.
        tick_until(&mut tracker, node, t0, t0 + 15 * S);
        assert_eq!(tracker.liveness(node), Liveness::Suspect);
        tick_until(&mut tracker, node, t0 + 15 * S, t0 + 17 * S);
        assert_eq!(tracker.liveness(node), Liveness::Dead);
    }
}
