# Roadmap D0–D14: order, shared design, module map

The phase specs `d*.md` turn `orchester.md` §23 into tasks. This file holds
what they share: the order, the types and modules several phases build on,
and conventions. Read it before any D task.

Felix answered every design question in `docs/questions.md` (Q1–Q20) on
2026-12-20, and the specs follow those answers. Some answers change decisions
in `orchester.md` (§6/§7 keep lists, §13, §17 WireGuard, §20 upgrade rights,
§23 order and phases D15–D18). Until a supervised session updates
`orchester.md`, the answers and these specs win where the two disagree.

## Order (Q1)

```
R1–R7, S1, S2      review fixes and spikes (review-fixes.md)
D3   cluster state: signed operations, fold, deploy        d3-state.md
D4   delegated keys, revocation, root rotation             d4-delegation.md   (needs S1)
D0   management without SSH                                d0-client.md
D2   gossip topics, peer addresses, gateway relays (S4)    d2-gossip.md
D9a  heartbeats, liveness, majority                        d9-health.md
D7   privileged helper, containerd runtime                 d7-runtime.md      (spike S3 first)
D8   placement and running containers                      d8-scheduler.md
D6   container network                                     d6-network.md
D9b  self-healing                                          d9-health.md
D10  secrets                                               d10-secrets.md
D13  secret placeholders at container start                d13-placeholders.md
D11  DNS                                                   d11-dns.md
D12  rolling upgrades                                      d12-upgrades.md
D14  power management                                      d14-power.md
```

After D14 come D15 (proxy), D16 (static volumes), D17 (live TUI) and D18 (dynamic, replicated volumes); each needs its own design pass first (Q2).

D1 and D5 have no tasks: D1's remaining placeholder (`orchester/peer/0`) is
left as it is, and D5 is covered because all state lives in the registry
document (Q3), which joining nodes already sync.

`depends_on` in `tasks/tasks.toml` is the binding order; the table is the
outline.

## Task ids

Phase tasks are `D<phase>.<n>`, e.g. `D3.2`; spikes are `S<n>`. PR titles
start with the id: `D3.2: fold operations deterministically`.

## Shared design

### Where state lives

| Key prefix in the registry document | Written by | Counts if | Phase |
|---|---|---|---|
| `members/`, `removed-nodes/`, `nodes/` | as today | as today | built |
| `state-doc` (registry) | the founder | author is the founder | D3 |
| `ops/<hex blake3>` (**state document**, not the registry) | any member (whoever received it) | the operation's signature and authorization check out, the key is its hash, and it is retained (below) | D3 |
| `root-rotations/<sequence>` | any member | signed by the current and the new root key | D4 |
| `names/<id>`, `net/<id>`, `status/<id>`, `power/<id>`, `version/<id>` | the node itself | author is the node id, and the value names the same node | D8, D6, D14, D12 |
| `placements/<container path>/<replica>` | the placement owner | author is a member; highest fencing token wins | D8 |
| `secrets-key/<id>` | any member | decrypts to the key whose recipient the signed `SetSecretsKey` names | D10 |

All node-written values are postcard structs whose first field is the node
id they describe; readers drop a value whose author or id does not match,
exactly like `NodeRegistry::list_nodes` does for `nodes/`.

### Retention of operations (Q3, D3.7)

Operations live in their own iroh-docs document, the state document. So it
does not grow forever, every node applies the same deterministic rule and
deletes its own copies of what the rule drops:

- Every object (deployment, pin, secret, node state, key, secrets key, cluster config, upgrade) is versioned by a sequence number `seq` that the signer sets to the current `seq` + 1. The highest valid `seq` is the current version; an operation with a lower or equal `seq` is a conflict. Because the order comes from `seq`, not from a chain of hashes, old versions can be deleted without breaking anything, and a replayed old operation still loses.
- Kept: the last **5** applied operations of each object; for a deleted object, the deleting operation (a tombstone, so a replayed old deploy cannot bring it back); every `RevokeKey`, `RegisterKey` and the newest `SetSecretsKey` of each generation still in use.
- Dropped: older applied versions beyond the 5; `Conflict` and `Invalid` operations whose clock is more than **30 days** before the newest clock in the set ("cluster time", so the rule does not depend on a node's wall clock).
- A tombstone whose object was deleted more than **1 year** of cluster time ago is kept anyway: it is about 300 bytes, and dropping it would let a replayed deploy resurrect the object.

The fold ignores dropped operations, so nodes agree whether or not they
already deleted them. A removed node's entries cannot be deleted by others
and stay on disk; they never count.

### The `state` crate (D3)

`crates/state` is pure logic: no iroh, no tokio, no I/O. It holds:

- `state::Hlc` — hybrid logical clock `{ wall_ms: u64, logical: u32 }`, ordered by both fields.
- `state::OpHash` — 32-byte blake3 hash, `Display` as lowercase hex.
- `state::SignedOperation` — the envelope (Q4), `sign_with`, `verify`, `hash`.
- `state::Operation` — the payload enum. It only grows at the end. Variants by phase: D3 `Deploy`, `Undeploy`, `Redeploy`; D4 `RegisterKey`, `RevokeKey`; D8 `SetPin`, `ClearPin`, `SetNodeState`; D10 `SetSecretsKey`, `SetSecret`, `DeleteSecret`; D12 `Upgrade`; D14 `ApplyClusterConfig`.
- `state::fold(ops, &Authority) -> Snapshot` — the deterministic fold (§7).
- `state::Snapshot` — everything the fold produces, `Serialize`/`Deserialize`.
- `state::auth` — who may sign what (D3: root key only; D4: Biscuit).

The daemon feeds it from iroh-docs (`daemon::cluster_state`) and publishes
each new snapshot on a `tokio::sync::watch` channel. Everything that acts on
cluster state (owners, the node's reconciler, DNS, power) reads that channel.

### The daemon's shared handle (D3)

`run_until` keeps growing. D3.3 introduces `daemon::node::Node`, a cheap
`Clone` struct holding the `NodeRegistry`, the `ClusterState` handle and
(from later phases) gossip topics, liveness and the runtime. The control
socket's `Cluster` trait is implemented for `Node`, not for `NodeRegistry`.
Later phases add fields to `Node` instead of new parameters.

### How the admin's CLI changes the cluster (D3)

1. Read what it needs from a node (current object version) over SSH (`orchester op version --local <object>`) or over iroh (D0).
2. Build the `Operation`, sign it on the admin's machine (`crates/orchester/src/root_key.rs`, `sign_operation`), with the SSH agent or `--identity` (D0).
3. Submit it to one node (`orchester op submit --local --op-file -` over SSH; `ControlRequest::SubmitOperation`). The node verifies the signature before writing `ops/<hash>`.
4. Poll `ControlRequest::OperationStatus` until the outcome is `Applied`, `Conflict` or `Invalid` (30 s timeout) and print it.

`deploy`, `undeploy`, `redeploy`, `pin`, `keys`, `secrets`, `node drain/cordon`,
`cluster apply` and `cluster upgrade` all follow this, through one helper:
`crate::ops::submit(target, config, operation) -> anyhow::Result<OpHash>` in
`crates/orchester/src/ops.rs` (D3.5).

### Wire enums

`ControlRequest`, `ControlResponse`, `Operation`, the helper's
`HelperRequest`/`HelperResponse`, gossip payloads and every node report only
grow at the end. Each spec says which variants a task appends, in which
order. If two tasks would append to the same enum, `depends_on` orders them.

## Conventions for D tasks

- **Named e2e tests.** `scripts/done-when` cannot run an ignored e2e test by name. A task names its e2e tests as `grep -q 'fn <name>()' crates/e2e/tests/<file>.rs` plus `just e2e`; CI's `e2e` job runs them.
- **Integration tests across daemons** go in `crates/testkit/tests/<topic>.rs` and are named in `done_when` as `cargo test -p testkit <fn name>`.
- **Fakes.** Anything touching the host (container runtime, helper, power, network devices) sits behind a trait with a fake in `testkit` or in the module's `tests`. The e2e daemons use real implementations except where a spec says an environment variable selects a fake.
- **Time.** Logic that depends on time takes `now` as a parameter (pure functions) so unit tests need no sleeping.
- **Dependencies** named in a spec may be added with `cargo add`; anything else is a question (README).
- **Status markers.** Agents do not touch `orchester.md`. After a phase is done, a supervised session updates its status.

## Smaller decisions taken in this design pass

These are not questions; they are written into the specs. Felix can veto
any of them.

- The fold runs over the whole retained operation set on every change, and the snapshot lives in memory. A `redb` copy of it (§7 point 5) is left out until a measurement shows startup needs it.
- Limits: an operation is at most 1 MiB; control requests grow to 1 MiB; a session lives at most 1 h (the CLI asks for 10 min); a secret value is at most 64 KiB; gossip messages at most 64 KiB.
- Liveness: heartbeat every 2 s, suspect after 3 missed, dead after 8 more, alive again after 2 heartbeats. Owners re-plan at most once per second.
- Scoring uses fixed weights (free CPU, free memory, number of containers); hard rules are anti-affinity, memory, pins, cordon/drain.
- Placement keys are `placements/<space>/<name>/<replica>`; the TUN MTU is 1280; WireGuard listens on UDP 51820; a peer switches to WireGuard after a handshake younger than 30 s and back to iroh after 180 s without one.
- In-process tests (`testkit`) run daemons with `MockContainerRuntime`; e2e runs the real helper and containerd; e2e power tests use `ORCHESTER_FAKE_POWER=<dir>`.
- `orchester helper check [--image <ref>] [--list]` doubles as the admin's smoke test and the e2e probe of the runtime.
