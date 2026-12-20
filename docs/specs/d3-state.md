# D3 — Cluster state: signed operations, the fold, deploy

`orchester.md` §7 (signed operations), §8 (state model). Shared design and
the `state` crate layout are in `roadmap.md`. Depends on Q3 (answered: a
separate state document with a retention policy), Q4, Q5, Q19.

After D3, `orchester deploy <dir>` signs the desired state with the root key,
every node folds the same set of operations into the same snapshot, and
`orchester deployments` lists it. Nothing runs containers yet (D8).

Only the root key can sign operations in D3; delegated keys come in D4.

---

## D3.1

**The `state` crate: clock, operation envelope, payload enum.**

Steps:

1. New crate `crates/state` (add to the workspace `members`). Dependencies: `serde`, `postcard`, `anyhow`, `thiserror`, `blake3`, `ssh-key` (workspace, features `crypto`), `types`, `data-encoding`. Dev-dependency: none beyond what tests need. `lib.rs` declares `mod hlc; mod operation;` and re-exports their public items.
2. `crates/state/src/hlc.rs`:
   ```rust
   #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
   pub struct Hlc { pub wall_ms: u64, pub logical: u32 }
   impl Hlc {
       /// A clock after `last` (if any) and not before `now_ms`.
       pub fn next(now_ms: u64, last: Option<Hlc>) -> Hlc;
       /// `next` with the system clock.
       pub fn now(last: Option<Hlc>) -> Hlc;
   }
   ```
   `next`: if `last` is `None` or `now_ms > last.wall_ms`, `{ now_ms, 0 }`; else `{ last.wall_ms, last.logical + 1 }` (saturating).
3. `crates/state/src/operation.rs`:
   - `pub struct OpHash(pub [u8; 32])` (`Copy`, `Ord`, `Hash`, serde) with `Display`/`FromStr` as 64 lowercase hex characters (`data_encoding::HEXLOWER`).
   - `pub const OPERATION_NAMESPACE: &str = "orchester-operation";` and `pub const SCHEMA_VERSION: u16 = 1;`
   - The envelope from Q4:
     ```rust
     pub struct SignedOperation {
         pub schema_version: u16,
         pub payload: Vec<u8>,   // postcard of Operation
         pub token: Vec<u8>,     // Biscuit chain; empty for the root key
         pub clock: Hlc,
         pub signature: String,  // PEM sshsig over signed_bytes()
     }
     ```
     Methods: `signed_bytes(schema_version, payload, token, clock) -> Vec<u8>` (postcard of the tuple, a free function so signers on the CLI side can call it before a signature exists); `hash(&self) -> OpHash` (blake3 of postcard of the whole struct); `signer(&self) -> anyhow::Result<ssh_key::PublicKey>`; `verify(&self) -> anyhow::Result<(ssh_key::PublicKey, Operation)>` — checks the `sshsig` against the key inside it in `OPERATION_NAMESPACE`, then decodes the payload (decode only after the signature checks out; an unknown `schema_version` fails with "unknown schema version {n}"); `to_bytes`/`from_bytes` (postcard); `encode`/`decode` (base64url without padding, like `daemon::signed::Signed::encode`).
     Use `daemon::signed::SIGNATURE_HASH` semantics (SHA-512) but define the constant here (`state` must not depend on `daemon`).
   - `#[cfg(any(test, feature = "test-util"))] pub fn sign_with(key: &ssh_key::PrivateKey, operation: &Operation, token: Vec<u8>, clock: Hlc) -> SignedOperation`. Add the `test-util` feature to `Cargo.toml`.
   - The payload enum (only grows at the end; later phases append):
     ```rust
     pub enum Operation {
         Deploy { root: SpacePath, containers: Vec<types::Container>, seq: u64 },
         Undeploy { root: SpacePath, seq: u64 },
         Redeploy { root: SpacePath, seq: u64 },
     }
     ```
4. Freeze the spec layout before the first operation stores it (Q20). In `crates/types/src/spec.rs` append, each `#[serde(default)]`: `ContainerSpec::command: Option<Vec<String>>` (overrides the image's command), `ContainerSpec::power: Option<AwakeWhen>` with `pub enum AwakeWhen { Running, Busy { busy_check: Option<Vec<String>> } }` (§19), and `VolumeSpec::host_path: Option<String>` (static volumes, D16). Register `AwakeWhen` as a static module in `crates/compose/src/engine.rs` like `Pin` (`AwakeWhen::Running`, `AwakeWhen::Busy(#{ busy_check: [...] })`), and extend `a_full_spec_survives_a_postcard_round_trip` to set the new fields.
5. Delete the stub `crates/types/src/operation.rs` and its `mod`/`pub use` in `crates/types/src/lib.rs` (nothing uses it).

Tests (write first):

- `hlc::tests::next_is_after_the_last_clock_even_if_the_wall_clock_went_back` — `next(5, Some({10, 3}))` is `{10, 4}`; `next(11, Some({10, 3}))` is `{11, 0}`; clocks order by wall then logical.
- `operation::tests::a_signed_operation_verifies_and_names_its_signer` — sign a `Deploy` with a random Ed25519 `ssh_key::PrivateKey`; `verify` returns that public key and the same operation.
- `operation::tests::a_tampered_field_fails_verification` — changing `payload`, `token` or `clock` after signing each makes `verify` fail.
- `operation::tests::a_signature_in_another_namespace_fails` — an `sshsig` over the same `signed_bytes` in namespace `orchester-join` does not verify.
- `operation::tests::the_hash_is_the_hex_key_and_changes_with_the_signature` — `OpHash` round-trips through `Display`/`FromStr`; two signatures of the same operation at different clocks have different hashes.
- `compose` `tests/compose.rs` `command_and_power_are_read_from_rhai` — a container with `command: ["sh", "-c", "echo hi"]` and `power: AwakeWhen::Busy(#{ busy_check: ["true"] })` evaluates to those values.

---

## D3.2

**The deterministic fold.** (`orchester.md` §7 points 2–4)

Steps:

1. `crates/state/src/snapshot.rs`:
   ```rust
   pub struct Snapshot {
       pub deployments: BTreeMap<SpacePath, Deployment>,
       pub deleted_deployments: BTreeMap<SpacePath, Tombstone>,
       pub outcomes: BTreeMap<OpHash, Outcome>,
   }
   pub struct Deployment { pub version: OpHash, pub seq: u64, pub deploy_seq: u64, pub containers: Vec<types::Container>, pub restarts: u32 }
   pub struct Tombstone { pub seq: u64, pub version: OpHash }   // a deleted object
   pub enum Outcome { Applied, Conflict { current: Option<OpHash> }, Invalid { reason: String } }
   ```
   All derive `Debug, Clone, PartialEq, Default (Snapshot), Serialize, Deserialize`.
2. `crates/state/src/auth.rs`: `pub struct Authority { pub root_key: ssh_key::PublicKey }` and `pub(crate) fn authorize(signer: &ssh_key::PublicKey, token: &[u8], operation: &Operation, authority: &Authority) -> Result<(), String>`. D3 rule: the signer's key data equals the root key's and `token` is empty; otherwise `Err("not signed by the root key")`. (D4 replaces the body.)
3. `crates/state/src/fold.rs`: `pub fn fold(ops: &BTreeMap<OpHash, SignedOperation>, authority: &Authority) -> Snapshot`.
   - First, for every entry: if the map key is not `op.hash()`, `Invalid("stored under another hash")`. Else `verify()`; on error `Invalid(<error>)`. Else `authorize`; on error `Invalid(<reason>)`. Else `validate` (below); on error `Invalid(<reason>)`. These checks look at one operation only, never at the state, so their result does not depend on order.
   - Then group the remaining operations by object (`fn object_of(&Operation) -> ObjectId`, an exhaustive `match` with no `_` arm, so every variant a later phase appends must name its object or the crate does not compile). Objects are folded independently of each other. Within an object, take its operations in `(seq, clock, hash)` order.
   - `validate` for `Deploy`: `root` has exactly one segment; at least one container; every container's `space` is `root` or starts with `root/`; every name passes `types::is_valid_segment`; no two containers share `(space, name)`. Reason texts: "the root space must be one segment", "a deployment needs at least one container", "container {space}/{name} is outside {root}", "container name {name} is not valid", "container {space}/{name} is defined twice".
   - Apply: the object is the deployment `root` (Q5). Let `current = deployments.get(root).map(|d| d.version)`.
     Objects are versioned by a per-object sequence number (`seq`, see "Retention" in `roadmap.md`): the signer sets it to the current `seq` + 1 (the first operation on an object has `seq` 1). The fold keeps, per object, the current `seq` and the hash of the operation that set it; a deleted object keeps its `seq` (a tombstone), so a deploy after an undeploy continues the count.
     - For each `seq` value, in ascending order, the first operation (in `(clock, hash)` order) is the candidate; every other operation with the same `seq` is `Conflict { current: Some(candidate hash) }` (someone else changed the object at the same time, or an old operation was re-signed).
     - The candidate applies on top of the current state. Its `seq` may be more than current + 1: the operations in between were pruned by retention (D3.7) or have not synced yet, and the state an operation sets does not depend on them (below). So every node that holds the same retained set gets the same result, and a node that is missing an older operation converges once it arrives.
     - `Deploy` sets `{ version: hash, seq, deploy_seq: seq, containers, restarts: 0 }` (allowed on a missing, deleted or live deployment). `Redeploy` needs a live deployment (else `Invalid("no deployment named {root}")`) and sets `version = hash`, `seq`, `restarts = seq - deploy_seq` (the number of operations since the deploy, which are all redeploys; so the count does not depend on pruning). `Undeploy` deletes the deployment, keeping the tombstone; when its `seq` is exactly current + 1 it needs a live deployment (else `Invalid("no deployment named {root}")`), after a gap it applies as a tombstone without that check (the deploy it removes may have been pruned).
     - An authorized signer can set any `seq`, also a very high one; that is no new power, because the same signer may change the object anyway. `seq` 0 is `Invalid("sequence 0 is not allowed")`.
   - Record every outcome in `outcomes`. Log nothing (pure); callers log.
4. Re-export `fold`, `Snapshot`, `Deployment`, `Outcome`, `Authority` from `lib.rs`.

Tests (write first, in `fold::tests`; sign with a test root key and `sign_with`):

- `the_same_operations_fold_to_the_same_snapshot_in_any_order` — five operations (two deploys of different roots, a redeploy, an undeploy, one conflicting deploy); build the `BTreeMap` from every permutation of insertion (or from a reversed and a shuffled list) and assert equal snapshots.
- `an_operation_not_signed_by_the_root_key_is_invalid` — signed by another key: `Invalid("not signed by the root key")`, no deployment.
- `a_second_operation_with_the_same_seq_conflicts` — deploy A (`seq` 1), deploy B (`seq` 2), deploy C (`seq` 2, later clock): C is `Conflict`, the deployment is B's.
- `an_old_operation_cannot_roll_back_a_deployment` — a first deploy (`seq` 1) re-signed with a later clock after `seq` 2 exists: `Conflict`.
- `a_gap_in_the_sequence_applies_on_top` — deploy (`seq` 1), then a deploy with `seq` 4 (2 and 3 never arrive): the deployment is the `seq` 4 one; a redeploy with `seq` 6 counts `restarts == 2`.
- `a_deploy_after_an_undeploy_continues_the_sequence` — deploy (1), undeploy (2), deploy (3) applies; a replayed deploy with `seq` 1 conflicts.
- `undeploy_removes_and_redeploy_counts_restarts` — deploy, redeploy twice: `restarts == 2`, `version` is the last redeploy's hash; undeploy: gone.
- `a_deploy_with_a_container_outside_its_root_is_invalid` — container in `other/x` under root `my-app`: `Invalid("container other/x is outside my-app")`.
- `an_entry_under_the_wrong_hash_is_invalid`.

---

## D3.3

**The daemon folds the operations in the state document.**

Steps:

1. `crates/daemon/Cargo.toml`: depend on `state = { path = "../state" }`; dev-dependency `state` with feature `test-util`.
2. Move the private `TestNode`/`test_node` helpers from `node_registry::tests` into a new `#[cfg(test)] pub(crate) mod test_support;` (`crates/daemon/src/test_support.rs`) so other modules' tests can build in-process nodes. `node_registry` tests use it from there; no test changes otherwise.
3. **The state document** (Q3): a second iroh-docs document holding only `ops/` entries. The founder creates it on its first daemon start (when the registry has no valid `state-doc` entry yet) and writes its write ticket into the registry under the key `state-doc`, as its own author. That entry counts only if its author is the founder (`ClusterId::is_founder`), so no other member can point the cluster at another document; every member already holds the registry's write capability, so sharing the state ticket there grants nothing new. Every node opens the document from that entry (import the namespace once, then remember its id in `redb` as `state_id`, a new `StoredValue` in `crates/db/src/registry.rs` beside `registry_id`) and syncs it with the same peers as the registry. The join protocol does not change. `NodeRegistry` gets `pub(crate)` accessors `blobs()`, `root_key()` and `fn state_ticket(&self) -> Option<DocTicket>`.
4. New `crates/daemon/src/cluster_state.rs`:
   ```rust
   const OPS_PREFIX: &[u8] = b"ops/";
   const MAX_OPERATION_BYTES: u64 = 1024 * 1024;

   #[derive(Debug, Clone)]
   pub(crate) struct ClusterState { /* registry handle, watch::Sender<Arc<Snapshot>>, Arc<Mutex<BTreeMap<OpHash, SignedOperation>>> */ }

   impl ClusterState {
       /// Reads every `ops/` entry, folds, publishes, and keeps folding as entries arrive.
       pub(crate) async fn start(registry: &NodeRegistry, docs: &DocsApi) -> anyhow::Result<Self>;
       /// Verifies the signature (not the authorization), writes `ops/<hex hash>` as this node's author, returns the hash.
       pub(crate) async fn submit(&self, operation: &SignedOperation) -> anyhow::Result<OpHash>;
       pub(crate) fn snapshot(&self) -> Arc<Snapshot>;
       pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<Arc<Snapshot>>;
   }
   ```
   - All of this runs on the state document, not the registry.
   - Reading: subscribe to the document's live events first, then query `Query::key_prefix(OPS_PREFIX)` over all authors (any member may have written an operation). For each entry: skip it if its content size exceeds `MAX_OPERATION_BYTES`; get the content (content still downloading counts at `ContentReady`, the pattern of `NodeRegistry::removal_candidates`); decode `SignedOperation`; keep it under the hash parsed from the key. Two entries under the same key from different authors are the same bytes or one is wrong: keep the one whose bytes hash to the key.
   - After each change, `state::fold` with `Authority { root_key }` and `send_replace` the new snapshot. Log each new `Invalid` and `Conflict` outcome once at `warn`/`info` with its hash.
   - `submit` refuses an operation whose `verify()` fails ("The operation is not validly signed: …"), and is idempotent (same hash written twice is fine).
5. New `crates/daemon/src/node.rs`: `#[derive(Debug, Clone)] pub(crate) struct Node { pub(crate) registry: NodeRegistry, pub(crate) state: ClusterState }`. `run_until` builds it after `NodeRegistry::open` and starts `ClusterState` after the first sync (a joining node folds what it synced). The control server gets the `Node` (see D3.4; until then keep passing the registry).

Tests (write first, `cluster_state::tests`, using `test_support`):

- `a_submitted_operation_is_folded_into_the_snapshot` — founder submits a root-signed `Deploy`; `snapshot().deployments` has it and its outcome is `Applied`.
- `an_operation_synced_from_another_node_is_folded` — founder and a joined member syncing; an operation submitted on the founder appears in the member's snapshot (poll up to 10 s).
- `an_entry_stored_under_the_wrong_hash_is_ignored` — write a valid operation under `ops/<other hash>` directly with `doc.set_bytes`; the deployment does not appear and the outcome under that key is `Invalid`.
- `submit_refuses_a_bad_signature` — tampered payload: error contains "not validly signed", nothing written.
- `the_state_document_is_the_one_the_founder_named` — a member writes its own `state-doc` entry pointing at another document; nodes keep using the founder's.

---

## D3.4

**Control requests for operations and deployments.**

Steps:

1. New `crates/types/src/state.rs` (exported from `lib.rs`):
   ```rust
   pub enum ObjectKey { Deployment(SpacePath) }               // grows at the end (D8, D10, D12, D14)
   pub enum OperationStatus { Unknown, Applied, Conflict { current: Option<[u8; 32]> }, Invalid { reason: String } }
   pub struct DeploymentInfo { pub root: SpacePath, pub version: [u8; 32], pub containers: Vec<Container>, pub restarts: u32 }
   ```
2. `crates/types/src/control.rs`, append in this order — `ControlRequest`: `SubmitOperation { operation: Vec<u8> }`, `OperationStatus { hash: [u8; 32] }`, `ObjectVersion { object: ObjectKey }`, `Deployments`. `ControlResponse`: `OperationSubmitted { hash: [u8; 32] }`, `OperationStatus { status: OperationStatus }`, `ObjectVersion { seq: u64, live: bool }` (`seq` 0 for an object that never existed; `live` false for a missing or deleted one), `Deployments { deployments: Vec<DeploymentInfo> }`.
3. `crates/daemon/src/control.rs`: raise `MAX_REQUEST_BYTES` to 1 MiB (a deploy carries every container spec). Extend the `Cluster` trait with `submit_operation`, `operation_status`, `object_version`, `deployments`; implement `Cluster` for `Node` (D3.3) instead of `NodeRegistry`, and pass the `Node` to `ControlServer::start` in `run_until`. A hash not in `snapshot.outcomes` is `Unknown`. Add client functions `submit_operation(path, &SignedOperation) -> OpHash`, `operation_status(path, OpHash) -> OperationStatus`, `object_version(path, ObjectKey) -> (u64, bool)`, `deployments(path) -> Vec<DeploymentInfo>` (sorted by root).
4. Extend the tests' `FakeCluster` with the new methods.

Tests (write first):

- `control::tests::submits_an_operation_and_reports_its_status` — `FakeCluster` records the submitted bytes and returns `Applied` for that hash; the client functions round-trip.
- `control::tests::a_request_larger_than_the_limit_is_refused` — 1 MiB + 1 byte: the server answers nothing and logs (the client gets an error).
- `an_operation_submitted_to_one_node_is_applied_on_all` in a new `crates/testkit/tests/state.rs` — `TestCluster::start(3)`, submit a root-signed deploy to node 1 (`state::sign_with` with `cluster.root_key`), every node's `control::deployments` lists it within 10 s. Add `state` (feature `test-util`) as a dependency of `testkit`.

---

## D3.5

**`orchester deploy` and `orchester deployments`.**

Steps:

1. `crates/orchester/src/root_key.rs`: `pub fn sign_operation(args: &RootKeyArgs, operation: &state::Operation, token: Vec<u8>) -> anyhow::Result<state::SignedOperation>` — clock `Hlc::now(None)`, payload postcard, `sshsig` through the agent in `state::OPERATION_NAMESPACE` over `state::signed_bytes(..)` (same steps as `sign`).
2. New hidden plumbing command `crates/orchester/src/op.rs` (`#[command(hide = true)] Op { command: OpCommand }` in `main.rs`), all `--local` only, talking to the control socket:
   - `op submit --local --op-file <file|->` — reads an encoded `SignedOperation`, prints the hex hash.
   - `op status --local <hash>` — prints one line: `applied`, `unknown`, `conflict <hex|none>` or `invalid <reason>`.
   - `op version --local <object>` — object as `deployment:<root>`; prints `<seq> live` or `<seq> gone`.
   Put the line format in `fn format_status(&OperationStatus) -> String` / `fn parse_status(&str) -> anyhow::Result<OperationStatus>` and `ObjectKey` parsing/printing in `op.rs`.
3. `crates/orchester/src/remote.rs`: `Remote::submit_operation(&self, encoded: &str) -> anyhow::Result<OpHash>`, `operation_status(&self, OpHash) -> anyhow::Result<OperationStatus>`, `object_version(&self, &ObjectKey) -> anyhow::Result<(u64, bool)>`, `deployments(&self) -> anyhow::Result<String>` (runs `deployments --local`).
4. New `crates/orchester/src/ops.rs`: `pub fn submit(target: &TargetArgs, config: &AppConfig, root_key: &RootKeyArgs, object: ObjectKey, build: impl Fn(u64 /* next seq */, bool /* live */) -> anyhow::Result<state::Operation>) -> anyhow::Result<(OpHash, OperationStatus)>` — on one node (`on_any_node`; `--local` uses the control socket directly): read the object version, build and sign the operation, submit it, poll its status every 500 ms until it is not `Unknown` (30 s timeout: "The node did not apply the operation within 30 s"), return it. All later CLI commands that change the cluster use this.
5. `crates/orchester/src/deploy.rs`: `DeployArgs` gains `#[command(flatten)] target: TargetArgs` and `#[command(flatten)] root_key: RootKeyArgs`; `handle` becomes async and takes the config. Evaluate with `compose::evaluate` (on errors print each like `validate` does and fail with "Not deployed: {n} error(s) in the compose files"); the root is the directory's name as a `SpacePath`; build `Deploy { root, containers, seq: current + 1 }`. Output: `Deployed my-app (version 1a2b3c4d)`; on `Conflict`: fail with "my-app was changed by someone else at the same time. Run the command again."; on `Invalid`: fail with "The cluster refused the deployment: {reason}".
6. New command `crates/orchester/src/deployments.rs` (`orchester deployments [--via|--local]`), like `nodes.rs`: `--local` asks the control socket and prints `render(&[DeploymentInfo])`; otherwise prints a node's table. Columns `ROOT`, `VERSION` (first 8 hex), `CONTAINERS` (count), `RESTARTS`, sorted by root.
7. `orchester` depends on `state` and `compose` (already) and `types`.

Tests (write first):

- `op::tests::status_lines_round_trip` — every `OperationStatus` variant through `format_status`/`parse_status`.
- `deployments::tests::render_lists_deployments_sorted_by_root`.
- e2e, new file `crates/e2e/tests/deploy.rs`: `deploy_records_a_deployment_that_every_node_lists` — 2 nodes; write `/tmp/my-app/compose.rhai` with one container on the admin machine (`cluster.exec("admin", &["sh", "-c", "mkdir -p /tmp/my-app && cat > /tmp/my-app/compose.rhai"], Some(..))`); `deploy /tmp/my-app` succeeds with "Deployed my-app"; `deployments --via node2` eventually lists `my-app`.
- e2e `deploy_refuses_a_broken_compose_file_and_changes_nothing` — an unknown field: fails with "Not deployed", `deployments` lists nothing.

---

## D3.6

**`orchester undeploy` and `orchester redeploy`.**

Steps:

1. `crates/orchester/src/undeploy.rs` and `redeploy.rs`: like `deploy`, with `TargetArgs` and `RootKeyArgs`; the argument is the root space name. Build `Undeploy`/`Redeploy { root, seq }` through `ops::submit`; if the deployment is not live, fail with "No deployment named {name}" without signing.
2. Output: `Undeployed my-app`, `Redeployed my-app (restart 1)` (restart count from `deployments` after it applied, or from the status — choose and rule).

Tests (write first):

- e2e (`crates/e2e/tests/deploy.rs`): `undeploy_removes_the_deployment_everywhere` — deploy, undeploy, both nodes list nothing.
- e2e `redeploy_counts_a_restart` — deploy, redeploy: `deployments` shows `RESTARTS` 1.
- e2e `undeploy_of_an_unknown_name_fails` — error contains "No deployment named".

---

## D3.7

**Retention: the state document stays small.** (Q3, rules in `roadmap.md` "Retention")

Steps:

1. `crates/state/src/retention.rs`: pure `pub fn retained(ops: &BTreeMap<OpHash, SignedOperation>, authority: &Authority) -> BTreeSet<OpHash>` implementing the rules in `roadmap.md` "Retention". It looks only at the operation set and the authority, never at a snapshot, so there is no circle between fold and retention:
   - An operation that passes the one-operation checks of D3.2 (hash, signature, authorization, `validate`) is a *candidate*. Per object (`object_of`), keep the candidates whose `seq` is among the 5 highest distinct `seq` values of that object, plus the object's *anchor* (`fn anchor_of`, an exhaustive `match` like `object_of`: for a deployment, its `Deploy` with the highest `seq` unless an `Undeploy` has a higher one; `None` for every other object until a phase says otherwise), plus the operations that later phases list as always kept (`RegisterKey`, `RevokeKey`, …). Of the kept candidates, the losers of a `seq` (same `seq`, not the first) are dropped once their clock is more than 30 days before the newest clock in the set.
   - Every other operation (not a candidate, or below the window) is kept only while its clock is at most 30 days before the newest clock in the set, so its outcome can still be reported, and dropped after that.
   - `retained(retained set)` equals the retained set (idempotent), so pruning never changes the result.
   `fold` first computes `retained` and folds only that set (so every node folds the same set whether or not it already deleted the entries). An operation that is not retained gets no `Applied`: it is `Conflict { current }` if it is a candidate below its object's window (an old version, or a replayed one), otherwise its D3.2 outcome. `Snapshot` reports `pruned: usize`.
2. `ClusterState`: after each fold, delete this node's own entries (`doc.del(author, key)`) for operations that are no longer retained. Entries other members wrote are deleted by those members running the same rule; entries of removed nodes stay on disk but never count.
3. Log once per run how many operations were pruned.

Tests (write first):

- `retention::tests::keeps_the_last_five_versions_of_an_object`.
- `retention::tests::keeps_tombstones_and_root_statements`.
- `retention::tests::drops_conflicts_and_invalid_operations_after_thirty_days_of_cluster_time`.
- `fold::tests::pruning_does_not_change_the_snapshot` — fold of all operations and fold of only the retained ones give the same deployments.
- `fold::tests::a_replayed_pruned_operation_cannot_roll_back` — after pruning `seq` 1–3 of an object at `seq` 8, re-adding the `seq` 2 operation is a `Conflict` and the deployment stays at `seq` 8.
- `retention::tests::keeps_the_deploy_that_a_live_deployment_runs` — a deploy (`seq` 1) followed by seven redeploys: the deploy is retained with the last five redeploys, and the fold of the retained set has the deploy's containers and `restarts == 7`.
- `retention::tests::retention_is_idempotent`.
- `cluster_state::tests::a_node_deletes_its_own_pruned_entries`.
