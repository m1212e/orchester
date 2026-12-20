# D9 — Failure detection and self-healing

`orchester.md` §8 (failure detection), §13 (majority, self-healing).
Part 1 (D9.1–D9.3) comes before D8, part 2 (D9.4–D9.6) after it (Q1).
Depends on D2.3.

---

## D9.1

**Heartbeats and a liveness state machine.**

Steps:

1. Payload on `Topic::Health`, in `crates/daemon/src/gossip/messages.rs` (only grows at the end):
   ```rust
   pub(crate) enum HealthMessage {
       Heartbeat { sequence: u64, free_memory_mb: u64, free_cpu_millicores: u32, containers: u32 },
   }
   ```
   (Capacity rides along so D8 owners need no second topic.)
2. New `crates/daemon/src/health.rs` with a pure state machine:
   ```rust
   pub(crate) struct LivenessConfig { pub interval: Duration /* 2 s */, pub suspect_after: u32 /* 3 missed */, pub dead_after: u32 /* 8 more missed */, pub recover_after: u32 /* 2 heartbeats */ }
   pub enum Liveness { Alive, Suspect, Dead }        // in types::state, for the control socket
   pub(crate) struct Tracker { … }
   impl Tracker {
       pub(crate) fn heartbeat(&mut self, node: PublicKey, now: Instant, capacity: Capacity);
       pub(crate) fn tick(&mut self, members: &[PublicKey], now: Instant);   // moves states on missed intervals
       pub(crate) fn liveness(&self, node: PublicKey) -> Liveness;
       pub(crate) fn alive(&self) -> Vec<PublicKey>;
   }
   ```
   Rules: a member never heard from since this node started is `Suspect` until its first heartbeat or `dead_after` intervals; `Alive` → `Suspect` after `suspect_after` missed intervals; `Suspect` → `Dead` after `dead_after` more; `Suspect`/`Dead` → `Alive` only after `recover_after` heartbeats within `2 × interval` each (hysteresis). The node itself is always `Alive`. Values are constants in `health.rs` (no config yet).
3. A task in `run_until` broadcasts a heartbeat every `interval` and feeds received heartbeats and a 1 s `tick` into a `Tracker` behind `Arc<Mutex<_>>` in the `Node` handle.

Tests (write first, `health::tests`, driving `Instant`s by hand):

- `a_silent_node_becomes_suspect_then_dead`.
- `a_dead_node_needs_two_heartbeats_to_be_alive_again`.
- `one_late_heartbeat_does_not_flap` — a single heartbeat after `Suspect` keeps it `Suspect`.
- `a_new_member_starts_suspect`.

---

## D9.2

**Majority.**

Steps:

1. `Tracker::sees_majority(&self, members: &[PublicKey]) -> bool` — the number of `Alive` members (self included) is greater than `members.len() / 2`. For a single-node cluster it is true; for two nodes both must be alive.
2. `Node::sees_majority()` helper using the registry's member list.

Tests (write first):

- `health::tests::majority_counts_self_and_needs_more_than_half` — 1 of 1 true; 1 of 2 false; 2 of 3 true; 2 of 4 false.

---

## D9.3

**`orchester nodes` shows names and liveness.**

Steps:

1. Node names (Q10): the daemon writes `names/<id>` (postcard `NodeName { node_id: [u8; 32], name: String }`, the machine's hostname from `/proc/sys/kernel/hostname`, trimmed, at most 63 bytes) at every start; `NodeRegistry::names() -> BTreeMap<PublicKey, String>` reads them with the author check of `list_nodes`.
2. Append `ControlRequest::NodeStatus` and `ControlResponse::NodeStatus { nodes: Vec<types::NodeStatusEntry> }` (`NodeStatusEntry { entry: NodeRegistryEntry, name: Option<String>, liveness: Liveness }`). Keep `Nodes` unchanged for old CLIs.
3. `orchester nodes` uses `NodeStatus` and renders `NODE ID  NAME  STATUS  ADDRESSES  CAPABILITIES` (`STATUS` is `alive`, `suspect` or `dead`; `NAME` `-` if none).

Tests (write first):

- `nodes::tests::render_shows_name_and_status` (update `render_lists_nodes_sorted_by_id` only by adding columns — it must keep passing as written or be extended, not weakened).
- e2e (`crates/e2e/tests/cluster.rs`) `nodes_shows_a_stopped_node_as_dead` — 3 nodes; stop node3's container (`docker compose stop`, through a new `Cluster::stop(n)` helper in `crates/e2e/src/lib.rs`); `nodes --via node1` eventually shows node3 `dead` and the others `alive`, and shows hostnames `node1`…`node3`.

---

## D9.4

**Owners reschedule replicas of dead nodes.** (After D8.)

D8's owner loop already treats a placement on a node that is not `Alive`
as unplaced. This task makes the rules of §13 explicit and tested.

Steps:

1. In `crates/daemon/src/scheduler/owner.rs` (D8.4), a replica is moved only if its node is `Dead` (not merely `Suspect`), the owner sees a majority (D9.2), and the replica is not `sticky` (Q11). Sticky replicas wait for their node; the reason is reported in `ps` (`waiting for node <name>`).
2. When a dead node comes back, its reconciler (D8.5) stops replicas whose newest placement names another node (it reads the placements; fencing).

Tests (write first, `scheduler::owner::tests`):

- `a_replica_on_a_dead_node_moves`.
- `a_replica_on_a_suspect_node_stays`.
- `without_a_majority_nothing_moves`.
- `a_sticky_replica_waits_for_its_node`.

---

## D9.5

**Self-healing end to end.**

Tests (write first, e2e `crates/e2e/tests/healing.rs`; uses the real runtime from D7):

- `a_container_moves_when_its_node_stops` — 3 nodes, deploy one container, find its node with `ps`, stop that machine; within 60 s `ps` shows it running on another node.
- `a_returning_node_stops_its_moved_container` — continue: start the machine again; its daemon stops the old replica (`ps` shows exactly one running replica; the returning node's runtime lists it stopped).

Steps:

1. `crates/e2e/src/lib.rs`: `pub fn start_machine(&self, n: usize)` — `docker compose -p <project> start node<n>`, then wait (up to 60 s) until the machine's healthcheck passes and its daemon answers `orchester nodes --local` (the node entrypoint restarts the user service on boot, so no extra start command is needed). Pair it with `Cluster::stop(n)` from D9.3.
2. No daemon change is expected: D8.5 (reconciler), D9.2 (majority) and D9.4 (moving dead replicas, fencing) should make both tests pass. If a test fails because of daemon behaviour, the bug is in the module that owns it: first add a unit test there that fails for the same reason (named in the PR, not in `done_when`), then fix it. A fix that needs a wire or `redb` change is a question (README).

---

## D9.6

**The minority side starts nothing.**

Tests (write first, e2e `healing.rs`):

- `the_minority_side_of_a_partition_starts_nothing` — 3 nodes, deploy one container with one replica (no pin) and find its node A with `ps`; cut A off from the other two; the majority side moves the container to one of them within 60 s; A, alone, keeps running its replica but writes no placement (`ps --local` on A shows the same placements as before the cut). After healing the partition, within 60 s exactly one replica runs (`ps` from a majority node) and A's runtime lists its old replica stopped (`orchester helper check --list` on A).

Steps:

1. `crates/e2e/src/lib.rs`: `pub fn partition(&self, alone: &[usize])` — for each machine `n` in `alone`, `docker network disconnect <project>_default <project>-node<n>-1` (the compose project's default network and container name; `<project>` is `Cluster::project`). The admin machine stays on the network, so it reaches the other side; commands for a cut-off node run through `cluster.node(n, …)` (`docker compose exec`, which does not use the network). `pub fn heal(&self)` reconnects every machine it disconnected (remember them in a `RefCell<Vec<usize>>`); `Drop` heals before `down`.
2. No daemon change is expected (D9.2 majority, D9.4, D8.4 fencing). If the test fails because of daemon behaviour, proceed as in D9.5 step 2.
