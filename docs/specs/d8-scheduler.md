# D8 — Placement and running containers

`orchester.md` §13. Depends on D3, D9.1–D9.2, D7.4, Q10, Q11, Q19.

After D8 a deployed container runs: one owner per container decides where
each replica goes, writes a placement, and the chosen node's reconciler
starts it through the runtime. `orchester ps` shows where everything runs.

## Shared definitions

- **Container path**: `types::ContainerPath { space: SpacePath, name: String }`, `Display` as `<space>/<name>` (add in D8.1 to `crates/types/src/spec.rs`).
- **Eligible node** for a replica: a member, `Alive` (D9), not cordoned or draining (D8.8), and, if the container has a pin, the pinned node.
- **Owner** of a container: the highest `blake3(container path ‖ node id)` over the `Alive` members the node sees. Only the owner writes placements for that container, and only while it sees a majority (§13 rules 1–2).

---

## D8.1

**Rendezvous owners.**

Steps:

1. `ContainerPath` in `types`.
2. New `crates/daemon/src/scheduler/mod.rs` and `scheduler/owner.rs`: `pub(crate) fn owner(container: &ContainerPath, alive: &[PublicKey]) -> Option<PublicKey>` and `pub(crate) fn rendezvous_order(key: &[u8], nodes: &[PublicKey]) -> Vec<PublicKey>` (highest hash first; D14 reuses it for island keepers).

Tests (write first, `scheduler::owner::tests`):

- `the_owner_is_the_same_whatever_the_order_of_nodes`.
- `losing_a_node_moves_only_its_containers` — 100 container paths over 5 nodes; remove one node; only containers it owned change owner.
- `no_alive_nodes_means_no_owner`.

---

## D8.2

**Placement records.** (Q11)

Steps:

1. New `crates/daemon/src/placement.rs`:
   ```rust
   pub(crate) struct Placement { pub container: ContainerPath, pub replica: u32, pub node: Option<[u8; 32]> /* None: unplaced */, pub fencing: u64, pub sticky: bool, pub written_by: [u8; 32] }
   ```
   Key `placements/<space>/<name>/<replica>`; the author must equal `written_by`.
   - `pub(crate) fn resolve(candidates: Vec<(AuthorId, Placement)>, is_member: impl Fn(PublicKey) -> bool) -> Option<Placement>` — pure: drop entries whose author is not `written_by` or not a member; take the highest `fencing`; on a tie the higher `blake3(container path ‖ written_by)`.
   - `PlacementStore` over the registry document: `get(container, replica) -> Option<Placement>` (all authors under the key, then `resolve`), `all() -> Vec<Placement>`, `write(&Placement)` (as this node), `changes()` (live events under `placements/`).
2. Constants: a placement's fencing is the resolved one plus 1 when an owner rewrites it.

Tests (write first, `placement::tests`):

- `the_highest_fencing_token_wins`.
- `an_entry_whose_author_is_not_its_writer_is_ignored`.
- `an_entry_of_a_non_member_is_ignored`.
- `a_tie_is_broken_the_same_way_everywhere`.
- `store_round_trips_through_the_document` (in-process node from `test_support`).

---

## D8.3

**Scoring.** (§13 "Scoring", fixed weights per Q2)

Steps:

1. `crates/daemon/src/scheduler/score.rs`:
   ```rust
   pub(crate) struct Candidate { pub node: PublicKey, pub free_memory_mb: u64, pub free_cpu_millicores: u32, pub containers: u32, pub hosts_replica_of_same_container: bool }
   pub(crate) fn choose(container: &ContainerPath, spec: &ContainerSpec, candidates: &[Candidate]) -> Option<PublicKey>
   ```
   Hard constraints: never a node that already hosts a replica of the same container (anti-affinity; with fewer eligible nodes than replicas the rest stay unplaced and `ps` says "not enough nodes"); free memory at least `resources.memory_mb` when set. Score: `free_cpu_millicores / 1000 + free_memory_mb / 1024 − containers / 10` (as `f64`); highest wins; ties by `rendezvous_order(container path)`.

Tests (write first, `scheduler::score::tests`):

- `prefers_the_node_with_more_free_resources`.
- `never_places_two_replicas_on_one_node`.
- `skips_nodes_without_enough_memory`.
- `ties_are_broken_deterministically`.

---

## D8.4

**The owner loop writes placements.**

Steps:

1. `crates/daemon/src/scheduler/owner.rs`: `pub(crate) fn plan(snapshot: &Snapshot, placements: &[Placement], liveness: &dyn Fn(PublicKey) -> Liveness, capacity: &BTreeMap<PublicKey, Capacity>, members: &[PublicKey], own_id: PublicKey, sees_majority: bool) -> Vec<Placement>` — pure; returns the placements this node must write:
   - nothing if `!sees_majority`;
   - for every container of every deployment that this node owns, for replica `0..replicas`: if the resolved placement is missing, unplaced, on a node that is not a member, or not eligible for the pin (D8.7 adds pins, D8.8 adds draining), choose a node (D8.3) and write it with `fencing + 1` (`sticky` if the pin is `Pin::Auto`); if it is on a `Dead` node, leave it for D9.4 (until D9.4: treat `Dead` like "not a member");
   - replicas with an index `>= replicas`: write them unplaced (`node: None`, `fencing + 1`).
2. A task in `run_until` runs `plan` when the snapshot, the placements, liveness or capacity change (debounced to once per second) and writes the result through `PlacementStore`.

Tests (write first, `scheduler::owner::tests`):

- `the_owner_places_every_replica_of_a_new_deployment`.
- `a_non_owner_writes_nothing`.
- `a_placement_on_a_removed_node_is_replaced_with_a_higher_fencing_token`.
- `scaling_down_unplaces_the_extra_replicas`.
- `without_a_majority_the_owner_writes_nothing`.

---

## D8.5

**The node runs what is placed on it.**

Steps:

1. New `crates/daemon/src/reconciler.rs`: `pub(crate) fn actions(desired: &[DesiredReplica], running: &[RunningReplica]) -> Vec<Action>` — pure. `DesiredReplica { container: ContainerPath, replica, fencing, spec: ContainerSpec, restarts: u32 }` (resolved placements naming this node, joined with the snapshot); `RunningReplica { container, replica, fencing, spec_hash: [u8; 32], restarts }`; `Action::{Start(DesiredReplica), Restart(DesiredReplica), Stop(ContainerPath, u32)}`. Restart when the spec hash (blake3 of postcard `ContainerSpec`) or `restarts` differ; stop replicas that are no longer desired or whose desired fencing is higher than the one they run under (it moved away and back).
2. A task applies the actions through the runtime (pull, create, start; stop, delete) and keeps `running` in memory, rebuilt at start from the runtime's list (add `list_containers` to `ContainerRuntime`, `HelperRequest::List` appended, the mock updated).
3. Node report `status/<id>` (Q10): `NodeContainers { node_id: [u8; 32], containers: Vec<ContainerReport> }` with `ContainerReport { container: ContainerPath, replica: u32, fencing: u64, status: ContainerStatus, message: Option<String>, address: Option<Ipv4Addr> /* D6 */ }`, rewritten after every change and every 30 s. The free capacity in heartbeats (D9.1) comes from `/proc/meminfo` and the sum of `cpu_millicores` of running replicas against the node's CPU count × 1000.

Tests (write first):

- `reconciler::tests::starts_what_is_missing_and_stops_what_is_extra`.
- `reconciler::tests::a_changed_spec_or_a_redeploy_restarts`.
- `reconciler::tests::a_replica_that_moved_away_is_stopped`.
- `a_deployed_container_starts_on_one_node` in `crates/testkit/tests/scheduler.rs` — `TestCluster::start(3)` with mock runtimes; deploy one container with 2 replicas; within 10 s exactly two different nodes' mocks recorded `create_container` + `start_container` for it (expose each node's mock from `TestNode`).

---

## D8.6

**`orchester ps`, and the first container on a real node.**

Steps:

1. Append `ControlRequest::Containers { space: Option<SpacePath> }` and `ControlResponse::Containers { containers: Vec<types::ContainerEntry> }` (`ContainerEntry { container: ContainerPath, replica, node: Option<[u8; 32]>, node_name: Option<String>, status: Option<ContainerStatus>, message: Option<String> }`) joining placements and `status/` reports.
2. `crates/orchester/src/ps.rs`: `orchester ps [<space>] [--via|--local|--iroh]`, table `CONTAINER  REPLICA  NODE  STATUS`, `STATUS` is the runtime status, `pending` without a report, `unplaced: <reason>` without a node.

Tests (write first):

- `ps::tests::render_lists_containers_sorted_by_path_and_replica`.
- e2e `crates/e2e/tests/scheduler.rs`: `a_deployed_container_runs_on_a_node` — 2 nodes, deploy `registry:5000/orchester-test:1`; `ps` eventually shows it `Running`.
- e2e `replicas_spread_over_nodes` — 3 nodes, 2 replicas: two different nodes.
- e2e `undeploy_stops_the_containers` — `ps` empty and the node's runtime lists nothing (`orchester helper check --list`, add the flag) after `undeploy`.

---

## D8.7

**Pins.**

Steps:

1. Append `Operation::SetPin { container: ContainerPath, pin: types::Pin, seq: u64 }` and `Operation::ClearPin { container, seq: u64 }` (right `pin`); `types::ObjectKey` appends `Pin(ContainerPath)`; `Snapshot` appends `pins: BTreeMap<ContainerPath, PinInfo>`. An operator pin wins over the `pin` field in `compose.rhai`.
2. Resolution: `Pin::NodeId(prefix)` matches the one member whose id starts with the prefix (at least 8 hex characters); `Pin::Node(name)` the one member with that name (D9.3). No match or several: the replica stays unplaced with "pin {pin} matches no node" / "matches several nodes".
3. `orchester pin set <container> <node>` (by name or id prefix), `pin set <container> --auto`, `pin clear <container>`, `pin show <container>`, with `TargetArgs` and signing args.

Tests (write first):

- `scheduler::owner::tests::a_pinned_replica_goes_only_to_its_node`.
- `scheduler::owner::tests::an_ambiguous_name_leaves_the_replica_unplaced`.
- `fold::tests::set_and_clear_pin`.
- e2e `pin_set_moves_a_container_to_the_named_node` (in `scheduler.rs`).

---

## D8.8

**Drain and cordon.**

Steps:

1. Append `Operation::SetNodeState { node: [u8; 32], state: NodeState, seq: u64 }` with `types::NodeState { Active, Cordoned, Draining }` (right `nodes`); `ObjectKey` appends `NodeState([u8; 32])`; `Snapshot` appends `node_states`.
2. `scheduler::owner::plan` (D8.4) gains a last parameter `node_states: &BTreeMap<PublicKey, NodeState>` (from `Snapshot::node_states`; a missing node is `Active`). Owners never choose cordoned or draining nodes; a placement on a draining node counts as one to replace, but owners move replicas off draining nodes one per container per 10 s (so a container with several replicas keeps some running). Update the D8.4 tests' calls with an empty map; their assertions do not change.
3. `orchester node cordon <id>`, `node drain <id> [--cancel]` (cancel sets `Active`). `nodes` shows the state in `STATUS` (`alive, draining`).

Tests (write first):

- `scheduler::owner::tests::a_draining_node_is_emptied_and_a_cordoned_one_keeps_its_replicas`.
- e2e `drain_moves_containers_off_a_node` (in `scheduler.rs`).

---

## D8.9

**`orchester logs`.**

Steps:

1. Append `ControlRequest::Logs { container: ContainerPath, replica: u32, lines: u32 }` and `ControlResponse::Logs { lines: Vec<String> }` (the last `lines` lines; following is deferred).
2. The node answers only for replicas it runs ("Replica {n} of {container} does not run on this node; it runs on {node}"). The CLI finds the node with `ps` data, then asks that node (`--via` its SSH target from the cluster file, or over iroh).
3. `orchester logs <container> [--replica N] [--lines 100]`.

Tests (write first):

- e2e `logs_show_the_output_of_a_container` (in `scheduler.rs`) — deploy the test image with `command: ["busybox", "sh", "-c", "echo started; exec busybox httpd -f -p 8080"]` (the image's own `CMD` from D7.2 stays as it is); `logs my-app/web` contains `started`.
