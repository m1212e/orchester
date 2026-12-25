//! Whole volumes on nodes in one process, whose connections and majority
//! can fail.

use rand::{Rng, SeedableRng, rngs::StdRng};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{DuplexStream, ReadHalf, WriteHalf};
use tokio::task::AbortHandle;
use volume::primary::{Cluster, Patience, Primary};
use volume::replica::Replica;
use volume::state::Refusal;
use volume::store::Store;
use volume::{Change, NodeId, VolumeState};

const SIZE: u64 = 8 << 20;
const PATIENCE: Patience = Patience {
    away: Duration::from_millis(100),
    silent: Duration::from_millis(1000),
    retry: Duration::from_millis(10),
};

/// All that the nodes share: the network and what they agreed on.
struct World {
    dir: tempfile::TempDir,
    state: Mutex<Option<VolumeState>>,
    nodes: Mutex<BTreeMap<NodeId, Node>>,
    majority: Mutex<bool>,
}

#[derive(Default)]
struct Node {
    away: bool,
    replica: Option<Replica>,
    connections: Vec<AbortHandle>,
}

fn id(n: u8) -> NodeId {
    [n; 32]
}

impl World {
    fn new(nodes: u8) -> Arc<Self> {
        Arc::new(Self {
            dir: tempfile::tempdir().unwrap(),
            state: Mutex::new(None),
            nodes: Mutex::new((1..=nodes).map(|n| (id(n), Node::default())).collect()),
            majority: Mutex::new(true),
        })
    }

    fn path(&self, node: NodeId) -> PathBuf {
        self.dir.path().join(node[0].to_string())
    }

    fn state(&self) -> VolumeState {
        self.state.lock().unwrap().clone().unwrap()
    }

    fn set_away(&self, node: NodeId, away: bool) {
        let mut nodes = self.nodes.lock().unwrap();
        let node = nodes.get_mut(&node).unwrap();
        node.away = away;
        if away {
            node.connections.drain(..).for_each(|c| c.abort());
        }
    }

    /// Everything of the node ends at once.
    fn stop_replica(&self, node: NodeId) {
        let mut nodes = self.nodes.lock().unwrap();
        let node = nodes.get_mut(&node).unwrap();
        node.connections.drain(..).for_each(|c| c.abort());
        node.replica = None;
    }

    fn change_now(&self, change: Change) -> anyhow::Result<Result<VolumeState, Refusal>> {
        anyhow::ensure!(*self.majority.lock().unwrap(), "no majority");
        let mut state = self.state.lock().unwrap();
        Ok(change.apply(state.as_ref()).inspect(|next| {
            *state = Some(next.clone());
        }))
    }

    /// Makes `node` the primary, with copies on all nodes.
    async fn attach(
        self: &Arc<Self>,
        node: NodeId,
        previous_gone: bool,
    ) -> Result<Arc<Primary<Side>>, Refusal> {
        let state = self
            .change_now(Change::Attach {
                node,
                previous_gone,
                size_bytes: SIZE,
            })
            .unwrap()?;
        self.stop_replica(node);
        let begin = Instant::now();
        let store = loop {
            // Work that was begun has to end first.
            match Store::open(&self.path(node)) {
                Ok(store) => break store,
                Err(e) if begin.elapsed() > Duration::from_secs(5) => panic!("{e:#}"),
                Err(_) => tokio::time::sleep(Duration::from_millis(2)).await,
            }
        };
        let side = Arc::new(Side {
            world: self.clone(),
            node,
        });
        let wanted = self.nodes.lock().unwrap().keys().copied().collect();
        let primary = Primary::start(store, side, &state, wanted, PATIENCE).unwrap();
        if !state.formatted {
            primary.formatted().await.unwrap();
        }
        Ok(primary)
    }

    async fn until(&self, what: &str, holds: impl Fn(&VolumeState) -> bool) {
        let begin = Instant::now();
        while !holds(&self.state()) {
            assert!(
                begin.elapsed() < Duration::from_secs(20),
                "not in time: {what}; {:?}",
                self.state()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// What the copy of a node that is no primary holds.
    fn contents(&self, node: NodeId) -> Vec<u8> {
        std::fs::read(self.path(node).join("disk")).unwrap()
    }
}

/// The cluster as one node sees it.
struct Side {
    world: Arc<World>,
    node: NodeId,
}

impl Cluster for Side {
    type Read = ReadHalf<DuplexStream>;
    type Write = WriteHalf<DuplexStream>;

    async fn connect(&self, node: NodeId) -> anyhow::Result<(Self::Read, Self::Write)> {
        let mut nodes = self.world.nodes.lock().unwrap();
        anyhow::ensure!(!nodes[&self.node].away, "this node is away");
        let there = nodes.get_mut(&node).unwrap();
        anyhow::ensure!(!there.away, "the node is away");
        if there.replica.is_none() {
            there.replica = Some(Replica::new(Store::open(&self.world.path(node))?));
        }
        let replica = there.replica.clone().unwrap();
        let (here, other) = tokio::io::duplex(1 << 16);
        let task = tokio::spawn(async move {
            let (read, write) = tokio::io::split(other);
            let _ = replica.serve(read, write).await;
        });
        there.connections.drain(..).for_each(|c| c.abort());
        there.connections.push(task.abort_handle());
        nodes
            .get_mut(&self.node)
            .unwrap()
            .connections
            .push(task.abort_handle());
        Ok(tokio::io::split(here))
    }

    async fn change(&self, change: Change) -> anyhow::Result<Result<VolumeState, Refusal>> {
        anyhow::ensure!(
            !self.world.nodes.lock().unwrap()[&self.node].away,
            "this node is away"
        );
        self.world.change_now(change)
    }
}

async fn flush(primary: &Arc<Primary<Side>>) -> std::io::Result<()> {
    let primary = primary.clone();
    tokio::task::spawn_blocking(move || primary.flush())
        .await
        .unwrap()
}

fn all(nodes: u8) -> BTreeSet<NodeId> {
    (1..=nodes).map(id).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_node_gets_a_copy_and_another_one_goes_on_after_a_clean_end() {
    let world = World::new(3);
    let primary = world.attach(id(1), false).await.unwrap();
    primary.write(5000, b"before".to_vec()).unwrap();
    world.until("all in sync", |s| s.in_sync == all(3)).await;
    primary.write(3 << 20, b"after".to_vec()).unwrap();
    primary.clear(5000, 3).unwrap();
    primary.release().await.unwrap();
    assert!(primary.write(0, vec![1]).is_err(), "it let go");

    assert_eq!(world.contents(id(2)), world.contents(id(1)));
    assert_eq!(world.contents(id(3)), world.contents(id(1)));
    drop(primary);

    let next = world.attach(id(2), false).await.unwrap();
    assert_eq!(world.state().in_sync, all(3), "nothing has to be compared");
    assert_eq!(next.read(5000, 6).unwrap(), b"\0\0\0ore");
    assert_eq!(next.read(3 << 20, 5).unwrap(), b"after");
    next.write(0, b"next".to_vec()).unwrap();
    flush(&next).await.unwrap();
    assert_eq!(&world.contents(id(1))[..4], b"next");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_flush_waits_for_a_node_until_a_majority_goes_on_without_it() {
    let world = World::new(3);
    let primary = world.attach(id(1), false).await.unwrap();
    world.until("all in sync", |s| s.in_sync == all(3)).await;

    *world.majority.lock().unwrap() = false;
    world.set_away(id(3), true);
    primary.write(0, b"x".to_vec()).unwrap();
    let waiting = tokio::spawn({
        let primary = primary.clone();
        async move { flush(&primary).await }
    });
    tokio::time::sleep(PATIENCE.away * 5).await;
    assert!(
        !waiting.is_finished(),
        "node 3 could take over without the write"
    );

    *world.majority.lock().unwrap() = true;
    waiting.await.unwrap().unwrap();
    assert_eq!(world.state().in_sync, all(2));

    world.set_away(id(3), false);
    world.until("it is back", |s| s.in_sync == all(3)).await;
    assert_eq!(world.contents(id(3))[0], b'x');
}

#[tokio::test(flavor = "multi_thread")]
async fn a_primary_that_was_replaced_finishes_no_flush() {
    let world = World::new(3);
    let old = world.attach(id(1), false).await.unwrap();
    world.until("all in sync", |s| s.in_sync == all(3)).await;
    old.write(0, b"kept".to_vec()).unwrap();
    flush(&old).await.unwrap();

    world.set_away(id(1), true);
    old.write(0, b"lost".to_vec()).unwrap();
    assert!(matches!(
        world.attach(id(2), false).await,
        Err(Refusal::InUse { .. })
    ));
    let new = world.attach(id(2), true).await.unwrap();
    assert_eq!(new.read(0, 4).unwrap(), b"kept");

    world.set_away(id(1), false);
    assert!(flush(&old).await.is_err());
    old.ended().await;
    drop(old);
    world.until("all in sync", |s| s.in_sync == all(3)).await;
    assert_eq!(&world.contents(id(1))[..4], b"kept");
}

/// Writes, flushes, nodes that go away and come back, and new primaries, in
/// any order. Whatever a flush covered is there afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_flush_covered_survives_whatever_happens() {
    for seed in 0..12 {
        survives(seed).await;
    }
}

const SLOT: u64 = 64 << 10;

async fn survives(seed: u64) {
    let mut random = StdRng::seed_from_u64(seed);
    let world = World::new(3);
    let slots = SIZE / SLOT;
    // For each part of the disk: what a flush covered, and what was written
    // after that.
    let mut sure = vec![0u8; slots as usize];
    let mut maybe: Vec<Vec<u8>> = vec![Vec::new(); slots as usize];
    let mut at = id(1);
    let mut primary = world.attach(at, false).await.unwrap();
    for step in 0..120 {
        match random.random_range(0..100) {
            0..70 => {
                let slot = random.random_range(0..slots) as usize;
                let value = random.random_range(0..=255u8);
                let offset = slot as u64 * SLOT;
                match value {
                    0 => primary.clear(offset, SLOT).unwrap(),
                    _ => primary.write(offset, vec![value; SLOT as usize]).unwrap(),
                }
                maybe[slot].push(value);
            }
            70..85 => {
                flush(&primary).await.unwrap();
                for (sure, maybe) in sure.iter_mut().zip(&mut maybe) {
                    *sure = maybe.drain(..).next_back().unwrap_or(*sure);
                }
            }
            85..93 => {
                let node = id(random.random_range(1..=3));
                if node != at {
                    let away = world.nodes.lock().unwrap()[&node].away;
                    world.set_away(node, !away);
                }
            }
            93..96 => {
                primary.release().await.unwrap();
                for (sure, maybe) in sure.iter_mut().zip(&mut maybe) {
                    *sure = maybe.drain(..).next_back().unwrap_or(*sure);
                }
                drop(primary);
                primary = world.attach(at, false).await.unwrap();
            }
            _ => {
                // The primary dies; one in sync takes over.
                world.set_away(at, true);
                let next = *world
                    .state()
                    .in_sync
                    .iter()
                    .find(|node| **node != at)
                    .unwrap_or(&at);
                primary.stop();
                drop(primary);
                for n in 1..=3 {
                    world.set_away(id(n), false);
                }
                primary = world.attach(next, true).await.unwrap();
                at = next;
                for slot in 0..slots {
                    let found = primary.read(slot * SLOT, SLOT as usize).unwrap();
                    let (sure, maybe) = (&mut sure[slot as usize], &mut maybe[slot as usize]);
                    assert!(
                        found.chunks(4096).all(|c| c.iter().all(|b| *b == c[0])
                            && (c[0] == *sure || maybe.contains(&c[0]))),
                        "seed {seed}, step {step}, slot {slot}: {} instead of {sure} or {maybe:?}",
                        found[0]
                    );
                    // From now on it is what it is.
                    maybe.clear();
                    let whole = found.iter().all(|b| *b == found[0]);
                    match whole {
                        true => *sure = found[0],
                        false => {
                            primary.write(slot * SLOT, vec![1; SLOT as usize]).unwrap();
                            *sure = 1;
                        }
                    }
                }
            }
        }
    }
    for n in 1..=3 {
        world.set_away(id(n), false);
    }
    flush(&primary).await.unwrap();
    world.until("all in sync", |s| s.in_sync == all(3)).await;
    primary.release().await.unwrap();
    for n in 2..=3 {
        assert!(
            world.contents(id(n)) == world.contents(id(1)),
            "seed {seed}: the copies differ"
        );
    }
}
