# Orchester

> A peer-to-peer container orchestrator written in Rust. Opinionated, self-healing, and designed for sysadmins who want things to just work.

This file is the single source of truth for orchester: what it is for, how it is designed, what is built, what is decided, how agents work, and every task spec. It belongs to Felix; agents never edit it. When an agent finds this file and the code disagree, it asks in `docs/questions.md`.

| Part | What it holds |
|---|---|
| [I — Design](#part-i--design) (§1–§27) | Goals, architecture, decisions, security model, roadmap overview, development conventions |
| [II — How agents work](#part-ii--how-agents-work) | When a task is ready, the session routine, what an agent decides alone, CI rules |
| [III — Roadmap: order and shared design](#part-iii--roadmap-order-and-shared-design) | Build order, the design several phases share, conventions for D tasks |
| [IV — Task specs, in build order](#part-iv--task-specs-in-build-order) | R1–R7, the spikes, D0–D14 and D19, one `###` section per task: files, types, steps, named tests |
| [V — Design questions Q1–Q20](#part-v--design-questions-q1q20-and-felixs-answers) | What the D0–D14 design pass asked and what Felix decided; Q77–Q82 for D19 |

Outside this file live only what agents write or machines read: `tasks/tasks.toml` (the task list; its `spec` fields link into Part IV), `PROGRESS.md` (session log), `docs/questions.md` (open questions from agents) and `docs/findings/<id>.md` (spike results).

**Status markers** used throughout:

- **Built** — implemented and tested on `main`.
- **Decided** — the design is settled; build it this way.
- **Open** — no design yet.

Finished implementation steps are not repeated here; `git log` has them.

---

# Part I — Design

## 1. Goals & Principles

Orchester eliminates the operational complexity of manager/worker orchestration. Every node is equal. The system manages itself, learning from observed behaviour and self-healing on failure, and needs manual intervention only as an explicit override.

- **No managers, no workers** — fully peer-to-peer; all nodes are equal participants.
- **No consensus protocol** — state converges through signed statements and CRDT-style merging, not distributed locks or Raft. Where a decision must be made exactly once (placement, rescheduling), it is made by one deterministic owner and guarded by a majority check and fencing (§13), not by a vote.
- **Trust the root key, not the members** — every change to the cluster is signed by the root key or a key it delegated to, and every node checks the signature itself. A compromised node cannot make the others accept anything it could not sign.
- **Self-healing by default** — the cluster detects and recovers from failures automatically.
- **Opinionated but escapable** — sensible defaults everywhere, overrides always available.
- **Single binary** — one Rust binary is both the daemon and the CLI; no tooling beyond the container runtime.
- **Minimal sysadmin burden** — if it can be automated, it is.

---

## 2. Status at a Glance

As of December 2026 orchester is a working **membership layer**: nodes can be set up, joined, listed and removed, all authorized by the root key. Nothing runs containers yet.

| Area | Status | Where |
|---|---|---|
| CLI skeleton, config file, logging | Built | `crates/orchester`, `crates/config` |
| Node identity, data directory, `redb` stores | Built | `crates/db`, `daemon::node_identity` |
| Root-signed statements (`sshsig`) | Built | `daemon::signed` |
| Init, discover, join, join tokens | Built | `orchester::{init,discover,join,token}`, `daemon::join` |
| Node registry (iroh-docs), membership gate | Built | `daemon::{node_registry,gate}` |
| Node removal and removal notices | Built | `orchester::node`, `daemon::removal` |
| Control socket, `orchester nodes` | Built | `daemon::control`, `orchester::nodes` |
| Rhai parsing, `orchester validate` | Built | `crates/compose` |
| TUI skeleton (placeholder data) | Built | `orchester::status` |
| Test harness: Docker e2e, in-process `testkit`, coverage | Built | `crates/e2e`, `crates/testkit` |
| Types and traits for specs, runtime, cluster state | Built (no implementations) | `crates/types` |
| Gossip topics, cluster state, signed operations | Decided | §7, §8, roadmap D2–D4 |
| Delegated keys, secrets, scheduler, WireGuard, containerd, DNS, volumes, self-healing, upgrades, power | Decided / Open | §10–§20, roadmap |
| `deploy`, `undeploy`, `redeploy`, `logs`, `pin`, `secrets`, `keys`, `node drain/cordon`, `cluster upgrade` | CLI stubs (`not implemented yet`) | `crates/orchester` |

---

## 3. Technology Stack

| Concern | Choice | Status |
|---|---|---|
| Language / async runtime | Rust, `tokio` | Built |
| P2P transport, identity, NAT traversal | `iroh` (dial by key, relays, ALPN multiplexing) | Built |
| Gossip pub/sub | `iroh-gossip` | Running, no topics joined |
| Replicated cluster state | `iroh-docs` (+ `iroh-blobs` for content) | Built for the node registry |
| Node-local state | `redb` | Built |
| Root key signatures | `ssh-key` (`sshsig`), `ssh-agent-client-rs` | Built |
| Delegated keys | `biscuit-auth` | Decided (D4) |
| Secrets encryption | `age` | Decided (D10) |
| Workload files | `rhai` (feature `serde`) | Built (parsing) |
| Serialization | `serde` + `postcard` | Built |
| CLI / TUI | `clap`; `ratatui` (+ its `crossterm` re-export) | Built |
| Logging | `tracing`, `tracing-subscriber` | Built |
| Encrypted overlay | kernel WireGuard (through the helper); IP packets over iroh QUIC datagrams as fallback | Decided (D6) |
| Container runtime | `ContainerRuntime` trait; containerd via `containerd-client` (`tonic`) | Trait built; D7 |
| DNS resolver | `hickory-server` | Decided (D11) |
| Topology graph | `petgraph` | Deferred past v1 |
| Power management | `zbus` (logind) | Decided (D14) |

Rationale for the main choices is in §25.

---

## 4. Node Identity, Bootstrap & Membership

**Built.** This is the part of orchester that works today.

### Identities

- **Node key** — an Ed25519 key generated on first use (`orchester id`, `init` or `join`) and kept in `redb`. Its public key is the node id, the iroh endpoint id, and the node's iroh-docs author id. It never changes; a node that is set up again gets a new id.
- **Root key** — the sysadmin's SSH key, Ed25519, held in `ssh-agent` on the admin's machine. Nodes store only its public key. See §6.
- **Cluster id** — 16 bytes derived from the founding node's id (`blake3::derive_key`). It tells clusters with the same root key apart and makes the founder a member without a join token.

### Setting up a cluster

1. **Init** — `orchester init [user@]host` from the admin's machine runs `orchester init --pubkey -` on the server over SSH, passing the root public key from the local agent. `orchester init` on the server itself picks the key from `--pubkey` or `~/.ssh/authorized_keys`. Both refuse a machine that is already in a cluster and register the daemon as a systemd user service.
2. **Discover** — `orchester discover [user@]host` runs `orchester id` over SSH and stores the node's id, host, port and SSH target in the cluster file (§5). The SSH host key is the trust anchor, so nothing is copied by hand.
3. **Join** — `orchester join [user@]host` asks the new machine for its node id over SSH, signs a join token for exactly that id on the admin's machine, and runs `orchester join --token-file - --peer NODE_ID@HOST:PORT …` there with the token on stdin. Alternatively `orchester token generate --node <id>` prints a token to copy to the machine yourself.

### Join tokens

A join token is a root-signed statement (§6) of `JoinClaims { cluster_id, node_id, expires_at }` in the `sshsig` namespace `orchester-join`.

- Bound to one node id, so a leaked token is useless to any other node. It stays reusable until it expires, which only re-admits the same node, so no nonce is tracked.
- Valid for at most 7 days (default 1 h). The CLI enforces this; nodes must enforce it too (task R2 in §23).
- Never a flag value or environment variable, so it stays out of shell history and process listings.
- The joining node takes the root key (the token's signer) and the cluster id from the token, checks the token is for itself before dialing anyone, and stores root key, cluster id and registry ticket in one transaction.

### Join protocol

`orchester/join/0`, open to everyone. The joining node sends its token; the peer checks the signature, the cluster id, that the token names the connection's TLS-authenticated node id, that it has not expired, and that the node was not removed. It then stores the token under `members/<id>` in the registry and replies with a write ticket for the registry document.

Until its first sync finishes, the new node also trusts the node that let it in (in memory only). **Decided hardening (R3):** trust only the peer that was dialed, not every node listed in the ticket, and before saving the registry id check that this peer is the founder or has a valid join token in the synced document. Today a wrong or compromised peer can hand the new node a private registry.

### Node registry

One iroh-docs document shared by all members; its id is in `redb`.

| Key | Written by | Counts if |
|---|---|---|
| `members/<id>` | any member | it holds a join token signed by the root key for this cluster and node |
| `removed-nodes/<id>` | any member | it holds a removal signed by the root key for this cluster and node |
| `nodes/<id>` | the node itself | the entry's docs author is the node id, and the report names the same node |

Every member holds the document's write capability, so nothing in the document is trusted for being there. Each entry is checked on its own signature, and a newer invalid entry cannot hide an older valid one (`find_valid`). A node is a **member** if it founded the cluster or holds a valid join token, and is **out for good** once a valid removal exists.

### Membership gate

An iroh endpoint hook closes every connection, in both directions, right after the TLS handshake unless the peer is a member. Only the join and removal-notice protocols are open. Connections of a node are closed when its removal arrives.

### Removal

`orchester node remove <node_id>` signs `RemovalClaims { cluster_id, node_id }` (namespace `orchester-remove-node`) on the admin's machine and hands it to another node over SSH (`--via` to pick one) or `--local` through the control socket. The node stores it under `removed-nodes/<id>`, all members disconnect the removed node, and one tells it over `orchester/removal/0` (open). The removed node stops and refuses to start again. A node cannot remove itself, since it would stop before the removal reached the others. A removed node id can never join again.

### Data directory and service

The daemon runs as a **systemd user service** (`~/.config/systemd/user/orchester.service`, linger enabled). What needs root goes through a small privileged helper (§16).

```
~/.local/share/orchester/    # --data-dir / ORCHESTER_DATA_DIR; must be 0700
  data.db                    # redb, 0600: node key, root public key, cluster id, registry id or ticket
  iroh/                      # iroh-docs storage (holds the registry's write capability)
  blobs/                     # iroh-blobs storage
  daemon.sock                # control socket, 0600

~/.orchester/                # --client-dir: the admin's side
  config.toml                # optional config file
  cluster.toml               # the cluster file (§5)
```

`Db::open` refuses a data directory or database that other users can access.

### Node prerequisites

```
Linux kernel >= 5.6         WireGuard module (the overlay needs it)
containerd >= 1.7
runc or crun                typically installed alongside containerd
cgroups v2 enabled
```

Installing the privileged helper (§16) needs `sudo` once (`orchester helper install`). For power management (§19), the host also needs Wake-on-LAN armed and a suspend permission for the service; see there.

---

## 5. Remote Management

**Built (SSH path); Decided (iroh path, D0).**

- **SSH is the management path.** Commands on the admin's machine run `orchester <command> --local` on a node over SSH (`remote::Remote`), which asks its daemon through the control socket. SSH authenticates the admin; changes to the cluster are additionally root-signed statements that the nodes verify themselves (`node remove` is the pattern). Without `--via`, a command tries each node in the cluster file until one answers.
- **Control socket.** `daemon.sock` in the data directory, mode 0600. One postcard `ControlRequest` and one `ControlResponse` per connection (`NodeInfo`, `RemoveNode`, `Nodes`). Wire enums only grow at the end. Commands on a node never open `redb` while the daemon runs; only `init`, `join`, `daemon` and `id` (without a daemon) do.
- **Cluster file.** `--cluster-file` / `ORCHESTER_CLUSTER_FILE`, else `./cluster.toml` if present, else `~/.orchester/cluster.toml`. It records the cluster id and, per node, id, host, iroh port and SSH target. Only `discover`, remote `init` and remote `join` write it; it is never filled from the node registry, whose addresses may not be reachable from the admin's machine. **Decided (R5):** stop preferring a `cluster.toml` in the working directory without `--cluster-file`, or record the root key in the file and refuse a mismatch, because the root key signs whatever cluster id that file names.
- **Without SSH (D0, Decided; built after D4).** For CI: dial a node from the cluster file over iroh on an open ALPN (`orchester/client/0`) and present a short-lived `Signed<SessionClaims>` (cluster id, the client's ephemeral node id, expiry; namespace `orchester-session`), signed through the SSH agent or `--identity <file>`; commands choose this path with `--iroh`. The session only authenticates the transport; every change it carries is still a signed operation (§7).

---

## 6. Root Key

**Built:** the root key is an Ed25519 SSH key held in `ssh-agent`. Signatures use the `sshsig` format with one orchester namespace per kind of statement (`orchester-join`, `orchester-remove-node`, …), so a signature made for one kind of statement, or for anything outside orchester, never passes as another. `daemon::signed::Signed<C>` holds claims plus signature; claims are only decoded after the signature checks out.

The root key is the most valuable secret in the design: whoever can make it sign can admit any node and remove every node. The following are **Decided** (review 2026-12, finding H4):

- **No agent forwarding.** Signing happens on the admin's machine only; the code already works this way. Forwarding the agent to a node would let anyone who is root on that node sign anything.
- **A dedicated, confirming key.** Accept `sk-ssh-ed25519@openssh.com` (FIDO) keys, which `ensure_ed25519` refuses today, and recommend a dedicated root key loaded with `ssh-add -c`, so every signature needs a touch or a confirmation. Today any process that can reach `SSH_AUTH_SOCK` can sign silently.
- **Rotation — Decided.** A `RootRotation { cluster_id, sequence, new_key, members, keep }` statement (its own `sshsig` namespace), signed by the old key and countersigned by the new one (so a typo cannot lock the cluster out), that nodes store in the registry and follow: from then on they accept only the new key, and a rotation with a lower `sequence` is ignored. `members` lists the node ids that stay members, so nobody has to rejoin. `keep` lists the hashes of the operations signed by the old key that stay valid (the CLI fills it from the current state); every other signature by the old key is refused, earlier or later, backdated or not, and delegated Biscuit tokens must be reissued. CLI: `orchester root-key rotate --new-pubkey <file>`. Root rotation is the one right that is never delegated. There is no backup key: losing the current root key still means rebuilding the cluster, so keep a backup of the key itself. Build it in D4, before more statements depend on the root key.

---

## 7. Authorization & Signed Operations

### Trust chain — Decided

```
root key  (SSH key in ssh-agent; public key stored on every node)
  └─ delegated keys (admins, CI) — Biscuit tokens, attenuated offline
       └─ narrower scopes (space path prefix, capabilities, expiry)
node keys sign their own reports (addresses, health, power) as docs authors
```

- **Delegation: `biscuit-auth`.** The chain is a Biscuit token chain (Ed25519, offline attenuation), verified on every node with only the root public key. Scope (space path prefix), capabilities and expiry are Datalog checks.
- **Biscuit's root block — Decided.** The root SSH key signs Biscuit's root block directly through ssh-agent, with no extra key. This is a raw Ed25519 signature over Biscuit's bytes, without the `sshsig` namespace that protects every other root signature; that cross-protocol risk is accepted. **Spike S1 comes first** (§23): prove that ssh-agent's Ed25519 signature over Biscuit's root block verifies in `biscuit-auth` (likely through its external-signature or token-building API). If it cannot work, fall back to an `sshsig` statement certifying a cluster signing key kept on the admin's machine.
- **Binding.** Each operation is signed by the key its Biscuit token names (holder binding via a Datalog check). Verify path-prefix scoping and holder binding in Datalog before building on it.
- **Rights — Decided (Felix, 2026-12-20).** Everything except root rotation is delegable: `deploy`, `host-access`, `secrets`, `pin`, `nodes`, `join`, `remove-node`, `cluster-config`, `upgrade`. Only the root key mints and revokes tokens (`keys add/revoke`), since a Biscuit cannot be handed to a new holder. Operations without a space need a token scoped to all spaces (`keys add --space '*'`).
- **Revocation:** a signed revocation list in iroh-docs, keyed by Biscuit revocation ids, materialised into `redb`. Like a rotation, a revocation carries a keep list of the revoked key's operations that stay valid; everything else it signed is invalid, so a backdated clock does not help a thief.

### Capabilities and host access — Decided

A scoped key can only be as safe as the fields it may set. `ContainerSpec` allows host-path volumes (`VolumeMode::Static`), host ports (`Port.host`, `expose`) and proxy backends with admin APIs. A key scoped to `my-app/api` that can mount the node user's home could read the node key and the registry's write capability from the data directory and become a full member. So:

- `Deploy` covers containers without host access.
- `HostAccess` (host paths, host ports, proxy backends) is a separate right, granted only explicitly in a token the root key mints.
- Nodes refuse host paths inside the data directory and the container runtime's socket, whoever signed.

### Signed operations — Decided (D4)

Every change to cluster state other than membership is a signed operation:

```rust
struct SignedOperation {
    schema_version: u16,
    payload: Vec<u8>,        // postcard-encoded operation
    token: Vec<u8>,          // Biscuit chain authorizing the signer; empty for the root key
    clock: Hlc,              // { wall_ms, logical }, set by the signer
    signature: String,       // PEM sshsig, namespace orchester-operation, over (schema_version, payload, token, clock)
}
```

The signer is the public key inside the `sshsig`. Nodes never refuse an operation for its clock; a far-future clock only orders it last. The fold judges a token's expiry by the operation's clock, which the signer sets, so the fold alone cannot stop a backdated clock. The node that receives a submitted operation therefore also checks the token's expiry against its own wall clock and refuses an expired one (Felix, 2026-12-21); operations only enter the state document through a node, so this holds unless a node itself is compromised. Revocation stays the hard control. The fold lives in a pure crate `crates/state` (no iroh, no tokio).

`types::SignedOperation` is a fields-only stub of an earlier version of this struct; nothing produces or checks one yet.

How operations are stored and applied, replacing the earlier "per-signer counter in `redb`" and "invalid operations are silently discarded" (review finding H3, which showed both break convergence: gossip delivers out of order, stateless CI runners and keys used on two machines cannot keep a counter, and a node that applied an operation before a revocation arrived would disagree forever with one that got the revocation first):

1. Operations are stored content-addressed under `ops/<blake3 of the operation>` in a **state document**, an iroh-docs document separate from the node registry (its ticket is in a founder-written `state-doc` registry entry, so the join protocol is unchanged), written by whichever node received them. Replay of the same operation is a no-op by construction.
2. Cluster state is a **deterministic fold** over the set of valid operations: each object's operations in `(seq, clock, hash)` order, objects independent of each other. Every node that has the same set computes the same state.
3. Each object (a deployment, a pin, a secret, a node's scheduling state, and the singletons secrets key, cluster config and upgrade) carries a sequence number `seq`; an operation names the `seq` it writes (the current one plus one). The first operation of each `seq` applies; another one with the same `seq` is a **conflict**: kept out of the fold and reported, and the CLI says "changed by someone else, run again". A gap in `seq` (pruned or not yet synced operations) is allowed, because every operation sets its object's state on its own. An old, validly signed operation can therefore not roll an object back.
4. Validity is a function of the whole set: a revocation or rotation names the operations of that key that stay valid (keep list), and every node re-evaluates the rest. Invalid operations are kept out of the fold but logged, not silently dropped.
5. `redb` holds a materialised cache of the folded state for the hot path.
6. **Retention — Decided (Felix, 2026-12-20).** The state document stays small: per object the operations with the 5 highest `seq` values (a deleted object's tombstone is always among them) and the deploy a live deployment runs are kept, conflicts and invalid operations are dropped after 30 days of cluster time. Which operations are retained is computed from the operation set alone, the fold ignores operations outside it, and each node deletes only its own entries, so the result stays deterministic.

This is the same rule the node registry already follows: nothing counts for being in the document; everything counts for its signature.

---

## 8. Cluster Communication & State

### Transport — Built

All inter-node traffic is iroh over QUIC on a single port (default 11204). The node id is the address; iroh finds the current IP, and with `--n0-services` (default true) uses number 0's public relays and address lookup, which publish node ids and addresses to n0's servers. Clusters that must stay private set it to false. **Member relays — Decided (D2.5, after spike S4):** every node has an iroh relay built in and switches it on only when it is reachable from outside (or `relay = true` in its `config.toml`); it serves members only. Nodes build their relay map from the members' `relay/<id>` reports, and with at least one member relay `--n0-services` defaults to false, so no third-party relay is needed. ALPNs: `orchester/join/0` and `orchester/removal/0` (open), `orchester/peer/0` (placeholder), iroh-docs, iroh-blobs, iroh-gossip (all behind the membership gate).

### State model

| Tier | Mechanism | Examples | Status |
|---|---|---|---|
| Replicated, queryable | iroh-docs | Node registry (with node-written reports `names/`, `net/`, `status/`, `power/`, `version/`, `relay/`, `placements/`, `secrets-key/`); state document with the operations | Registry built; rest D3 |
| Ephemeral broadcast | iroh-gossip | Heartbeats, scheduling model, DNS records | D2 |
| Node-local | `redb` | Keys, root public key, cluster id, materialised state | Built |

Rules for anything stored in iroh-docs (from the registry, applied to all future state):

- An entry counts only for its own signature: root-signed statements and signed operations are verified on read; node reports count only if their docs author is the node they describe.
- Every member holds the document's write capability forever, and it cannot be rotated, so removed nodes keep it too. The membership gate and per-entry checks make that harmless for correctness, but a compromised member can still create unlimited authors and entries. **Decided (R4):** size and rate limits per author, and a cap on authors that are not member node ids.

### Gossip topics — Decided (D2)

| Topic | Content |
|---|---|
| `orchester/health` | Node heartbeats, liveness |
| `orchester/placement` | Container placement metadata |
| `orchester/topology` | Measurements for the topology graph |
| `orchester/dns` | Service discovery records |
| `orchester/scheduler` | Cluster-wide learned scheduling model |
| `orchester/ops` | Announcements of new signed operations (the operations themselves live in iroh-docs) |

Every gossip message is a `GossipEnvelope { sender, sent_at_ms, payload, signature }` signed with the sender's node key; receivers drop messages from non-members, with a bad signature, older than 5 minutes or more than 1 minute in the future. Topic ids are derived from the cluster id, so two clusters never share a topic. Gossip is spawned and routed today; no topic is joined.

### Failure detection — Decided (D9)

Nodes emit heartbeats on `orchester/health`. A node is suspect after missing a configurable number of heartbeats and dead after a further threshold, with hysteresis against flapping. A node that reported itself asleep (§19) is neither suspect nor dead until a wake fails. Because the member set is exact (valid join tokens minus removals), every node also knows whether it can see a **majority of members**, which §13 relies on.

---

## 9. Network Topology & Emergent Islands

**Deferred past v1** (Felix, 2026-12-20). Until then, "island" means nodes whose reported addresses share a subnet.

Islands are not configured; they emerge from measurement. Every node probes its peers for latency, throughput, private-address reachability (same LAN or datacenter), public-address reachability, and relay dependency (a NAT or firewall boundary). Measurements are gossiped on `orchester/topology` and feed a weighted `petgraph` graph whose edges carry latency, throughput, reachability type and a confidence score. Clusters of nodes with similar connectivity are the islands; their boundaries sharpen as observations accumulate.

Effect on scheduling: locality preference for containers that talk to each other, a cross-boundary penalty proportional to measured cost, deprioritising nodes that carry a lot of relay traffic, and spreading replicas across islands so one physical failure domain cannot take them all down. Power management (§19) also uses direct-local reachability to pick who sends a Wake-on-LAN packet.

---

## 10. Workloads: Spaces & Rhai

### Spaces — Decided

The deployment unit is a **space**, a directory tree. `compose.rhai` files define containers; the directory structure defines the network topology. A space path is one or more segments joined by `/`; a segment is 1–63 characters of `a-z`, `0-9`, `-`, not starting or ending with `-`, because segments become DNS labels (§14). The root space is the name of the deployed directory.

```
my-app/
  compose.rhai            # containers in my-app
  keys.rhai               # optional: key declarations for this space (deferred past v1)
  secrets.rhai            # optional: custom secret resolver (deferred past v1)
  api/                    # subspace my-app/api, isolated from workers/
    compose.rhai
  workers/
    compose.rhai
    heavy/
      compose.rhai
```

**Network isolation — Decided:** traffic flows up and down the space tree, never sideways. A container reaches every container in its own space, its ancestors and its descendants; sibling subspaces (and their subtrees) are isolated. A proxy therefore lives in the parent of the spaces it serves (e.g. in `my-app/compose.rhai`), not in a sibling. All cross-node traffic is encrypted, by WireGuard or by iroh (§17).

### Rhai DSL — Built (parsing)

Rhai has no struct literals, so workloads use constructor functions over object maps, deserialized into `types::spec` with `rhai::serde::from_dynamic` and `deny_unknown_fields`. Every top-level variable holding a `container(..)` is a container named after the variable (`_` becomes `-`); other variables are helpers.

```rhai
let db = container(#{
    image: "postgres:16",
    replicas: 3,
    volumes: [volume(#{ name: "pgdata", mount: "/var/lib/postgresql/data", mode: VolumeMode::Dynamic, replicas: 2 })],
    env: #{ POSTGRES_PASSWORD: secret("db_password"), POSTGRES_DB: "myapp" },
    ports: [port(#{ container: 5432 })],
    resources: resources(#{ memory_mb: 512, cpu_millicores: 250 }),
    pin: Pin::Auto,                      // or Pin::Node("node-4"), Pin::NodeId("a3f9c12e")
});

let api = container(#{
    image: "myapp/api:latest",
    replicas: 2,
    ports: [port(#{ container: 8080 })],
    env: #{ DATABASE_URL: "postgres://app:" + secret("db_password") + "@db.my-app:5432/myapp" },
    proxy: proxy(#{
        subdomain: "api",
        port: 8080,
        strategy: LoadBalance::RoundRobin,
        health_check: health_check(#{ path: "/health", interval_seconds: 10 }),
    }),
});
```

`ContainerSpec` also has optional `command` and `power` (`AwakeWhen`, §19), and `VolumeSpec` an optional `host_path` (§15); they are added in D3.1 before operations store specs, because postcard cannot grow fields later.

Constructors: `container`, `volume`, `port`, `resources`, `proxy`, `health_check`. Enums are static modules: `VolumeMode`, `LoadBalance`, `ProxyBackend`, `Pin`.

The engine is sandboxed: at most 1,000,000 operations, call depth 32, expression depth 64/32, 64 KiB strings, 1,024-element arrays and maps, no `import`, no `eval`, no shadowing; `print`/`debug` go to `tracing`.

`orchester validate <dir>` evaluates every `compose.rhai` (skipping names starting with `.`) and reports every error with file and line. `keys.rhai` and `secrets.rhai` are not evaluated; both are deferred past v1.

| File | Purpose |
|---|---|
| `compose.rhai` | Container definitions |
| `keys.rhai` | Key and permission declarations for this space (deferred past v1) |
| `secrets.rhai` | Custom secret resolver hook (deferred past v1) |

---

## 11. Proxy Integration

**Decided, not built (phase D15).** Orchester has no built-in reverse proxy. The proxy is a container the sysadmin brings (Caddy, Traefik) in the parent space of the services it routes to; orchester generates its dynamic configuration from `proxy` settings on containers.

```rhai
// my-app/compose.rhai — the proxy sits in the parent of the spaces it serves (§10)
let proxy = container(#{
    image: "caddy:2",
    backend: ProxyBackend::Caddy,
    ports: [port(#{ container: 80, host: 80, expose: true }), port(#{ container: 443, host: 443, expose: true })],
    env: #{ BASE_DOMAIN: "example.com" },
});
```

| Backend | Integration |
|---|---|
| Caddy | Config pushed via the Caddy admin API |
| Traefik | Config pushed via the Traefik HTTP provider |
| Any other | DNS fallback: route to the service discovery name |

Load balancing strategies: `RoundRobin`, `LeastConnections`, `Sticky`, `Random`. Host ports and proxy backends need the `HostAccess` capability (§7).

---

## 12. Secrets

**Decided (D10, D13).**

- **Encryption: `age`.** `orchester secrets set` encrypts on the admin's machine; secrets are stored as signed operations in iroh-docs. This replaces an earlier `HKDF(root_key, path)` scheme, which cannot work because an SSH agent can only sign and nodes must decrypt while the sysadmin is away. The cluster secrets key is an age X25519 identity, wrapped to each node with age's `ssh-ed25519` recipient built from its node id (Decided, D10).
- **Trust boundary (Decided, review M1):** every member can read every secret. Any node can be scheduled any container, and a node that joins must be able to start containers without the admin re-encrypting everything, so per-node scoping buys nothing. Secrets are encrypted to one **cluster secrets key**; each node gets that key wrapped to its node key, and an existing node wraps it for a node that joins (`secrets-key/<id>`, accepted only if it matches the signed `SetSecretsKey`). The admin's CLI generates the key on the first `secrets set`, signs the wraps and does not keep it. A `ReadSecrets` right for delegated keys is deferred past v1.
- **Removal:** a removed node keeps the ciphertext and any values it already decrypted. `orchester node remove --rotate-secrets-key` signs a new generation wrapped only to the remaining members and lists the secrets set under the old one; rotating the secret values themselves is the admin's call.
- **Paths and scope:**
  ```
  db_password                    # cluster-wide
  my-app/db_password             # my-app and all its subspaces
  my-app/api/stripe_key          # only my-app/api and below
  ```
- **Placeholders (D13):** `secret("name")` returns the string `${secret:name}`, so it can be combined with other text. The node replaces placeholders when it starts the container. It resolves a placeholder only against the container's own space and its ancestors, whether the text came from `secret()` or was typed literally, and never resolves placeholders inside a secret's value.
- (Deferred past v1) `secrets.rhai` can override the resolver for Vault, AWS Secrets Manager or another backend.

```bash
orchester secrets set my-app/db_password      # value read from stdin
orchester secrets list [my-app]
orchester secrets delete my-app/db_password
```

---

## 13. Scheduling, Placement & Self-Healing

**Decided (D8, D9).** This is where "no consensus" is hardest; the rules below come from review finding H1.

### The problem

iroh-docs resolves concurrent writes per key and author, so two nodes that place the same container at the same time produce two placements, and in a network partition both sides would declare the other dead and restart its replicas. For a stateful container that means two writers on the same data. "Hard" anti-affinity and `Pin::Auto` ("picks once, then locks") cannot hold under those conditions without extra rules.

### Rules

1. **One owner per workload.** Each container is reconciled by exactly one node: the highest rendezvous hash of `(container path, node id)` over the live members a node can see. Any node may receive a deploy; only the owner writes the placement.
2. **Majority before acting.** A node only places or reschedules when it can see a majority of members. The minority side of a partition keeps running what it runs and starts nothing new.
3. **Fencing for singletons and stateful containers.** Placements carry a lease with a monotonically increasing fencing token; a container with a static or dynamic volume refuses to start unless it holds the newest token, and storage rejects writes from older tokens.
4. **Constraints are checked again on read.** If two placements still collide (for example during an owner change), the deterministic fold (§7) keeps one and the loser stops. Anti-affinity is enforced this way, not assumed.

A Raft group for placement was considered and rejected: it would make some nodes special, complicate voter management with sleeping nodes, and fail two-node clusters.

### Scoring

The owner collects metrics from peers and scores each candidate node. Signals: available CPU and memory, current load, network latency, communication locality, island locality (§9), gateway load, available storage (hard constraint for static volumes), anti-affinity (replicas never co-located), awake versus asleep (§19). v1 uses fixed weights (Part III). Learned weights (gossiped on `orchester/scheduler`) and weight overrides in `compose.rhai` are deferred past v1. A pluggable scorer trait leaves room for an ML-backed implementation.

### Placements and pinning

Placements are node-written registry entries `placements/<container path>/<replica>` (author: the owner) holding node, fencing token, deployment version, restarts and `sticky`. Readers take per replica the entry with the highest fencing token from a member. `Pin::Auto` sets `sticky`: owners keep a sticky placement on its node while that node is a member and not drained. Pins by name use the hostname each node reports in `names/<id>`; a name two members report is ambiguous and refused.

```rhai
pin: Pin::Node("node-4"),       // always on this node by name
pin: Pin::NodeId("a3f9c12e"),   // always on this node by id
pin: Pin::Auto,                 // the owner picks once and keeps the placement on that node (sticky)
```

```bash
orchester pin set <container> <node>
orchester pin set <container> --auto
orchester pin clear <container>
orchester pin show <container>
```

### Self-healing

- **On node failure** (dead per §8, and only with a majority): owners reschedule its containers on surviving nodes, respecting anti-affinity and volume constraints; dynamic volume replicas are re-replicated; containers with static volumes wait for the node, and the TUI alert bar says so.
- **Proactive resilience:** replica spread at scheduling time, resource headroom, optional cross-island spread.
- **Node recovery:** the node re-announces, syncs state, and the scheduler gradually rebalances. Containers it still runs whose placement moved elsewhere are stopped (fencing).
- **Planned drain:** re-replicate dynamic volumes, migrate containers one by one, flag static-volume containers for manual data migration, then remove the node (§4).

```bash
orchester node drain <id> [--cancel]
orchester node cordon <id>
orchester node remove <id>
```

---

## 14. Service Discovery (DNS)

**Decided (D11), not built.** Each container is addressable by name within its space, in the zone `internal.` (reserved for private use). A `hickory-server` resolver on port 53 of each node's overlay address is kept in sync via `orchester/dns`; records (A and AAAA) follow containers as they start and stop. Each container's `resolv.conf` names its node's resolver and the search list of its space and ancestors; a name in a sibling space is NXDOMAIN; other names go to the host's resolvers.

```
db                     # within the same space
db.api                 # from a parent space, into the api subspace
db.api.my-app          # from anywhere in the cluster
db.api.my-app.internal # fully qualified
```

A lookup of a service whose replicas all sleep wakes one of their nodes (§19).

---

## 15. Volumes

**Static volumes: phase D16. Dynamic volumes: phase D18, in v1, after its own design pass** (Felix, 2026-12-20).

- **Static volumes** — a host path (`host_path`) pinned to one node; a hard placement constraint. Needs `HostAccess` (§7).
  ```rhai
  volume(#{ name: "data", mount: "/data", mode: VolumeMode::Static })
  ```
- **Dynamic volumes** — replicated block storage; the container can run anywhere and the volume follows it.
  ```rhai
  volume(#{ name: "data", mount: "/data", mode: VolumeMode::Dynamic, replicas: 2 })
  ```

A volume registry in iroh-docs tracks volumes, modes, replica placement and the containers that use them, and drives placement constraints and re-replication. Writers to a dynamic volume are fenced (§13).

---

## 16. Container Runtime & Privileges

### Runtime — Trait built; implementation D7

```rust
trait ContainerRuntime: Send + Sync + 'static {
    fn pull_image(&self, image: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send;
    fn create_container(&self, spec: &ContainerSpec) -> impl Future<Output = Result<ContainerId, RuntimeError>> + Send;
    fn start_container(&self, id: &ContainerId) -> impl Future<Output = Result<(), RuntimeError>> + Send;
    fn stop_container(&self, id: &ContainerId) -> impl Future<Output = Result<(), RuntimeError>> + Send;
    fn container_status(&self, id: &ContainerId) -> impl Future<Output = Result<ContainerStatus, RuntimeError>> + Send;
    fn stream_logs(&self, id: &ContainerId) -> impl Future<Output = Result<LogStream, RuntimeError>> + Send;
}
```

- **containerd (default, `--runtime containerd`):** gRPC through the `containerd-client` crate published by the containerd project (spike S3 checks it first); containerd namespaces map onto spaces. e2e nodes run privileged with containerd and runc and pull from a local registry.
- **podman (`--runtime podman`):** for rootless environments. Deferred past v1.
- `testkit::MockContainerRuntime` records calls for tests.

### Privileges — Decided (review finding H5)

The daemon stays an unprivileged systemd user service (§4). Everything that needs root goes through **`orchester-helper`**, a small root service (system unit `orchester-helper.service`, same binary, `orchester helper`), installed with `sudo orchester helper install --user <name>`. It listens on `/run/orchester/helper.sock` and checks the peer's uid. It exposes a narrow, versioned enum of **high-level requests** and nothing else (Decided, Felix 2026-12-20):

- create and configure the overlay: kernel WireGuard, the iroh tun device, routes (§17);
- containers in orchester's own containerd namespaces: pull, create from a validated spec (the helper builds the OCI spec itself, since forwarding raw gRPC would let the daemon user mount `/`), start, stop, delete, status, logs;
- container network namespaces, veths and the nftables isolation rules;
- bind privileged host ports (80, 443, 53) and pass the sockets to the daemon.

The helper validates every request on its own (allowed namespaces, interface name prefix, ports listed in a placement the daemon holds) and never runs arbitrary commands or paths. Its request enum, like the control socket's, only grows at the end. The helper keeps no cluster state and holds no keys. In v1 it is upgraded by running `helper install` again.

---

## 17. Encrypted Container Networking

**Decided (D6, Felix 2026-12-20), not built.** Orchester manages an encrypted overlay; sysadmins never touch its configuration. When a container is placed, addresses and routes are configured and nftables rules enforce the space isolation of §10. Maximum throughput by default, maximum compatibility as fallback, chosen per peer and re-checked every 5 s:

1. **Kernel WireGuard** (`orchwg0`, set up by the helper) for every pair of nodes that reach each other over UDP (port 51820). Nodes publish their WireGuard key and port in `net/<id>`.
2. **IP packets as QUIC datagrams over iroh** (`orch0`) for pairs where the WireGuard handshake fails; this works wherever iroh works, through NAT and relays.
3. **Forwarding through a member** that reaches both, when two nodes have no path at all.

`boringtun` and the `--wg-backend` flag are dropped; the kernel module is a prerequisite (§4). Heavy relayed or forwarded traffic (more than 1 MB/s over 60 s, or 1 GB a day, to one peer) logs a warning and shows in the `NET` column of `orchester nodes`.

**Addresses (Decided):** one IPv4 prefix per cluster, default `10.213.0.0/16`; each node claims a /24 in its `net/<id>` report (earlier claim wins, the loser probes the next free one) and picks its containers' addresses; `.1` is the node itself. Dual stack from the start: an IPv6 ULA /48 derived from the cluster id, a /64 per node, addresses mirroring the IPv4 ones.

---

## 18. Resource Management

**v1 applies `resources` as cgroup limits; automatic adjustment is deferred past v1.** Limits start from sysadmin hints (`resources`) or defaults. The orchestrator observes actual usage and adjusts automatically, tightening for under-used containers and loosening before they hit their ceiling, using the scheduler's telemetry. Limits the sysadmin set explicitly are never changed.

---

## 19. Power Management

**Decided (D14).** An idle node suspends itself and its peers wake it when it is needed: idle → suspend (1 to 5 W) → magic packet → awake in seconds → work → idle. Needs D8, D9 and D11 for the triggers; suspend, wake and the power report can come first.

- **Declared in a cluster file — Decided.** Power policy is part of the cluster's own Rhai config, not a per-node file: a `cluster.rhai` with one `node(#{ .. })` section per node (by name or id), applied with `orchester cluster apply <file>` as a root-signed operation like a deploy. Fields: `power: power(#{ enabled: true, idle_timeout: "30m", mode: PowerMode::Suspend })` (defaults: disabled, 30m, suspend). `wake_hook` is the exception: it runs a command, so it stays in the node's own `config.toml` and can never be set from the cluster file. Nodes without a section never sleep.
- **One node per island stays awake — Decided.** Peers wake sleepers, so every island (§9; until islands exist, nodes whose reported addresses share a subnet) always keeps at least one awake member that can send the magic packet. Which one stays awake is the island's keeper: the highest rendezvous hash of `(island id, node id)` over its awake members, the same rule as placement owners (§13). The keeper never suspends; any other node only suspends if the keeper is awake and reachable. When the keeper leaves or changes, the next node in hash order takes over before anyone else sleeps. A node alone in its island (no LAN neighbour) never sleeps unless it has a `wake_hook`.
- **Power report.** The node writes `power/<id>` to the registry (author-checked, like `nodes/<id>`): `awake` or `asleep`, since when, MAC address and interface for Wake-on-LAN (from `/sys/class/net`), and whether WoL is armed. It writes `asleep` before suspending and `awake` after resuming. Failure detection treats an asleep node as neither suspect nor dead until a wake was sent and it did not report back in time.
- **Asleep is not forever (review L5).** A node that loses power while asleep would otherwise stay "asleep" indefinitely, since wakes only happen on demand. Members send a check wake to a node that has been asleep longer than a configurable limit (default 24h); if it does not report back, it becomes suspect.
- **Suspend** through logind over D-Bus (`org.freedesktop.login1.Manager.Suspend` / `Hibernate`, crate `zbus`). The daemon holds a `delay` sleep inhibitor so it can write its report first, also when something else suspends the machine; on `PrepareForSleep(false)` it reports `awake`. logind's own `IdleAction` must stay off.
- **What keeps a node awake** for `idle_timeout`:
  - a container that holds it. New optional `power` field on `ContainerSpec`: `AwakeWhen::Running` (default: any running replica holds the node, so existing workloads never let it sleep) or `AwakeWhen::Busy` (only while busy: its `busy_check` exec command exits 0, or without one, CPU above a threshold or open connections on its ports)
  - the node's own work: image pulls, volume replication, an upgrade
  - logind inhibitor locks of other programs, and logged-in sessions
- **Wake.** An awake member on the same LAN sends the magic packet (UDP broadcast to port 9, built by hand). "Same LAN" comes from direct-local reachability (§9); until that exists, a member whose reported addresses share a subnet with the sleeping node. Several may send it, which is harmless. `power.wake_hook` is a command run on the waking member instead (smart plug, Home Assistant). It stays in the node's own `config.toml`: setting it from the cluster file would turn it into remote command execution.
- **Wake triggers.** `orchester node wake <id>`; the scheduler placing a container that can only run there (pin, static volume) or needing capacity awake nodes lack; DNS lookups (§14). RTC alarms wait until scheduled workloads exist.
- **Scheduling.** Awake nodes are preferred. Consolidating workloads so more nodes can sleep is out of scope for now.
- **CLI.** `orchester node wake <id>`, `orchester node sleep <id> [--force]` (`--force` ignores containers but not the node's own work); `orchester nodes` gets a `POWER` column.
- **Host setup, not done by orchester:** WoL armed on the NIC (`ethtool -s <if> wol g`, made persistent via NetworkManager or a udev rule), firmware that keeps the NIC powered in S3 (often "Power On by PCI-E"; ErP can switch it off), and a polkit rule that lets the user service suspend without an active session. `orchester daemon` warns at start if `power.enabled` is set but WoL is not armed or logind refuses `CanSuspend`.
- **Logs.** Every suspend and resume is logged with its reason and how long the node slept.
- **Tests.** `PowerControl` trait (`suspend`, `hibernate`, inhibitor, sleep signal stream) and `Waker` trait (`wake(&PowerReport)`) in `types`, logind and magic-packet implementations in `daemon`, fakes in `testkit`. e2e containers cannot suspend, so e2e daemons run with the fakes behind an env var.

---

## 20. Rolling Upgrades

**Decided (D12), not built.**

1. The admin signs an upgrade operation naming the new version and one `(target triple, blake3 hash, size)` per architecture. `orchester cluster upgrade --version 1.2.0 --binary <triple>=<path> …` uploads each binary over SSH (or `--iroh`) into one node's blob store first.
2. Each node fetches the binary for its own target through `iroh-blobs`, verified against the hash.
3. Nodes upgrade one at a time: download → verify hash and signature → swap to a temp path → verify clean startup → replace the running binary → restart.
4. A node whose new binary fails its self-check rolls back to the previous binary, kept until the upgrade completes everywhere.
5. The TUI shows per-node progress and versions.

**Security rules (Decided, review M5):** an upgrade runs new code on every node, so it needs the root key or a token the root key minted with the `upgrade` right (Felix, 2026-12-20, overriding the review's root-only rule). Versions are monotonic: a node refuses an upgrade to a version older than the one it runs, so an old signed upgrade cannot be replayed to install a vulnerable binary. Explicit rollback is a new signed upgrade operation marked as a rollback, with the same rights as an upgrade. The binaries live where the user service can replace them (`~/.local/bin`); in v1 the helper binary is replaced by running `helper install` again.

```bash
orchester cluster upgrade --version 1.2.0
orchester cluster upgrade --status
orchester cluster upgrade --rollback
```

---

## 21. CLI & TUI

### Global flags — Built

Each flag is also an `ORCHESTER_*` environment variable. Precedence: defaults < config file < environment < flags.

| Flag | Default |
|---|---|
| `--config <FILE>` | `~/.orchester/config.toml` if it exists |
| `--data-dir` | `~/.local/share/orchester` |
| `--iroh-port` | 11204 |
| `--client-dir` | `~/.orchester` |
| `--cluster-file` | `./cluster.toml`, else `<client-dir>/cluster.toml` |
| `--n0-services` | true |
| `--runtime` | `containerd` |
| `-v`, `--verbose` | debug logs; otherwise `info` for `daemon`, `warn` for the rest; `RUST_LOG` wins |

Command output goes to stdout, everything else to stderr.

### Commands

| Command | Status |
|---|---|
| `init [user@]host [--pubkey <file>\|-]` | Built |
| `daemon` | Built |
| `id` | Built |
| `discover [user@]host` | Built |
| `join [user@]host` · `join --token-file <f>\|- --peer NODE_ID@HOST:PORT …` | Built |
| `token generate --node <id> [--expires 1h] [--pubkey <file>]` | Built |
| `node remove <id> [--via host \| --local]` | Built; `--rotate-secrets-key` planned (D10) |
| `nodes [--via host \| --local]` | Built; `NAME`, `STATUS`, `NET`, `POWER` columns planned |
| `validate <dir>` | Built |
| `status` (TUI) | Skeleton with placeholder data |
| `deploy <dir>`, `undeploy <name>`, `redeploy <name>` | Stub |
| `logs <container>` | Stub |
| `pin set/clear/show` | Stub |
| `secrets set/list/delete` | Stub |
| `keys add/list/revoke` | Stub |
| `node drain [--cancel]`, `node cordon` | Stub |
| `node wake`, `node sleep` | Planned (D14) |
| `deployments`, `ps [<space>]` | Planned (D8) |
| `root-key rotate --new-pubkey <file>` | Planned (D4) |
| `cluster apply <file>` | Planned (D14) |
| `helper install\|check` (and the hidden service command `helper`) | Planned (D7) |
| hidden SSH plumbing: `op submit\|status\|version --local`, `blob add --local` | Planned (D3, D12) |
| `cluster upgrade --version/--status/--rollback` | Stub |
| `image write`, `node pending`, `node approve`, `node journal`, `node reset`, `cluster os-updates` | Planned (D19) |
| hidden `os setup\|enroll\|healthy\|update` | Planned (D19) |

Commands that change the cluster sign on the admin's machine and run on a node over SSH (§5). `--iroh` and `--identity <file>` use the client protocol instead of SSH (D0). `keys add` takes `--pubkey <file>`, the rights and `--space <prefix>|'*'`; without `--pubkey` the key comes from the SSH agent (the stub's help text still says a key is generated, fix it when building D4).

### TUI

`ratatui`, keyboard-first (`j`/`k`, `Tab`, `q`, `?`), alert bar, breadcrumb status bar. The skeleton shows nodes, spaces and logs from placeholder data; live data (phase D17) will arrive through a `tokio::sync::watch` channel the draw loop reads each frame.

Later: container detail, volume status, network topology map; then proxy status, scheduler insights, upgrade status.

---

## 22. Security Model & Known Issues

### What the design protects against

- **Outsiders** cannot connect to anything but the join and removal-notice protocols, cannot join without a root-signed token for their own node id, and cannot forge removals.
- **A compromised member** can read all cluster state (and, once D10 exists, all secrets), and can fill the registry with junk, but cannot admit nodes, remove nodes, or fake another node's reports. It is cut off once the root key removes it.
- **A compromised SSH account on a node** is a compromised member: it can read the node key and the registry's write capability.
- **The root key** is trusted completely (§6).

### Findings from the December 2026 review

Reviewed at commit `7836994`. Fixes are folded into the sections named; open tasks are in §23.

| Id | Severity | Finding | Where addressed |
|---|---|---|---|
| H1 | High | Placement and self-healing without coordination double-run workloads in partitions | §13 (owner + majority + fencing, decided) |
| H2 | High | A scoped deploy key escapes its scope through host paths, host ports, the data directory, or literal secret placeholders | §7 `HostAccess`, §12 placeholders |
| H3 | High | Per-signer replay counters and silent discards break convergence | §7 signed operations |
| H4 | High | Root key is an everyday, unrotatable key; agent forwarding was planned; FIDO keys refused | §6; task R1 |
| H5 | High | A user service lacks the privileges containerd, WireGuard and low ports need | §16 (privileged helper, decided) |
| M1 | Medium | age secrets: joins need re-encryption, removal does not revoke | §12 (one cluster secrets key, decided) |
| M2 | Medium | Every member holds the registry's write capability forever; no limits | §8; task R4 |
| M3 | Medium | A joining node trusts whatever registry its peer returns | §4; task R3 |
| M4 | Medium | Biscuit root block through ssh-agent signs without domain separation | §7 (accepted; spike S1) |
| M5 | Medium | Signed upgrades need root-only authorization and anti-rollback | §20 (anti-rollback kept; Felix made the `upgrade` right delegable) |
| L1 | Low | A `cluster.toml` in the working directory wins silently | §5; task R5 |
| L2 | Low | Nodes accept join tokens of any lifetime | §4; task R2 |
| L3 | Low | Open protocols have no concurrency limit; control socket reads have no timeout | task R6 |
| L4 | Low | n0 services publish node ids and addresses by default | §8 (documented) |
| L5 | Low | A node that dies while asleep goes unnoticed | §19 |

---

## 23. Roadmap

D0–D14 are specified in Part III (order, shared design) and Part IV (one section per task); their design questions and Felix's answers (2026-12-20) are in Part V. R1–R7, S1 and S2 are at the start of Part IV. D15–D18 still need a supervised design pass before an agent starts on them. D19 (the node image, §27) is specified and comes right after D14.

### Review tasks on existing code (do first, small)

- **R1** — Accept `sk-ssh-ed25519@openssh.com` root keys in `init` and `join` (`ensure_ed25519`, `only_ed25519`, the check in `daemon::join::join_cluster`); document `ssh-add -c` and a dedicated root key.
- **R2** — Refuse join tokens valid for more than 7 days on the accepting node (`JoinToken::verify_join`), not only in the CLI.
- **R3** — Join bootstrap: trust only the dialed peer (`NodeRegistry::open`), and after the first sync check it is the founder or holds a valid token before saving the registry id.
- **R4** — Registry limits: entry size, entries per author, and ignore authors that are not member node ids except under `members/` and `removed-nodes/`.
- **R5** — Cluster file: require `--cluster-file` to use `./cluster.toml`.
- **R6** — A semaphore on the open join and removal protocols; a read timeout on the control socket.
- **R7** — Rename the `config` crate (e.g. `orchester-config`): it shares its name with the `config` dependency, which breaks rustdoc's doctest step (`doctest = false` is the current workaround).

### Spikes (before the phase that needs them)

- **S1** — Biscuit root block signed by ssh-agent (§7), before D4. Done when a test signs a Biscuit token through a real ssh-agent and `biscuit-auth` verifies it with the root public key.
- **S2** — Can iroh-docs refuse or prune remote entries during sync (§8), before R4.
- **S3** — `containerd-client` against a real containerd (§16), before D7.
- **S4** — Member relays: an island gateway runs an embedded iroh relay for members only (§8), before D2.5.
- **S5** — Encrypted state, A/B slots and boot counting in the node image (§27), before D19.6, D19.7 and D19.9.

### Phases

Build order (Felix, 2026-12-20): D3 → D4 → D0 → D2 → D9a → D7 → D8 → D6 → D9b → D10 → D13 → D11 → D12 → D14, then D15 → D16 → D18 → D17. D19 (2026-12-22) goes between D14 and D15.

- **D3** — Cluster state: signed operations in the state document, the deterministic fold, retention (§7, §8). *Started:* the node registry.
- **D4** — Biscuit delegation, rights, `keys` commands, `HostAccess`, revocation and root key rotation (§6, §7).
- **D0** — Management without SSH (CI): iroh client ALPN with `Signed<SessionClaims>` (§5).
- **D2** — Gossip topics and envelopes, member relays (§8). *Started:* gossip runs, no topic joined.
- **D9a** — Heartbeats, liveness and the majority check (§8).
- **D7** — The privileged helper, then containerd (§16).
- **D8** — Scheduler and placement (§13).
- **D6** — Encrypted overlay: kernel WireGuard, iroh fallback, forwarding, IPv4 and IPv6 addresses, isolation (§17).
- **D9b** — Self-healing (§13).
- **D10** — Secrets encryption (§12).
- **D13** — Resolving secret placeholders at container start (§12).
- **D11** — DNS service discovery (§14).
- **D12** — Rolling upgrades (§20).
- **D14** — Power management (§19).
- **D19** — orchester-os, the flashable node image with automatic system updates (§27).
- **D15** — Proxy integration (§11).
- **D16** — Static volumes (§15).
- **D18** — Dynamic replicated volumes (§15); needs its own design pass.
- **D17** — Live data in the TUI (§21).

D1 (iroh endpoint setup) and D5 (join flow) have no work left.

---

## 24. Open Design Decisions

None at the moment. A new open question goes here with its options and a recommendation, and is decided by Felix before the phase that depends on it.

### Deferred past v1

Prometheus metrics and OpenTelemetry traces; multi-cluster federation; a Rhai language server; a cluster-wide image cache on `iroh-blobs`; an audit log built from the signed operations; an ML-backed scheduler (`smartcore`); learned scheduler weights and weight overrides; the measured topology graph and islands (§9); automatic resource adjustment (§18); `keys.rhai`, `secrets.rhai` and the `ReadSecrets` right; the podman runtime; tracking iroh 1.0 (pin to a stable minor version, highest external dependency risk).

---

## 25. Library Decisions

- **`redb`** over SQLite, `sled`, RocksDB, `toasty`: pure Rust, typed tables, ACID. `sled` stalled, `rust-rocksdb` needs C++, `toasty` targets relational web apps.
- **iroh** (`iroh`, `iroh-gossip`, `iroh-docs`, `iroh-blobs`): dial by key removes IP management; iroh-docs gives replicated state with sync and persistence; iroh-blobs covers upgrades and later image caching; relays cover NAT. Pre-1.0 is the main risk.
- **`ssh-key` + `sshsig`** for root signatures: the root key stays in the sysadmin's agent, and namespaces give domain separation.
- **`biscuit-auth`** for delegation: offline attenuation, Datalog checks, revocation ids. Considered and not chosen: `rcan` (no revocation, very young), `meadowcap` (tied to Willow), `p2panda-auth` + `p2panda-encryption` (would replace iroh-docs and signed operations), `ucan` (no stable Rust release), Keyhive (research stage).
- **`age`** for secrets: simple, audited, supports SSH Ed25519 recipients.
- **Kernel WireGuard plus IP over iroh** over `boringtun` alone: the kernel module gives the most throughput, iroh datagrams reach every peer iroh reaches (Felix, 2026-12-20).
- **containerd + `containerd-client`** over `youki`, Docker/`bollard`, raw OCI + runc: no pure-Rust full runtime exists, containerd is everywhere, and the containerd project maintains the bindings; the trait keeps it pluggable.
- **`hickory-server`** for DNS: the established Rust DNS server.
- **User-supplied proxy (Caddy, Traefik)** over `pingora` or `hyper` + `tower`: `pingora` needs Clang and Perl and wants to own `main()`; building routing, load balancing, health checks and ACME ourselves is out of scope.
- **`rhai`** over Lua, JavaScript, YAML/TOML, TypeScript: embeds in Rust with no external runtime; type checking comes from serde with `deny_unknown_fields`.
- **`ratatui`**: the standard Rust TUI library.

---

## 26. Development

### Hosting

The repository lives on GitHub at `github.com/m1212e/orchester` since 2026-12-20. It moved from Codeberg so agents can work unsupervised: one pull request per task, auto-merged once the required checks `check`, `e2e` and `guard` of `.github/workflows/ci.yml` pass (GitHub Actions has Docker for the e2e tests). Codeberg's commit history was not carried over, because this repository uses SHA-256 object ids; the import commit names the Codeberg commit it copies.

### Workspace

| Crate | Purpose |
|---|---|
| `crates/orchester` | The binary: CLI definition and one module per command |
| `crates/daemon` | The daemon as a library: `run`, `run_until`, control socket, registry, gate, join, removal, signed statements |
| `crates/db` | Node-local `redb` stores |
| `crates/config` | `AppConfig`, config file, env and flag precedence |
| `crates/types` | Shared structs, enums, errors, traits; no logic |
| `crates/compose` | Rhai engine and `evaluate` |
| `crates/testkit` | In-process cluster of daemons, `MockContainerRuntime` |
| `crates/e2e` | End-to-end tests on Docker |

### Commands

```bash
just check         # fmt + clippy -D warnings + all tests; must pass before every commit
just test          # cargo test --workspace
just up [N]        # init node 1 and join the others, N daemons in the background (default 2)
just ps            # which dev nodes run
just logs 1        # follow node 1's daemon log
just run 2 <args>  # any orchester subcommand as dev node 2
just client <args> # orchester as the admin's machine, e.g. just client discover node1
just down          # stop all dev daemons; just clean also wipes .dev/
just e2e [filter]  # build images and an instrumented binary, run the e2e tests (needs Docker)
just os-image      # build the node image (D19, needs Nix)
just os-test [name] # boot the image in VMs and run its tests (D19, needs Nix)
just coverage      # unit + e2e line coverage → target/coverage (html, lcov.info, summary.txt)
just e2e-up        # machines to try things by hand: just e2e-admin init node1, then just e2e-down
```

Dev node N uses `.dev/nodeN` and iroh port 11203 + N. `scripts/dev-ssh` stands in for ssh (`ORCHESTER_SSH`), and a dev-only SSH agent signs as the root key.

### Tests

- **Tests first:** for each feature, write the e2e tests from this document first, watch them fail, then implement until they pass. After a phase, a supervised session checks `just coverage` and closes gaps (agents do not run it).
- **Unit tests** sit next to the code in `mod tests`, named as a sentence about the behaviour (`refuses_a_removal_not_signed_by_the_root_key`). `db` keeps its own `test_support` module for its unit tests.
- **In-process tests** (`testkit`): `TestCluster::start(n)`, `add_node`, `TestNode::{socket, stop, stopped}`, `eventually`. Each node runs on its own thread with a current-thread runtime, because the daemon future is not `Send`. Use `testkit` only from integration tests (`crates/*/tests/`): a unit test inside `daemon` or `db` that pulls it in gets a second copy of its own crate.
- **e2e tests** (`crates/e2e`) run the real binary on Docker: an `admin` machine with the root key in an SSH agent and `node1`–`node4` with sshd, a `systemctl` stand-in and an entrypoint playing the systemd user manager. Each test starts its own cluster: `#[test]` + `#[ignore = "needs Docker; run with `just e2e`"]`, `Cluster::start("<unique-name>", n)`, commands through `cluster.admin(..)` / `cluster.node(..)`, then `.expect_success()` or `.expect_failure()` and an assertion on the output. For a refusal, assert on the error text. Add an e2e test for every command that reaches a node. Not covered by e2e (the CLI cannot wipe cluster state and keep a node key): reusing a join token and rejoining a removed id; unit tests in `daemon` cover both.

### Conventions

- One module per command in `crates/orchester/src/<name>.rs`, exposing `<Name>Args` or `<Name>Command` and `handle`.
- Public structs derive `Debug`, `Clone`, `Serialize`, `Deserialize` unless there is a reason not to.
- `anyhow::Result` from `main` and command handlers; `thiserror` for the error types in `types`.
- No `unwrap()` outside tests.
- Wire enums (`ControlRequest`, `ControlResponse`, anything stored with postcard) only grow at the end. With postcard, never use `skip_serializing_if`.
- Add crates with `cargo add` when a phase needs them, not ahead of time. Planned: `biscuit-auth` (D4), `containerd-client`, `tonic` (D7), `age` (D10), `hickory-server` (D11), `zbus` (D14).
- One branch per task (`task/<id>`), forked from the latest `main`, so each is reviewed as a small diff.
- Agents work one task per session, one session at a time, from `tasks/tasks.toml`, following Part II: tests from `done_when` first (`scripts/done-when <id> --red`), `just check` before every commit, an entry in `PROGRESS.md`, rulings for what they decide themselves, and questions in `docs/questions.md` instead of edits to this file. CI's `guard` job (`scripts/guard-pr`) enforces the rules on agent PRs; `check`, `e2e` and `guard` are the required checks on `main`.
- After a phase is done, a supervised session updates this file's status markers and §2.

---

## 27. Node Image: orchester-os

**Decided (D19, Felix 2026-12-22), not built.** orchester-os is an immutable NixOS image with nothing on it but what a node needs. Flash it, boot the server, approve it once from the admin's machine: nothing is ever configured or updated on the server by hand. Nobody runs `apt upgrade` or its like: kernel, systemd, containerd, runc, firmware and orchester are one signed image, and the cluster rolls out new images by itself.

A probe image (NixOS 26.11, systemd 262.2, kernel 6.18.70, containerd 2.4.1) booted in QEMU without a shell on it and ran the daemon and the helper; what it taught is in the specs of D19.

### Layout

| Partition | Holds | Protection |
|---|---|---|
| ESP | systemd-boot and one unified kernel image (UKI) per installed version | Secure Boot where it is set up |
| `store` and `store-verity`, two slots (A and B) | the Nix store as erofs, and its hashes | dm-verity; the root hash is in the UKI's command line |
| `seed` | what the node needs to join, until the setup took it | root-signed; wiped after it was read |
| `state` | `/var`: orchester's data, containerd, logs | LUKS2, its key sealed to the TPM where there is one |

- `/` is a tmpfs and `/etc` comes from the image, so a restart resets everything but `/var`.
- There is no shell, SSH server, Nix, Perl, Python, sudo or login. The build fails if bash or Perl gets into the system.
- Open ports: iroh (11204/udp), WireGuard (51820/udp), a member relay's ports, and what a placement asks for.
- The daemon runs as the system user `orchester`, not as a user service (§4). Only `orchester-helper` and the short-lived setup are root (§16).
- `orchester nodes` shows what protects a node: a node without a TPM or Secure Boot joins and is marked, unless its image was written with `--require-tpm` or `--require-secure-boot`. Without a TPM `state` is not protected at all, so the node is shown as not encrypted. A TPM without Secure Boot protects a disk that is taken out, not a server that is taken whole.

### Joining

1. `orchester image write --name web1 --wait /dev/sdX` on the admin's machine checks the image's signature, writes it, and adds a **seed**: cluster id, root public key, peers, the node's name, a fresh enrolment key, and `EnrolClaims { cluster_id, enrol_key, name, expires_at }` signed by the root key (or a key with the `join` right).
2. The server boots, installs itself to its internal disk if it was started from a stick, and generates its node key itself.
3. It shows the claims to a member over `orchester/enroll/0` (open, like the join protocol) and proves that it holds the enrolment key. That makes it **pending**, not a member.
4. The admin's machine signs an ordinary join token for the node id: at once with `--wait`, later with `orchester node approve <name>`. Membership still rests on join tokens only (§4).
5. The node fetches the token, checks that it is of the seed's root key, joins, and deletes the seed.

A lost stick does not let anyone in. Whoever copies it can only ask first, so an enrolment key that two node ids show is a conflict nobody can approve, and `--wait` stops on it.

The setup never overwrites a disk that holds data: it installs to the only empty internal disk, or to the one named with `--disk` when the image was written.

### Automatic updates

- **What is updated.** The whole system, as one image. `cluster upgrade` (§20) keeps replacing the binary on nodes set up by hand; orchester-os nodes ignore it and have their own version track, because most of their releases change system packages and not orchester.
- **Where updates come from.** A scheduled workflow looks every day whether newer packages of the stable NixOS branch close a serious CVE (CVSS 7 or higher) in the last release. If so it releases at once, as a *security release*; everything else waits for a weekly *normal release*. Either way it builds the image, runs the image tests, and publishes a release signed with the release key, without anyone's approval. A new orchester version is released by Felix. The public half is built into the image and the CLI.
- **Who decides.** An operation `SetOsUpdates` (root key, or a key with the `upgrade` right) turns automatic updates on, once per cluster, with a time window and a soak time. Without it a cluster installs nothing. Normal releases wait 24 h and for the window. Security releases wait 2 h and ignore the window, unless the policy says `--strict-window`.
- **How they roll out.** One member checks for releases and puts the signed manifest into the registry; the images travel over `iroh-blobs`. The first node is a trial: the others wait until it has run the new version without trouble for 1 h (30 min for a security release). Then nodes update one at a time in the order of §20 and only with a majority: move the containers away, write the inactive slot, restart.
- **Who checks.** The helper verifies the release signature and every hash itself, and refuses older versions, so a taken-over daemon cannot install a system of its own.
- **Stability first.** Packages come from the stable NixOS branch and the kernel from its default LTS series; no unstable packages. A release that fails an image test is never published.
- **Rollback.** A new system counts as good once the daemon, the helper and containerd answer and another member is reachable. After three failed starts systemd-boot goes back to the old slot, and the rollout stops there.

`/var` outlives both slots, so a version must be able to read the data of the version before it and the other way round. The release key weighs almost as much as the root key: with automatic updates on, its holder can run code on every orchester-os node.

### Limits of the first version

x86_64 with UEFI only. The founder of a cluster is a server set up with `orchester init`. Addresses come from DHCP or IPv6 autoconfiguration, or from `--ip`; no Wi-Fi. Secure Boot needs the firmware in setup mode once. `power.wake_hook` does not work, since it needs a shell.

---

# Part II — How agents work

Part I says what orchester is and how it is designed; Parts III and IV turn
it into work an agent can do alone.

| File | What it holds | Who changes it |
|---|---|---|
| `orchester.md` | Design (Part I), these rules (Part II), roadmap and shared design (Part III), task specs (Part IV), design decisions (Part V) | Felix (or a supervised session he approves) |
| `tasks/tasks.toml` | Every task with its spec section, dependencies, size, `done_when` and `status` | Agents change only `status` and `blocked_by` |
| `PROGRESS.md` | One entry per agent session | Agents append |
| `docs/questions.md` | Questions an agent could not answer from the spec | Agents add questions, Felix answers |
| `docs/findings/<id>.md` | Results of a spike | The agent doing the spike |

## What makes a task ready

A task may be `todo` only if all of this holds; otherwise it stays `blocked`.

1. **One outcome.** It changes one behaviour or adds one capability, described in one sentence.
2. **Small.** `S` is up to about two hours of focused work, `M` up to about half a day. Anything larger is split.
3. **Located.** The spec names the files and functions to change and the pattern file to copy from.
4. **Decided.** No step needs a design choice. If one does, it is a question for Felix, not for the agent.
5. **Provable.** `done_when` lists commands that pass only when the task is done: named tests (written first, failing first), `just check`, and `just e2e` when a node is involved. An e2e test is named as `grep -q 'fn <name>()' crates/e2e/tests/<file>.rs` next to `just e2e`; `scripts/done-when` checks that this is a real, non-empty `#[test] #[ignore = "needs Docker…"]` function, and CI's `e2e` job runs it. An image test (D19) is a file under `nix/tests/` next to `just os-test <name>`; CI's `os` job runs it. A test that guards behaviour which already works goes in `keeps_passing`, not `done_when`, because it cannot fail first. "Looks right" is never a criterion.
6. **Safe to fail.** It can be reverted on its own; wire enums only grow at the end.

A spike is a task whose output is knowledge, not code: its `done_when` is a findings file that answers the spec's questions, with the code that proved each answer. The first line of the findings file is `Verdict: works as specified`, `Verdict: works with changes` or `Verdict: does not work`. The tasks that build on a spike stay `blocked` until Felix has read the findings and checked their spec (S1 → D4.1, S3 → D7.2, S4 → D2.5, S5 → D19.6, D19.7 and D19.9).

## Session routine for an agent

Only one agent session runs at a time. Sessions run one after another, so a
task's `in_progress` status, `tasks.toml` and `PROGRESS.md` never conflict
between two open pull requests.

1. Read `CLAUDE.md`, the last entries of `PROGRESS.md`, `git log --oneline -20` and `tasks/tasks.toml`.
2. **Open agent PRs first.** If a pull request titled `<id>: …` or `FIX: …` is still open, this session finishes it instead of starting a task: check out its branch, read its CI failure, fix it on that branch (see "When CI fails"), and make sure auto-merge is on. This holds for a `<id>: blocked on Q<n>` pull request too: once its CI is green and auto-merge is on, it merges itself, and the queue moves on to the next task. A draft (after three failed pushes, see "When CI fails") waits for Felix: end the session. Never open a second agent PR next to an open one.
3. **Red main.** Run `just check` on the latest `main`, and look at the newest CI run on `main` (`gh api "repos/m1212e/orchester/actions/runs?branch=main&per_page=1"`, then its jobs): a red `e2e` there counts as a red `main` too, even without Docker here. If either fails, open a pull request titled `FIX: <what failed>` that fixes only that, with an entry in `PROGRESS.md`, and end the session.
4. Pick the first task with `status = "todo"` whose `depends_on` are all `done`. If there is none, the queue is empty: end the session and say so; do not invent or split tasks. Set it to `in_progress` and commit that on the branch `task/<id>`, forked from the latest `main`.
5. Read its spec section in Part IV (the `spec` link in `tasks.toml`), Part III, and the Part I sections the spec cites.
6. Write the tests named in `done_when` first (and those in `keeps_passing`, if they do not exist yet). Run `scripts/done-when <id> --red`: every named unit test must exist and fail for the right reason, every named e2e test must exist; add `--e2e` when Docker works here (see "Environment"), so the e2e tests must fail too. `keeps_passing` tests are left out of `--red`. If a `done_when` test passes before your change, that is a question (step 10), not a reason to weaken it. Keep the output for the PR.
7. Implement until `scripts/done-when <id>` passes. It runs every `done_when` command and fails if a named test did not run. Do not change other tests to make them pass; never skip, ignore or delete a test.
8. Review your own diff before opening the PR (with `/code-review` where it is available). Fix every correctness finding with a test that fails first; list minor findings in the PR instead.
9. Set `status = "done"`, append to `PROGRESS.md`, commit with a message naming the task id, push `task/<id>` and open a pull request into `main` titled `<id>: <title>`. A FIX pull request (step 3) uses a branch `fix/<what>`; `scripts/guard-pr` treats every `task/…` and `fix/…` branch as an agent PR and fails one whose title does not start with a task id or `FIX:`. The body holds the `--red` output, the rulings you made (see below) and anything the next session must know. Enable auto-merge (`gh pr merge <n> --auto --squash`; in a Claude Code cloud session, where `gh pr` and GraphQL are refused, `gh api -X PUT repos/m1212e/orchester/pulls/<n>/ccr/auto_merge -f merge_method=squash`); if both are refused (no GraphQL, or auto-merge off for the repository), say so in the PR, request Felix's review (see "Telling Felix") and end the session. CI runs `check` (`just check`), `e2e` (`just e2e`) and `guard` (`scripts/guard-pr`, then `scripts/done-when <id>`); the PR merges itself when all three are green. Never merge by hand or disable a check.
10. If the spec is unclear or wrong in a way the rules below do not let you decide: add a question to `docs/questions.md`, set the task to `blocked` with `blocked_by = "docs/questions.md Q<n>"`, revert unfinished code, log it, and open the PR with only those changes (title `<id>: blocked on Q<n>`). Enable auto-merge on it like in step 9: it merges once CI is green, so the next session picks the next task while the question waits. Request Felix's review on it (see "Telling Felix"). Then the session ends: do not pick another task in the same session. Tasks that depend on the blocked one stay out of reach by step 4 until Felix answers and sets it back to `todo`.

One task per session. Do not start a second task in the same session, and do not edit `orchester.md`, `CLAUDE.md`, `justfile`, `scripts/`, `.github/` or anything under `docs/` except `docs/questions.md` and `docs/findings/`. `scripts/guard-pr` fails the PR if you do.

## What you decide yourself, and what you ask

A spec cannot name everything. Decide these yourself, without asking:

- Names, signatures and placement of private helpers, test helpers and test fixtures.
- How a test builds its inputs, as long as it asserts what the spec says.
- Error and log wording, except text the spec quotes, which is exact.
- Small refactors inside the files the task touches that the change needs.
- Adding a dev-dependency, or a feature of a crate already in `Cargo.toml`.
- Which of two equivalent ways to write something, when the spec does not say.

Write each such choice as a ruling in the PR body and in `PROGRESS.md`:
`Ruling: <what you decided> — <why> — <what it costs if wrong>`.

Stop and ask (step 10) when the step would:

- change a wire format, a postcard or `redb` layout, or a wire enum other than appending at the end;
- change security behaviour beyond what the spec says: what is accepted, refused, trusted or signed;
- change the CLI surface (commands, flags, output that scripts read) beyond the spec;
- add a runtime dependency the spec or §26 does not name;
- contradict Part I, the code, or another task spec;
- need a test outside `done_when` to be changed, or the spec's tests cannot be written as described.

Where a spec explicitly leaves a point to you ("rule which", "choose and
rule"), decide it and write the ruling, even if it touches the list above:
the design pass already accepted that either answer is fine. Everything else
on the list stays a question.

## When CI fails

- Read the failing job's log and fix the cause on the same branch.
- A failure in code the PR did not touch may be a flaky test: re-run the failed jobs once. If it passes, note the flaky test in `PROGRESS.md` and in the PR. If it fails again, treat it as real.
- After three pushes that do not make CI green, stop: convert the PR to a draft, add a question to `docs/questions.md` with what you tried, request Felix's review (see "Telling Felix") and end the session. The next session's step 2 finds the draft and does not start new work; Felix decides.

## Telling Felix

Felix does not watch the sessions. Whenever a session ends with something
only he can resolve, it tells him on GitHub, where he gets a notification:

- a task blocked on a question, or a PR turned into a draft: request his review on that PR (`gh api -X POST repos/m1212e/orchester/pulls/<n>/requested_reviewers -f 'reviewers[]=m1212e'`);
- a spike finished: the same on the spike's PR, so he checks the findings and unblocks the task that waits for them;
- an empty queue (step 4): open an issue titled `Queue empty after <last done task id>` that lists the `blocked` tasks and what each waits for, assigned to `m1212e`; skip it if such an issue is already open.

## Environment

The session needs Rust (the version in `rust-toolchain.toml`; rustup installs
it), `just` (if missing: `cargo install just --locked`), `python3` (3.11+), `git`, `gh`, and OpenSSH's `ssh-keygen` and
`ssh-agent`. Commit as Felix's GitHub account, never under an AI or tool
name: `git config user.name m1212e` and
`git config user.email 14091540+m1212e@users.noreply.github.com`, and no
`Co-Authored-By` or "Generated with" lines in commits or PRs. Check first with `docker info`:

- Docker works (privileged containers allowed): run everything locally, including `just e2e` and `scripts/done-when <id> --red --e2e`.
- Nix is needed for D19's image tests (`just os-test`); without it, let CI's `os` job prove them and say so in the PR.
- No Docker: run `scripts/done-when <id> --skip-just` plus `just check` locally, and let CI's `e2e` job prove the e2e tests; say so in the PR. A spike whose proof needs Docker (S3, S4) or a task whose e2e tests fail in CI for a reason you cannot see locally after the three pushes of "When CI fails" is a question.

CI's `e2e` job has 60 minutes. If a task's e2e tests make it take longer
than about 45 minutes, say so in the PR and add a question; how to split
the suite is Felix's call.


## Starting sessions

Felix (or a scheduled trigger) starts each session in this repository with a prompt such as:
"Work on orchester following Part II of orchester.md: one session routine, then stop."
D0–D14 are specified in Part IV (overview and shared design in Part III, read it before any D task). Felix answered their design questions (Q1–Q20, Part V) on 2026-12-20, so they are `todo`, except the tasks that wait for a spike's findings (see "What makes a task ready"). When the queue is empty, the next phases (D15+) need a supervised design pass first.

---

# Part III — Roadmap: order and shared design

The task specs in Part IV turn §23 into tasks. This part holds what they
share: the order, the types and modules several phases build on, and
conventions. Read it before any D task.

Felix answered every design question (Q1–Q20, Part V) on 2026-12-20; the
specs and Part I follow those answers.

## Order (Q1)

```
R1–R7, S1, S2      review fixes and spikes
D3   cluster state: signed operations, fold, deploy
D4   delegated keys, revocation, root rotation             (needs S1)
D0   management without SSH
D2   gossip topics, peer addresses, gateway relays         (needs S4 for D2.5)
D9a  heartbeats, liveness, majority                        (D9.1–D9.3)
D7   privileged helper, containerd runtime                 (spike S3 first)
D8   placement and running containers
D6   container network
D9b  self-healing                                          (D9.4–D9.6)
D10  secrets
D13  secret placeholders at container start
D11  DNS
D12  rolling upgrades
D14  power management
D19  orchester-os, the node image                          (spike S5 for D19.6, D19.7, D19.9)
```

After D19 come D15 (proxy), D16 (static volumes), D17 (live TUI) and D18 (dynamic, replicated volumes); each needs its own design pass first (Q2).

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
| `os/<id>` | the node itself | as `version/<id>` | D19 |
| `pending/<id>` | any member | its enrolment claims and proof verify, it has not expired, and the node is not a member | D19 |
| `os-release/<version>` | any member | signed by the release key | D19 |
| `placements/<container path>/<replica>` | the placement owner | author is a member; highest fencing token wins | D8 |
| `secrets-key/<id>` | any member | decrypts to the key whose recipient the signed `SetSecretsKey` names | D10 |

All node-written values are postcard structs whose first field is the node
id they describe; readers drop a value whose author or id does not match,
exactly like `NodeRegistry::list_nodes` does for `nodes/`.

### Retention of operations (Q3, D3.7)

Operations live in their own iroh-docs document, the state document. So it
does not grow forever, every node applies the same deterministic rule and
deletes its own copies of what the rule drops:

- Every object (deployment, pin, secret, node state, key, secrets key, cluster config, upgrade) is versioned by a sequence number `seq` that the signer sets to the current `seq` + 1. The fold takes each object's operations in `seq` order; the first operation of each `seq` applies, later ones with the same `seq` are conflicts. Because the order comes from `seq`, not from a chain of hashes, old versions can be deleted without breaking anything, and a replayed old operation still loses. A gap in the `seq` (pruned or not yet synced operations) is allowed: every operation sets its object's state without needing the ones before it, except where a spec names an *anchor* (below).
- `retained(ops, authority)` is computed from the operation set alone (never from a snapshot), and the fold runs over the retained set only (D3.7). Per object it keeps the operations with the **5** highest `seq` values, plus the object's anchor: for a live deployment, the `Deploy` that set its containers, however old. The newest operation of a deleted object is its tombstone and is among those 5, so a replayed old deploy cannot bring the object back, however long ago it was deleted. Always kept, whatever their age: every `RevokeKey`, `RegisterKey`, and the newest `SetSecretsKey` of each generation still in use.
- Dropped: older versions below the 5 (an old or replayed operation there reports `Conflict`); `Conflict` and `Invalid` operations whose clock is more than **30 days** before the newest clock of a *candidate* in the set ("cluster time", so the rule does not depend on a node's wall clock; only candidates count, so nobody can move cluster time with an invalid operation that carries a clock far in the future).
- Every task that appends an `Operation` variant adds it to `state::object_of` and `state::retention::anchor_of`. Both are exhaustive `match`es without a `_` arm, so a new variant does not compile until its object and anchor are decided in its spec.

The fold ignores dropped operations, so nodes agree whether or not they
already deleted them. A removed node's entries cannot be deleted by others
and stay on disk; they never count.

### The `state` crate (D3)

`crates/state` is pure logic: no iroh, no tokio, no I/O. It holds:

- `state::Hlc` — hybrid logical clock `{ wall_ms: u64, logical: u32 }`, ordered by both fields.
- `state::OpHash` — 32-byte blake3 hash, `Display` as lowercase hex.
- `state::SignedOperation` — the envelope (Q4), `sign_with`, `verify`, `hash`.
- `state::Operation` — the payload enum. It only grows at the end. Variants by phase: D3 `Deploy`, `Undeploy`, `Redeploy`; D4 `RegisterKey`, `RevokeKey`; D8 `SetPin`, `ClearPin`, `SetNodeState`; D10 `SetSecretsKey`, `SetSecret`, `DeleteSecret`; D12 `Upgrade`; D14 `ApplyClusterConfig`; D19 `SetOsUpdates`.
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
`crate::ops::submit` in `crates/orchester/src/ops.rs` (D3.5 gives the exact
signature).

### Control requests over iroh (D0)

On the control socket the caller is the node's own user, who may do
anything. Over iroh (D0.1) the caller is the holder of a session, signed by
the root key or by a delegated key with its token. Each request needs this
much; `crates/daemon/src/client.rs` holds it as `fn access(&ControlRequest) -> Access`
with `enum Access { AnySession, Right { right: &'static str, space: Option<SpacePath> }, LocalOnly }`,
an exhaustive `match` with no `_` arm, so every variant a later phase
appends must be classified here (and in its spec) or the crate does not
compile. A root-key session passes every check but `LocalOnly`. A
`Right` check runs the D4 authorizer with the session's token, the
session's signer and the node's current time (sessions are short-lived;
operations still use their own clock); `space: None` means the token must
grant all spaces.

| Request | Over iroh needs | Why |
|---|---|---|
| `NodeInfo`, `Nodes`, `NodeStatus`, `NetPaths`, `OperationStatus`, `ObjectVersion`, `Deployments`, `Containers`, `Keys`, `KeptOperations`, `RootSignedOperations`, `RootSequence`, `SecretsKey`, `Secrets` (names only, never values), `Upgrade`, `UpgradeStatus`, `ClusterConfig` | any valid session | read-only cluster metadata that every member holds anyway |
| `SubmitOperation`, `RemoveNode`, `RotateRoot`, `SleepNode` | any valid session | the payload carries its own signature and is authorized by the node exactly as when it arrives over SSH |
| `Logs` | right `deploy` for the container's space | container output can hold secrets |
| `WakeNode` | right `nodes`, all spaces | costs power on another machine |
| `PendingNodes`, `AdmitNode` | any valid session | a list every member holds; the token carries its own signature |
| `SystemLogs` | right `nodes`, all spaces | system logs can name what other spaces run |
| `AddBlob` | `LocalOnly` (refused over iroh) | names a path on the node's disk |

A refused request gets `ControlResponse::Error { message: "This request needs the right {right} for {space}" }`
or `"This request is only served on the node's control socket"`.

### Wire enums

`ControlRequest`, `ControlResponse`, `Operation`, the helper's
`HelperRequest`/`HelperResponse`, gossip payloads and every node report only
grow at the end. Each spec says which variants a task appends, in which
order. When two tasks append to the same enum and `depends_on` does not order
them, the variants land in the order the tasks are done: nothing is rolled
out before the first release, so that order is fine. Never reorder variants
that are already on `main`.

## Conventions for D tasks

- **Named e2e tests.** `scripts/done-when` cannot run an ignored e2e test by name. A task names its e2e tests as `grep -q 'fn <name>()' crates/e2e/tests/<file>.rs` plus `just e2e`; CI's `e2e` job runs them.
- **Integration tests across daemons** go in `crates/testkit/tests/<topic>.rs` and are named in `done_when` as `cargo test -p testkit <fn name>`.
- **Fakes.** Anything touching the host (container runtime, helper, power, network devices) sits behind a trait with a fake in `testkit` or in the module's `tests`. The e2e daemons use real implementations except where a spec says an environment variable selects a fake.
- **Time.** Logic that depends on time takes `now` as a parameter (pure functions) so unit tests need no sleeping.
- **Dependencies** named in a spec may be added with `cargo add`; anything else is a question (Part II).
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

---

# Part IV — Task specs, in build order

Each `###` heading below is one task in `tasks/tasks.toml`; its `spec` field links here (`orchester.md#d31` for D3.1).

## Review fixes (R1–R7) and spikes (S1, S2)

Small fixes from the December 2026 review (§22, §23). Each
section is one task in `tasks/tasks.toml`.

---

### R1

**Accept FIDO (`sk-ssh-ed25519@openssh.com`) root keys.** (§6)

Today only plain Ed25519 SSH keys can be the root key. Hardware keys
(YubiKey, `ssh-keygen -t ed25519-sk`) are refused, although `ssh-key` 0.6
verifies their signatures (`public::SkEd25519` implements `Verifier`).

Steps:

1. `crates/orchester/src/init/mod.rs`:
   - `ensure_ed25519`: accept `Algorithm::Ed25519` and `Algorithm::SkEd25519`. Error text: "Only Ed25519 keys (ssh-ed25519 or sk-ssh-ed25519) can be the root key, …".
   - `only_ed25519`: keep both algorithms; same wording in its error.
2. `crates/daemon/src/join.rs`, `join_cluster`: the `ensure!` on the token signer's algorithm accepts both.
3. Nothing else changes: `Signed::verify` already calls `PublicKey::verify`, which handles both.

Tests (write first):

- `init::tests::ensure_ed25519_accepts_an_sk_ed25519_key` — build an sk key in the test: `ssh_key::public::SkEd25519::new(ed25519_public_key, "ssh:")` from a random `ssh_key::public::Ed25519PublicKey` (or the public half of a test `ed25519_dalek::SigningKey`), wrap it in `ssh_key::PublicKey`, and assert `ensure_ed25519` returns it.
- `init::tests::only_ed25519_keeps_sk_ed25519_keys` — a list of an RSA key, an Ed25519 key and an sk-Ed25519 key keeps the last two.
- `signed::tests::verify_accepts_an_sk_ed25519_signature` — build an `SshSig` over `Hello(1)` in the test namespace with an `SkEd25519` public key and a signature produced as a FIDO authenticator would: `ssh_key::Signature::new(Algorithm::SkEd25519, bytes)` where `bytes` is the 64-byte Ed25519 signature over `sha256(application) || flags(0x01) || counter(u32 BE) || sha256(signed_data)` followed by `flags` and `counter`, made with a test `ed25519_dalek::SigningKey` (add `ed25519-dalek` as a dev-dependency of `daemon` if it is not reachable through `ssh-key`). Assert `verify` returns `Hello(1)`. If constructing this is not possible with the crate's public API, mark the task blocked with a question.

Not in scope: requiring the "user present" flag. Note it in `PROGRESS.md` if you see an easy way. Also not in scope: documenting `ssh-add -c` and a dedicated root key; §6 already says it.

---

### R2

**Nodes refuse join tokens valid for more than 7 days.** (§4)

Steps:

1. Move `MAX_VALIDITY` from `crates/orchester/src/token.rs` to `crates/daemon/src/join.rs` as `pub const MAX_TOKEN_VALIDITY: Duration` (7 days); `token.rs` uses it.
2. Add `const CLOCK_SKEW: Duration = Duration::from_secs(5 * 60);`.
3. `JoinToken::verify_join`: after the expiry check, fail with "The join token is valid for longer than 7 days" if `claims.expires_at > unix_now() + MAX_TOKEN_VALIDITY + CLOCK_SKEW`.
4. `verify_member` is unchanged: a member stays a member whatever its token said.

Tests (in `join::tests`):

- `verify_join_rejects_a_token_valid_for_too_long` — `expires_at = unix_now() + 8 days`; the error contains "longer than 7 days".
- `verify_member_ignores_the_validity` — the same token passes `verify_member`.
- The existing `a_huge_validity_does_not_overflow` still passes.

---

### R3

**A joining node trusts only the peer it joined through, and checks it.** (§4, finding M3)

Today `NodeRegistry::open` trusts every node listed in the ticket until the first sync, and nothing checks that the peer belongs to the cluster.

Steps:

1. `crates/daemon/src/join.rs`, `join_cluster`: when `request_join` succeeds for `peer`, keep only that peer in the ticket before storing it: `ticket.nodes.retain(|node| node.id == peer.id)`. Fail with "The node did not list itself in the registry ticket" if none is left.
2. `crates/daemon/src/node_registry.rs`:
   - Split `Members::is_member` into a private `async fn is_recorded_member(&self, node_id) -> anyhow::Result<bool>` (removed → false; founder → true; else a valid join token) and `is_member` (= bootstrap or `is_recorded_member`).
   - `finish_first_sync`: after `wait_for_sync`, for the peer in `first_sync.peers` (there is exactly one now), require `self.is_recorded_member(peer.id)`. If it is not, return "The node {id} we joined through is not a member of cluster {cluster_id}" and do **not** store the registry id or clear `bootstrap`.
3. No change to the wire protocol or `redb` layout.

Tests (write first):

- `join::tests::the_stored_ticket_names_only_the_answering_peer` — put the filtering of step 1 in `fn ticket_for_peer(ticket: DocTicket, peer: iroh::PublicKey) -> anyhow::Result<DocTicket>` in `join.rs` and call it from `join_cluster`. The test builds a `DocTicket::new(capability, vec![addr_a, addr_b])` (any `Capability`, e.g. `Capability::Read(NamespaceId::from(&[7; 32]))`; `EndpointAddr::new(node(1))`, `EndpointAddr::new(node(2))` with the module's `node` helper) and asserts `ticket_for_peer(ticket, node(2))` keeps only `node(2)`. Add a second assertion that a ticket without the peer fails with "did not list itself".
- `node_registry::tests::first_sync_fails_if_the_peer_is_no_member` — node X creates its own registry for another cluster id with the same root key, shares a ticket, and the new node opens a registry from that ticket and runs `finish_first_sync` against X: it fails with "is not a member", and `db.registry().id()` stays `None`.
- `node_registry::tests::first_sync_succeeds_through_a_joined_member` — founder F, member M admitted with a token; the new node syncs through M only: succeeds.
- `just e2e` must still pass unchanged.

---

### R4

**Registry limits.** Blocked until spike S2 says what iroh-docs allows. A supervised design pass writes the steps here.

Goal (from §8): a compromised member cannot fill other nodes' disks through the registry document **or the state document (D3.3)** — limit entry size and the number of entries per author, and ignore authors that are not member node ids except under `members/` and `removed-nodes/` (and their `-endorsed` twins, D4.8). The state document accepts `ops/` entries from every member (each up to 1 MiB, no count limit yet), and retention (D3.7) deletes only a node's own entries, so the design pass must cover junk `ops/` entries too, including ones that never become valid.

---

### R5

**Use `./cluster.toml` only when passed with `--cluster-file`.** (§5, finding L1)

Steps:

1. `crates/config/src/lib.rs`, `cluster_file_path_from`: drop the working-directory step. Order: configured `cluster_file`, else `<client_dir>/cluster.toml`.
2. `crates/orchester/src/known_nodes.rs`, `load_in_use`: if no `cluster_file` is configured and `./cluster.toml` exists, print to stderr "Ignoring ./cluster.toml; pass --cluster-file ./cluster.toml to use it." before "Using cluster file …".
3. Update the `--cluster-file` help text in `main.rs`: "The cluster file to use [default: cluster.toml in the client directory]".
4. Check the `justfile` and `crates/e2e` for any reliance on a working-directory `cluster.toml` (there should be none: `just client` sets `ORCHESTER_CLIENT_DIR`).

Tests:

- Rename `cluster_file_in_the_working_dir_takes_precedence` to `cluster_file_in_the_working_dir_is_ignored_without_the_flag` and assert the client-dir path is returned even though `./cluster.toml` exists.
- `configured_cluster_file_overrides_the_working_dir` keeps passing.
- `just e2e` passes.

---

### R6

**Limit open protocols and time out the control socket.** (finding L3)

Steps:

1. New `crates/daemon/src/limit.rs`: `pub(crate) struct ConnectionLimit(Arc<tokio::sync::Semaphore>)` with `new(max: usize)` and `try_enter(&self) -> Option<tokio::sync::OwnedSemaphorePermit>`.
2. `JoinProtocol` and `RemovalNotices` each get a `limit: ConnectionLimit` (32 each, `const MAX_OPEN_REQUESTS: usize = 32` in `lib.rs`). In `accept`, `let Some(_permit) = self.limit.try_enter() else { connection.close(2u32.into(), b"busy"); return Ok(()); };` before any work.
3. `crates/daemon/src/control.rs`, `serve`: wrap the request read in `tokio::time::timeout(Duration::from_secs(5), …)`; on timeout return an error "control request timed out" (logged by the caller as today).

Tests:

- `limit::tests::refuses_beyond_the_limit_and_frees_on_drop` — limit 2: two permits succeed, the third is `None`; dropping one lets the next succeed.
- `control::tests::a_silent_client_is_dropped` — connect to the socket, send nothing, keep the stream open; within 6 s the server closes it (a read returns 0 bytes). Use `tokio::time::pause()` if the server's timeout runs on the test runtime.

---

### R7

**Rename the `config` crate.** (§23)

The crate shares its name with the `config` dependency, which breaks rustdoc's doctests (`doctest = false` is the workaround).

Steps:

1. `crates/config/Cargo.toml`: `name = "orchester-config"`; remove the `[lib]` `doctest = false` and its comment. Keep the directory `crates/config`.
2. Every dependent `Cargo.toml`: `orchester-config = { path = "../config" }` instead of `config = { path = … }`.
3. Every `use config::…` / `config::AppConfig` that means our crate becomes `orchester_config::…`. The `config` dependency inside `crates/config` keeps its name.
4. Do not edit `orchester.md`; its crate table in §26 names crates by directory, which does not change.

Done when the package is named `orchester-config`, `crates/config/Cargo.toml` has no `doctest` line, and `cargo test --workspace --doc` and `just check` pass (see `done_when`).

---

### S1

**Spike: can ssh-agent sign a Biscuit root block?** (§7, before D4)

Questions to answer in `docs/findings/S1.md`:

1. Which `biscuit-auth` API builds a token whose root block is signed by an external signer (a callback, `KeyPair` trait, or signing the serialized block yourself)? Name the version and functions.
2. What exact bytes does Biscuit sign for the root block, and does ssh-agent's Ed25519 `SIGN_REQUEST` return a plain 64-byte Ed25519 signature over exactly those bytes (no prefix or hashing)?
3. Does a token signed that way verify with `Biscuit::from(bytes, root_public_key)` where the root public key is taken from the SSH public key?
4. Does it work with `sk-ssh-ed25519` keys? (Expected: no, FIDO keys sign a different message. Say so if confirmed.)

`done_when` only checks that the findings file exists; the design pass for D4 reads it. Answer every question; write "unknown" with what you tried rather than guess.

Proof: a test in a scratch crate (not in the workspace members; e.g. `spikes/s1/`) that starts `ssh-agent` with a generated Ed25519 key, builds a token through the agent and verifies it. Paste the commands and output into the findings file. If the answer to 2 or 3 is no, say what the fallback (§7) would need.

---

### S2

**Spike: can iroh-docs refuse remote entries during sync?** (before R4)

Questions to answer in `docs/findings/S2.md`, for the `iroh-docs` version in `Cargo.lock`:

1. Is there a hook to validate or reject an entry before it is inserted from a remote peer (author, key, size)? Name it.
2. If not: can a node delete or prune entries written by other authors in its own replica without that deletion syncing back, and does the next sync re-insert them?
3. Is there a maximum entry or content size enforced by iroh-docs or iroh-blobs?
4. What does a sync with a peer that holds 100,000 junk entries cost in time and disk? Measure with two in-process nodes.

`done_when` only checks that the findings file exists; the design pass for R4 reads it. Answer every question; write "unknown" with what you tried rather than guess.

Proof: small tests in a scratch crate (`spikes/s2/`), commands and output in the findings file. Recommend one approach for R4.

---

## D3 — Cluster state: signed operations, the fold, deploy

§7 (signed operations), §8 (state model). Shared design and
the `state` crate layout are in Part III. Depends on Q3 (answered: a
separate state document with a retention policy), Q4, Q5, Q19.

After D3, `orchester deploy <dir>` signs the desired state with the root key,
every node folds the same set of operations into the same snapshot, and
`orchester deployments` lists it. Nothing runs containers yet (D8).

Only the root key can sign operations in D3; delegated keys come in D4.

---

### D3.1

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
5. Delete the stubs `crates/types/src/operation.rs` and `crates/types/src/cluster.rs` (the unused `types::ClusterState` trait, which would share its name with `daemon::cluster_state::ClusterState` from D3.3) and their `mod`/`pub use` in `crates/types/src/lib.rs` (nothing uses them).

Tests (write first):

- `hlc::tests::next_is_after_the_last_clock_even_if_the_wall_clock_went_back` — `next(5, Some({10, 3}))` is `{10, 4}`; `next(11, Some({10, 3}))` is `{11, 0}`; clocks order by wall then logical.
- `operation::tests::a_signed_operation_verifies_and_names_its_signer` — sign a `Deploy` with a random Ed25519 `ssh_key::PrivateKey`; `verify` returns that public key and the same operation.
- `operation::tests::a_tampered_field_fails_verification` — changing `payload`, `token` or `clock` after signing each makes `verify` fail.
- `operation::tests::a_signature_in_another_namespace_fails` — an `sshsig` over the same `signed_bytes` in namespace `orchester-join` does not verify.
- `operation::tests::the_hash_is_the_hex_key_and_changes_with_the_signature` — `OpHash` round-trips through `Display`/`FromStr`; two signatures of the same operation at different clocks have different hashes.
- `compose` `tests/compose.rs` `command_and_power_are_read_from_rhai` — a container with `command: ["sh", "-c", "echo hi"]` and `power: AwakeWhen::Busy(#{ busy_check: ["true"] })` evaluates to those values.

---

### D3.2

**The deterministic fold.** (§7 points 2–4)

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
     Objects are versioned by a per-object sequence number (`seq`, see "Retention" in Part III): the signer sets it to the current `seq` + 1 (the first operation on an object has `seq` 1). The fold keeps, per object, the current `seq` and the hash of the operation that set it; a deleted object keeps its `seq` (a tombstone), so a deploy after an undeploy continues the count.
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

### D3.3

**The daemon folds the operations in the state document.**

Steps:

1. `crates/daemon/Cargo.toml`: depend on `state = { path = "../state" }`; dev-dependency `state` with feature `test-util`.
2. Move the private `TestNode`/`test_node` helpers from `node_registry::tests` into a new `#[cfg(test)] pub(crate) mod test_support;` (`crates/daemon/src/test_support.rs`) so other modules' tests can build in-process nodes. `node_registry` tests use it from there; no test changes otherwise.
3. **The state document** (Q3): a second iroh-docs document holding only `ops/` entries. The founder creates it on its first daemon start (when the registry has no valid `state-doc` entry yet) and writes its write ticket into the registry under the key `state-doc`, as its own author. That entry counts only if its author is the founder (`ClusterId::is_founder`), so no other member can point the cluster at another document; every member already holds the registry's write capability, so sharing the state ticket there grants nothing new. Every node opens the document from that entry (import the namespace once, then remember its id in `redb` as `state_id`, a new `StoredValue` in `crates/db/src/registry.rs` beside `registry_id`) and syncs it with the same peers as the registry. The join protocol does not change. A node that finds no valid `state-doc` entry yet (a member that joined before the founder wrote it) starts `ClusterState` with an empty snapshot, watches the registry's live events for the entry, and opens the document as soon as it arrives; requests that need the state answer from the empty snapshot until then. (A cluster whose founder never runs a D3 daemon gets no state document; that is not supported in the prototype.) `NodeRegistry` gets `pub(crate)` accessors `blobs()`, `root_key()` and `fn state_ticket(&self) -> Option<DocTicket>`.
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

### D3.4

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

### D3.5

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

### D3.6

**`orchester undeploy` and `orchester redeploy`.**

Steps:

1. `crates/orchester/src/undeploy.rs` and `redeploy.rs`: like `deploy`, with `TargetArgs` and `RootKeyArgs`; the argument is the root space name. Build `Undeploy`/`Redeploy { root, seq }` through `ops::submit`; if the deployment is not live, fail with "No deployment named {name}" without signing.
2. Output: `Undeployed my-app`, `Redeployed my-app (restart 1)` (restart count from `deployments` after it applied, or from the status — choose and rule).

Tests (write first):

- e2e (`crates/e2e/tests/deploy.rs`): `undeploy_removes_the_deployment_everywhere` — deploy, undeploy, both nodes list nothing.
- e2e `redeploy_counts_a_restart` — deploy, redeploy: `deployments` shows `RESTARTS` 1.
- e2e `undeploy_of_an_unknown_name_fails` — error contains "No deployment named".

---

### D3.7

**Retention: the state document stays small.** (Q3, rules in Part III "Retention")

Steps:

1. `crates/state/src/retention.rs`: pure `pub fn retained(ops: &BTreeMap<OpHash, SignedOperation>, authority: &Authority) -> BTreeSet<OpHash>` implementing the rules in Part III "Retention". It looks only at the operation set and the authority, never at a snapshot, so there is no circle between fold and retention:
   - An operation that passes the one-operation checks of D3.2 (hash, signature, authorization, `validate`) is a *candidate*. Per object (`object_of`), keep the candidates whose `seq` is among the 5 highest distinct `seq` values of that object, plus the object's *anchor* (`fn anchor_of`, an exhaustive `match` like `object_of`: for a deployment, its `Deploy` with the highest `seq` unless an `Undeploy` has a higher one; `None` for every other object until a phase says otherwise), plus the operations that later phases list as always kept (`RegisterKey`, `RevokeKey`, …). Of the kept candidates, the losers of a `seq` (same `seq`, not the first) are dropped once their clock is more than 30 days before the newest clock of a candidate ("cluster time"; invalid operations never move it).
   - Every other operation (not a candidate, or below the window) is kept only while its clock is at most 30 days before cluster time (the newest clock of a candidate), so its outcome can still be reported, and dropped after that.
   - `retained(retained set)` equals the retained set (idempotent), so pruning never changes the result.
   `fold` first computes `retained` and folds only that set (so every node folds the same set whether or not it already deleted the entries). An operation that is not retained gets no `Applied`: it is `Conflict { current }` if it is a candidate below its object's window (an old version, or a replayed one), otherwise its D3.2 outcome. `Snapshot` reports `pruned: usize`.
2. `ClusterState`: after each fold, delete this node's own entries (`doc.del(author, key)`) for operations that are no longer retained. Entries other members wrote are deleted by those members running the same rule; entries of removed nodes stay on disk but never count.
3. Log once per run how many operations were pruned.

Tests (write first):

- `retention::tests::keeps_the_last_five_versions_of_an_object`.
- `retention::tests::keeps_tombstones_and_root_statements`.
- `retention::tests::drops_conflicts_and_invalid_operations_after_thirty_days_of_cluster_time` — also: an invalid operation with a clock a year ahead does not move cluster time, so a conflict from yesterday is kept.
- `fold::tests::pruning_does_not_change_the_snapshot` — fold of all operations and fold of only the retained ones give the same deployments.
- `fold::tests::a_replayed_pruned_operation_cannot_roll_back` — after pruning `seq` 1–3 of an object at `seq` 8, re-adding the `seq` 2 operation is a `Conflict` and the deployment stays at `seq` 8.
- `retention::tests::keeps_the_deploy_that_a_live_deployment_runs` — a deploy (`seq` 1) followed by seven redeploys: the deploy is retained with the last five redeploys, and the fold of the retained set has the deploy's containers and `restarts == 7`.
- `retention::tests::retention_is_idempotent`.
- `cluster_state::tests::a_node_deletes_its_own_pruned_entries`.

---

## D4 — Delegated keys, revocation, root key rotation

§6 (rotation), §7 (trust chain, Biscuit, capabilities).
Depends on D3, spike S1 (`docs/findings/S1.md`), Q6, Q7, Q19.

After D4, the root key can delegate scoped rights to other SSH keys with
Biscuit tokens, revoke them, and be replaced by a new root key without
anyone rejoining.

### Shared rules for this phase

- **Biscuit root key.** The Biscuit root public key is the root SSH key's Ed25519 public key (`biscuit_auth::PublicKey::from_bytes(key_data.ed25519().0, Algorithm::Ed25519)`, exact call per the S1 findings). Root keys of type `sk-ssh-ed25519` cannot sign Biscuit root blocks (S1 question 4); `keys add` refuses them with "A FIDO root key cannot sign delegation tokens" unless S1 found otherwise.
- **Root block of a delegation token** (minted only by the root key):
  ```datalog
  holder("<public key in OpenSSH format>");
  right("deploy"); right("pin");            // one fact per granted right
  space_prefix("my-app");                  // one fact per granted prefix
  check if time($t), $t <= <expiry as RFC 3339 date>;   // only with --expires
  ```
- **Authorizer**, run once **per touched space** (an operation that touches no space runs it once without a `space` fact):
  ```datalog
  operation("<right the operation needs>");
  signer("<signer in OpenSSH format>");
  space("<space path>");                   // omitted for space-less operations
  time(<operation clock as date>);         // the op's clock, never the node's wall clock: validity is deterministic
  needs("host-access");                    // only if the operation needs host access
  check if signer($k), holder($k);
  check if operation($r), right($r);
  check all needs($r), right($r);
  check if space($s), space_prefix($p), $s == $p || $s.starts_with($p + "/");   // only when a space fact exists
  allow if true;
  ```
  Attenuation blocks added offline by the holder (`check if space($s), $s.starts_with("my-app/api")`) work unchanged, because each run sees one space.
- **Rights by operation** (Q7, answered: everything is delegable except root rotation and key management): `Deploy`/`Undeploy`/`Redeploy` → `deploy`; `SetPin`/`ClearPin` → `pin`; `SetSecret`/`DeleteSecret`/`SetSecretsKey` → `secrets`; `SetNodeState` and wake/sleep → `nodes`; join tokens → `join`; node removals → `remove-node`; `ApplyClusterConfig` → `cluster-config`; `Upgrade` → `upgrade`; host ports and proxy backends → `host-access` (in addition). Root key only: `RegisterKey`, `RevokeKey`, root rotation (Biscuit cannot hand a token to a new holder, so only the root key mints tokens).
- **Cluster-wide scope.** Operations that touch no space (node state, join, removal, cluster config, upgrade, the secrets key, cluster-wide secrets) need a token granted for the whole cluster: `keys add --space '*'` writes the fact `all_spaces(true)` instead of `space_prefix` facts, and the authorizer adds `check if all_spaces(true)` when the operation touches no space. A `space_prefix` check passes for such a token too (`check if space($s), space_prefix($p), … or all_spaces(true)`).
- **Host access** (§7): a `Deploy` needs `host-access` if any container has a port with `host: Some(_)` or `expose: true`, or a `backend`. Put this in `state::auth::needs_host_access(&Operation) -> bool`; later phases extend it (host paths in D16).

---

### D4.1

**Ops signed by delegated keys are authorized with Biscuit.**

Steps:

1. `cargo add -p state biscuit-auth` (the version S1 used).
2. `crates/state/src/auth.rs`: replace the D3 body of `authorize`: root key with empty token → allowed. Otherwise parse `token` with `Biscuit::from(token, root_biscuit_key)` (fails: "the delegation token is not signed by the root key"), map the operation to its right and touched spaces (`fn touched_spaces(&Operation) -> Vec<SpacePath>`: for `Deploy` the root and every distinct container space, because a deploy replaces the whole root; for `Undeploy`/`Redeploy` the root), and run the authorizer above for each space. Any failure: `Err("the delegation token does not allow this: <first failed check>")`.
3. Add `needs_host_access`.
4. Use `biscuit-auth`'s default `AuthorizerLimits` (do not shrink them; a 1 ms time limit makes tests flaky), and never use the node's time in `authorize`: the only `time` fact is the operation's clock.
5. Expiry at the door (§7): add `pub fn token_expired_at(operation: &SignedOperation, root: &Authority, now_ms: u64) -> bool` in `auth.rs` (runs the token's checks with `time(now)` instead of the operation clock and reports only whether an expiry check fails). The daemon's `submit_operation` (D3.4) refuses an operation for which it returns true with "The delegation token has expired" before writing anything. The fold does not call it.

Tests (write first, `auth::tests`; mint tokens in the test with a `biscuit_auth::KeyPair` built from the test root key's Ed25519 private bytes):

- `a_delegated_key_may_deploy_within_its_space` — token for key K, `right("deploy")`, `space_prefix("my-app")`; a `Deploy` of `my-app` (containers in `my-app` and `my-app/api`) signed by K is allowed.
- `a_prefix_does_not_match_a_longer_segment` — prefix `my-app`, deploy of `my-app2`: refused.
- `an_attenuated_token_is_narrower` — the holder appends `check if space($s), $s.starts_with("my-app/api")` to a token for `my-app`; a deploy of root `my-app` is refused, because a deploy replaces the whole root and so always touches the root space.
- `host_ports_need_the_host_access_right` — same token, a container with `host: Some(80)`: refused; with `right("host-access")` in the root block: allowed.
- `expiry_is_judged_by_the_operation_clock` — token expires at T; operation clocks T−1 s (allowed) and T+1 s (refused), whatever the test's wall clock.
- `an_operation_signed_by_another_key_than_the_holder_is_refused`.
- `a_token_from_another_root_key_is_refused`.
- `fold::tests::a_delegated_deploy_is_applied_and_a_foreign_one_is_invalid` — the fold applies the first and marks the second `Invalid`.
- `auth::tests::a_backdated_operation_with_an_expired_token_is_refused_at_the_door` — token expires at T, operation clock T−1 s, `now_ms` T+1 s: `token_expired_at` is true; with `now_ms` T−2 s it is false.

---

### D4.2

**`orchester keys add` mints a token and records the key.**

Steps:

1. `state::Operation` appends `RegisterKey { name: String, key: String /* OpenSSH public key */, rights: Vec<String>, spaces: Vec<SpacePath>, expires_at: Option<u64>, revocation_id: Vec<u8> /* root block */, seq: u64 }`. Root key only. `types::ObjectKey` appends `Key(String)`. The fold keeps `Snapshot::keys: BTreeMap<String, KeyInfo>` (append the field; `KeyInfo { version, key, rights, spaces, expires_at, revocation_id, revoked: bool }`). Key names are 1–63 characters `a-z0-9-` (reuse `is_valid_segment`). The object is `Key(name)`: registering a name again is the next version of that object (`seq` = current + 1, newest wins); a `RegisterKey` with a used `seq` is a `Conflict` like any other.
2. `crates/orchester/src/keys.rs` `Add`: `name`, `--pubkey <file>` (default: the agent's single key that is not the root key; refuse ambiguity with "Pass --pubkey: the agent holds several keys"), `--allow <right,…>` (required; values from Q7, `host-access` allowed), `--space <prefix>` (repeatable, required), `--expires <humantime>` (optional), `--out <file>` (default `./<name>.biscuit`, mode 0600), plus `TargetArgs` and `RootKeyArgs`. Build the root block, sign it through the SSH agent exactly as `docs/findings/S1.md` shows, write the token (base64url) to `--out`, then submit `RegisterKey` with `ops::submit`. Output: `Added key {name}; its token is in {path}`.
3. Fix the help text of `--pubkey` ("[default: the key in the SSH agent that is not the root key]").
4. `orchester deploy` and friends take `--token <file>` (in `RootKeyArgs`, renamed in help to "Signing key") — when given, they sign with the delegated key (`--pubkey` picks it from the agent) and attach the token. Put this in `root_key::sign_operation`.

Tests (write first):

- `keys::tests::the_root_block_grants_what_the_flags_say` — the Datalog source built by `fn root_block(key, rights, spaces, expires)` contains exactly the facts and the check above.
- `fold::tests::register_key_needs_the_root_key` — `RegisterKey` signed by a delegated key is `Invalid`.
- e2e `crates/e2e/tests/keys.rs`: `a_delegated_key_deploys_within_its_space_only` — admin adds a second key to the agent (`add_other_key` pattern), `keys add ci --pubkey … --allow deploy --space my-app`, deploys `my-app` with `--pubkey <ci.pub> --token ci.biscuit` (succeeds), deploys `other` with the same token (fails with "does not allow").

---

### D4.3

**`orchester keys list`.**

Steps:

1. Append `ControlRequest::Keys` and `ControlResponse::Keys { keys: Vec<types::KeyEntry> }` (`KeyEntry { name, key, rights, spaces, expires_at, revoked }` in `types::state`).
2. `keys list [--via|--local]`: table `NAME  RIGHTS  SPACES  EXPIRES  REVOKED`, sorted by name.

Tests (write first):

- `keys::tests::render_lists_keys_sorted_by_name`.
- e2e `keys_list_shows_an_added_key` (in `keys.rs`).

---

### D4.4

**`orchester keys revoke` with a keep list.** (Q6)

Steps:

1. Append `Operation::RevokeKey { name: String, revocation_ids: Vec<Vec<u8>>, keep: BTreeSet<OpHash>, seq: u64 }` (root key only; `seq` is the key's current sequence + 1).
2. `state::fold`: before the main pass, collect the revocation ids of every validly signed, root-key `RevokeKey` (a pre-pass that only checks signature and signer, so the order of operations does not matter). In the main pass, an operation whose token contains a revoked revocation id is `Invalid("signed with a revoked key")` unless its hash is in the `keep` of the revocation that revoked it. `KeyInfo::revoked` becomes true. `retention::retained` (D3.7) runs the same pre-pass and does not count such an operation as a candidate, so a revoked key can never push valid versions out of an object's window.
3. `keys revoke <name>`: read the snapshot's operations signed with that key's token that are currently `Applied` (new `ControlRequest::KeptOperations { name }` → `ControlResponse::KeptOperations { hashes: Vec<[u8; 32]> }`, appended), sign `RevokeKey` with them as `keep`, submit. Output `Revoked key {name}; {n} operation(s) it signed stay valid`.

Tests (write first, `fold::tests`):

- `a_revoked_key_cannot_sign_new_operations` — deploy by key K, revoke K (keep = that deploy), a later deploy by K: `Invalid("signed with a revoked key")`; the first deploy is still `Applied`.
- `a_backdated_operation_of_a_revoked_key_is_invalid` — after the revocation, K signs an operation with a clock before the revocation: `Invalid`.
- `revocation_does_not_depend_on_order` — the same set folded with the revocation's clock before and after K's operations gives the same snapshot.
- `retention::tests::a_revoked_key_cannot_push_versions_out_of_the_window` — root deploys `my-app` at `seq` 1–3, K (revoked, empty keep) signs deploys at `seq` 100–104: `retained` keeps the root's three deploys, and the fold still runs `seq` 3.
- e2e `a_revoked_key_can_no_longer_deploy` (in `keys.rs`).

---

### D4.5

**Root rotation statements and the current root key.** (§6, Q6)

Steps:

1. New `crates/daemon/src/rotation.rs`:
   ```rust
   pub struct RootRotationClaims { pub cluster_id: ClusterId, pub sequence: u64, pub new_key: String /* OpenSSH */, pub members: Vec<[u8; 32]>, pub keep: Vec<[u8; 32]> }
   impl Claims for RootRotationClaims { const NAMESPACE: &'static str = "orchester-root-rotation"; }
   pub struct RootRotation { pub by_old: Signed<RootRotationClaims>, pub by_new: Signed<RootRotationClaims> }   // same claims, two signatures
   ```
   `RootRotation::verify(&self, current: &PublicKey, cluster_id) -> anyhow::Result<RootRotationClaims>`: `by_old` verifies with `current`, `by_new` verifies with `claims.new_key`, both carry identical claim bytes, the cluster id matches.
2. Pure `pub fn current_root(original: &PublicKey, cluster_id, rotations: &[RootRotation]) -> RootChain` where `RootChain { current: PublicKey, retired: Vec<(PublicKey, BTreeSet<OpHash>, Vec<[u8; 32]> /* members */)> }`: starting from `original`, repeatedly take the valid rotation from the current key with the highest `sequence` greater than the last one used; stop when none is left. Invalid rotations are skipped (logged by the caller).
3. Registry key `root-rotations/<sequence>` (any member writes; validity by signature). `NodeRegistry::rotations() -> Vec<RootRotation>` and `NodeRegistry::add_rotation(&RootRotation)`.

Tests (write first, `rotation::tests`):

- `a_rotation_signed_by_both_keys_moves_the_root` — original → K2: `current == K2`, `retired` holds the original with its keep list.
- `a_rotation_without_the_new_keys_signature_is_ignored`.
- `a_rotation_from_a_retired_key_is_ignored` — original → K2, then a rotation signed by the original to K3: current stays K2.
- `two_rotations_chain` — original → K2 → K3.

---

### D4.6

**Nodes follow the current root key.**

Steps:

1. `NodeRegistry` stops holding a fixed `root_key`: it computes the `RootChain` from the key in `redb` and the stored rotations, and caches it (`Arc<RwLock<RootChain>>`), refreshed when a `root-rotations/` entry arrives (same live-event pattern as removals).
2. Membership after a rotation: a node is a member if it is the founder and not removed, **or** is listed in the newest rotation's `members`, **or** holds a join token signed by the current key. Join tokens signed by a retired key no longer count. Removals count if signed by the current key or any retired key (a removal is forever).
3. `admit` accepts only tokens from the current key. `RemovalNotices` verifies with the current key or a retired one.
4. `ClusterState` folds with `Authority { root_key: current, retired: Vec<(PublicKey, BTreeSet<OpHash>)> }` (extend `Authority`): an operation signed by a retired key, or with a Biscuit token rooted in a retired key, is `Invalid("signed with a retired root key")` unless its hash is in that key's keep list. `retention::retained` treats such an operation as no candidate, like a revoked one (D4.4).
5. `redb` keeps the original root key (no layout change).

Tests (write first):

- `node_registry::tests::after_a_rotation_listed_nodes_stay_members_and_old_tokens_do_not_count` — founder, member M (old-key token), stranger S with an old-key token issued but not listed: after a rotation listing founder and M, M is a member, S is not.
- `node_registry::tests::admit_refuses_a_token_of_the_retired_key`.
- `fold::tests::operations_of_a_retired_root_key_count_only_if_kept`.
- `rotate_root_key_keeps_the_cluster_running` in a new `crates/testkit/tests/rotation.rs` — 2-node `TestCluster`, a deploy, rotate (sign both halves with test keys, store through the registry), the deploy stays applied, a new deploy signed by the old key is `Invalid`, one signed by the new key is `Applied`. (Needs a control request to store a rotation: append `ControlRequest::RotateRoot { rotation: Vec<u8> }` / `ControlResponse::RootRotated { sequence: u64 }`.)

---

### D4.7

**`orchester root-key rotate`.**

Steps:

1. New `crates/orchester/src/root_key_cmd.rs` (`orchester root-key rotate --new-pubkey <file>` with `TargetArgs` and `RootKeyArgs`). Both keys must be in the agent. Read the members (`nodes`), the operations to keep (append `ControlRequest::RootSignedOperations` → `ControlResponse::KeptOperations`, reusing the D4.4 response), the next sequence (append `ControlRequest::RootSequence` → `ControlResponse::RootSequence { last: u64 }`), build the claims, sign them with the old key and the new key, and send them (`--local` via the control socket; over SSH via hidden `orchester root-key store --local --rotation-file -`).
2. Output: `The root key is now {fingerprint}. Reissue delegation tokens with keys add.` The cluster file records no root key, so nothing else changes on the admin's machine.

Tests (write first):

- e2e `crates/e2e/tests/rotation.rs`: `after_root_rotation_only_the_new_key_signs` — 2 nodes; rotate to a second key; `node remove` signed by the old key fails with "not signed by the cluster's root key", a deploy with the new key (`--pubkey new.pub`) succeeds, and `nodes` still lists both nodes.

---

### D4.8

**Delegated join tokens and node removals.** (Q7)

Join tokens and removals are root-signed `Signed<C>` statements in the
registry. With the `join` and `remove-node` rights a delegated key signs
them too.

Steps:

1. `crates/daemon/src/signed.rs`: `pub struct Endorsed<C> { pub statement: Signed<C> /* sshsig by the delegated key, same namespace */, pub token: Vec<u8> }` and `pub enum Statement<C> { Root(Signed<C>), Endorsed(Endorsed<C>) }` with `verify(&self, roots: &[PublicKey], right: &str, revoked: &BTreeSet<Vec<u8>>) -> anyhow::Result<C>`: a `Root` statement verifies with one of `roots` (as today with the one root key); an `Endorsed` one checks the `sshsig` with the key inside it, then the Biscuit token (rooted in one of `roots`, none of its revocation ids in `revoked`, holder = signer, `right(<right>)`, `all_spaces(true)`; the token's `time` fact is the claims' own time field: `expires_at` for join tokens and sleep requests, the removal's new `signed_at` field — add `RemovalClaimsV2 { cluster_id, node_id, signed_at }` for endorsed removals only, so stored root removals keep their layout). Callers pick `roots` and `revoked` by what the statement does:
   - **Removals** (`removed-nodes/`, `removed-nodes-endorsed/`, `RemovalNotices`): `roots` = every key of the `RootChain` (current and retired), `revoked` empty. A removal only takes rights away, so it stays valid after its signer is revoked or the root key is rotated (a removal is forever, D4.6). Otherwise revoking a key would bring back every node it removed.
   - **Recorded memberships** (`members/`, `members-endorsed/`, read by `find_valid` and `is_recorded_member`): `roots` = the current root key, `revoked` empty. A node admitted with a delegated token stays a member when that key is revoked later, like the keep list of D4.4 for operations; the admin removes it with `node remove` if needed. So membership never needs the state document, and the first sync (R3) can check a peer before the state document is open.
   - **New actions** (`JoinProtocol::admit` of an endorsed token; `node sleep`, D14.5): `roots` = the current root key, `revoked` = the revocation ids of the node's current snapshot (D4.4), so a revoked key can no longer admit nodes or put them to sleep.
2. Endorsed statements get their own registry key prefixes, so a value is never decoded as two things: `members-endorsed/<node id>` and `removed-nodes-endorsed/<node id>` hold postcard `Endorsed<C>`; `members/` and `removed-nodes/` keep holding only root-signed `Signed<C>`, exactly as today. (Postcard cannot tell the two apart by content: an `Endorsed<C>` starts with a `Signed<C>` and `postcard::from_bytes` ignores trailing bytes.) The same author rules apply as for the plain prefixes. `find_valid` and the removal readers read both prefixes and accept a valid statement from either. `JoinProtocol` accepts an endorsed token and stores it under `members-endorsed/`. (R4, when its design pass happens, treats the two new prefixes like `members/` and `removed-nodes/`.)
3. CLI: `token generate`, `join` and `node remove` take `--pubkey`/`--token` (D4.2) to sign as a delegated key.

Tests (write first):

- `signed::tests::an_endorsed_statement_verifies_with_its_token`.
- `signed::tests::an_endorsed_statement_without_the_right_is_refused`.
- `node_registry::tests::an_endorsed_value_under_the_plain_prefix_is_ignored` — an `Endorsed<JoinClaims>` written under `members/<id>` does not make the node a member (it is read only as `Signed<C>` there, and fails).
- `node_registry::tests::a_node_admitted_with_a_delegated_token_is_a_member`.
- `node_registry::tests::an_endorsed_removal_survives_the_revocation_of_its_key` — node X joined with a root-signed token, key K (with `remove-node`) removes X, then K is revoked: X is still not a member.
- `node_registry::tests::admit_refuses_an_endorsed_token_of_a_revoked_key`.
- e2e `crates/e2e/tests/keys.rs` `a_delegated_key_joins_and_removes_a_node` — `keys add ops --allow join,remove-node --space '*'`; `join node2 --pubkey ops.pub --token ops.biscuit` and later `node remove <node2> --pubkey … --token …` both work.

---

## D0 — Management without SSH

§5 ("Without SSH"). Depends on D3, D4.1, Q8, Q19.

After D0 a CI runner holding a delegated key file (and its token) and the
cluster file can deploy over iroh without SSH access to any node.

---

### D0.1

**Sessions and the `orchester/client/0` protocol on the node.**

Steps:

1. New `crates/daemon/src/client.rs`:
   ```rust
   pub const ALPN: &[u8] = b"orchester/client/0";
   pub const MAX_SESSION: Duration = Duration::from_secs(60 * 60);
   pub struct SessionClaims { pub cluster_id: ClusterId, pub client_id: [u8; 32], pub expires_at: u64 }
   pub struct Session { pub claims: Vec<u8> /* postcard SessionClaims */, pub token: Vec<u8>, pub signature: String /* PEM sshsig, namespace "orchester-session" */ }
   ```
   `Session::verify(&self, chain: &RootChain, revoked: &BTreeSet<Vec<u8>>, cluster_id, remote: iroh::PublicKey, now: u64) -> anyhow::Result<ssh_key::PublicKey>`: the `sshsig` verifies with the key inside it; that key is the current root key, or the token (Biscuit, rooted in the current root key) names it as `holder` and is not revoked; `cluster_id` matches; `client_id == remote`; `now <= expires_at <= now + MAX_SESSION + 5 min skew`. Errors: "The session is not signed by the root key or a delegated key", "The session is for another cluster", "The session is for another client", "The session has expired", "The session is valid for longer than an hour".
2. Refactor `control.rs`: extract `pub(crate) async fn respond(request: ControlRequest, info: &NodeInfo, cluster: &impl Cluster) -> ControlResponse` from `serve`; `serve` reads, calls `respond`, writes.
3. `ClientProtocol` (`ProtocolHandler`): accept the connection, read the first bi stream (max 64 KiB, 10 s timeout) as a postcard `Session`, verify it (on failure write `ControlResponse::Error { message }` and close with code 3 `b"bad session"`). Then serve each further bi stream as one `ControlRequest` (max 1 MiB) and one `ControlResponse` via `respond`, until the session expires or the client closes. Before `respond`, check the request against `access` (table "Control requests over iroh" in Part III; add `fn access` with an arm for every variant that exists when this task runs) and answer the table's `Error` instead when the session does not allow it. For `Right` checks, factor the D4.1 authorizer into `state::auth::token_allows(token: &[u8], root: &PublicKey, signer: &PublicKey, right: &str, space: Option<&SpacePath>, time: Hlc) -> Result<(), String>` and call it from both places. Guard with a `ConnectionLimit` of 32 (from R6; if R6 is not done, this task depends on it).
4. `lib.rs`: add `client::ALPN` to the gate's open ALPNs and to the router.

Tests (write first):

- `client::tests::a_session_of_the_root_key_verifies`.
- `client::tests::a_session_of_a_delegated_key_verifies_with_its_token`.
- `client::tests::a_session_for_another_client_id_is_refused`.
- `client::tests::an_expired_or_too_long_session_is_refused`.
- `client::tests::access_follows_the_table` — `access` of `Deployments` and of `SubmitOperation` is `AnySession`; a delegated session whose token lacks a right is refused with the "needs the right" error by a `Right` check (test the check function directly with a made-up `Access::Right { right: "deploy", space: Some(my-app) }`, because no request needs a right yet when D0.1 runs).
- `client::tests::a_stranger_without_a_session_gets_nothing` — in-process node; a client connects on the ALPN and sends a garbage first stream; the connection closes and no request is answered.

---

### D0.2

**The CLI talks to nodes over iroh with `--iroh`.**

Steps:

1. `TargetArgs` (`crates/orchester/src/remote.rs`) gains `#[arg(long, conflicts_with_all = ["local", "via"])] iroh: bool` — "Reach the nodes in the cluster file over iroh instead of SSH".
2. New `crates/orchester/src/iroh_client.rs`: `IrohClient::connect(config, known: &KnownNode, session_signer) -> anyhow::Result<Self>` binds an ephemeral endpoint (`daemon::endpoint_builder(config)`, a fresh `SecretKey`, port 0), dials `node_id` at `host:iroh_port`, opens the first stream with a session signed for the endpoint's id (expiry 10 min); `request(&self, ControlRequest) -> anyhow::Result<ControlResponse>` opens one bi stream per request.
3. A trait `NodeApi` in `crates/orchester/src/node_api.rs` with the typed calls the commands need (`nodes`, `submit_operation`, `operation_status`, `object_version`, `deployments`, `remove_node`, later more), implemented for the control socket (`--local`) and for `IrohClient`. `ops::submit` and the `nodes`/`deployments`/`node remove` commands use `NodeApi` when `--local` or `--iroh` is set and keep the SSH path otherwise. Over iroh, commands render the tables themselves (the same `render` functions as `--local`).
4. `on_any_node` gets an iroh variant that tries each node of the cluster file in turn.

Tests (write first):

- `remote::tests::iroh_conflicts_with_local_and_via` (clap parsing).
- `client_over_iroh_lists_nodes` in a new `crates/testkit/tests/client.rs` — `TestCluster::start(2)`; an `IrohClient` with a root-signed session (signed with the test root key) gets `ControlResponse::Nodes` with 2 nodes. (Expose what the test needs from `orchester` by moving `IrohClient` into `daemon::client` as `pub async fn connect`/`request` if a binary crate cannot be imported by `testkit`; rule which.)

---

### D0.3

**Signing with a key file: `--identity`.**

Steps:

1. Global flag `--identity <FILE>` / `ORCHESTER_IDENTITY` in `ConfigArgs` (`crates/orchester/src/main.rs`) and `AppConfig::identity: Option<String>` (`crates/config`). Help: "Sign with this OpenSSH private key file instead of the SSH agent (for CI)".
2. `root_key.rs`: every signing path (`sign`, `sign_operation`, sessions) uses a `Signer` enum: `Agent { pubkey }` or `File(ssh_key::PrivateKey)`. A file with a passphrase fails with "The identity file is encrypted; CI keys must be unencrypted" (no prompt). Refuse files readable by group or others, like `Db::open` does for the data directory.
3. `--token <file>` (D4.2) works with `--identity`.

Tests (write first):

- `root_key::tests::signs_with_an_identity_file` — a temp key file; the signature verifies with its public key.
- `root_key::tests::refuses_an_identity_file_others_can_read`.
- e2e `crates/e2e/tests/client.rs`: `a_ci_client_deploys_over_iroh_with_a_key_file` — admin creates a delegated key file and token (`keys add`), copies the cluster file, the key and the token into a directory, then runs `deploy /tmp/my-app --iroh --identity ci_key --token ci.biscuit` with `ORCHESTER_SSH=/bin/false` (no SSH possible) and `SSH_AUTH_SOCK` unset: succeeds; `deployments --via node1` lists it.

---

## D2 — Gossip topics and peer addresses

§8 (gossip topics). Depends on D3.3 (the `Node` handle), Q9.

After D2 every node is subscribed to the six topics of §8 with signed,
member-only messages, and can dial every member by node id even with
`--n0-services false`. The topics carry nothing yet except `orchester/ops`
announcements; D9, D8, D11 and D14 put their messages on them.

---

### D2.1

**Members are dialable by node id.**

Today a node dials others only with addresses passed explicitly (registry
sync). Gossip bootstraps by node id, so the endpoint must know members'
addresses itself.

Steps:

1. `crates/daemon/src/lib.rs`: build an `iroh::address_lookup::MemoryLookup`, add it to the endpoint builder with `.address_lookup(lookup.clone())` (in addition to the preset's lookups), and keep it in the `Node` handle.
2. New `crates/daemon/src/peers.rs`: `pub(crate) async fn refresh(lookup: &MemoryLookup, registry: &NodeRegistry, own_id)` adds an `EndpointInfo` with the reported direct addresses of every listed member except itself (`registry.list_nodes()`), replacing older info for that node (`set_endpoint_info`). `pub(crate) async fn keep_fresh(lookup, registry, own_id)` calls `refresh` at start and whenever a `nodes/` entry arrives (live events, same pattern as `removal_candidates`), and every 60 s.
3. Spawn `keep_fresh` in `run_until` after the first sync.

Tests (write first):

- `peers::tests::a_member_is_dialable_by_id_after_refresh` — two in-process nodes (`test_support`), relays and n0 off; node B is registered in A's registry with its address; after `refresh`, `endpoint_a.connect(EndpointAddr::new(b_id), ALPN)` (id only) succeeds.
- `peers::tests::a_removed_node_is_not_added` — a removed member's report is not added.

---

### D2.2

**The signed gossip envelope.** (Q9)

Steps:

1. New `crates/daemon/src/gossip/mod.rs` and `gossip/envelope.rs`:
   ```rust
   pub(crate) struct GossipEnvelope { pub sender: [u8; 32], pub sent_at_ms: u64, pub payload: Vec<u8>, pub signature: [u8; 64] }
   impl GossipEnvelope {
       pub(crate) fn seal(key: &SecretKey, topic: Topic, payload: Vec<u8>, now_ms: u64) -> Self;
       /// The sender, if the signature is valid for this topic and the message is fresh.
       pub(crate) fn open(&self, topic: Topic, now_ms: u64) -> anyhow::Result<PublicKey>;
   }
   ```
   The signature is the node key's Ed25519 signature (`SecretKey::sign`) over `blake3::derive_key("orchester gossip v0", postcard((topic.name(), sent_at_ms, &payload)))`. `open` fails with "bad signature", "too old" (`now_ms - sent_at_ms > 5 min`) or "from the future" (`sent_at_ms - now_ms > 1 min`). Encoded with postcard; at most 64 KiB.
2. `pub(crate) enum Topic { Health, Placement, Topology, Dns, Scheduler, Ops }` with `name()` (`"orchester/health"` …) and `id(cluster_id) -> TopicId` = `blake3::derive_key("orchester gossip topic v0", cluster_id ‖ name)`.

Tests (write first, `gossip::envelope::tests`):

- `a_sealed_message_opens_and_names_its_sender`.
- `a_message_for_another_topic_does_not_open`.
- `a_stale_or_future_message_does_not_open`.
- `topic_ids_differ_between_clusters`.

---

### D2.3

**Every node joins the six topics.**

Steps:

1. `crates/daemon/src/gossip/mod.rs`: `pub(crate) struct Topics { … }` with `pub(crate) async fn join(gossip: &Gossip, cluster_id, key: SecretKey, registry: NodeRegistry) -> anyhow::Result<Self>`, subscribing to every `Topic` with the listed members as bootstrap (`gossip.subscribe(topic.id(cluster_id), member_ids)`), and:
   - `pub(crate) async fn broadcast(&self, topic: Topic, payload: Vec<u8>) -> anyhow::Result<()>` — seals and broadcasts.
   - `pub(crate) fn subscribe(&self, topic: Topic) -> tokio::sync::broadcast::Receiver<(PublicKey, Arc<Vec<u8>>)>` — opened messages from members only (check `Members::is_member(sender)`), own messages excluded, invalid ones dropped with a `debug` log.
   - When new members appear (from `peers::keep_fresh`), call `join_peers` on each topic's sender so a late joiner is connected.
2. Add `Topics` to the `Node` handle; join after the first sync, before the control server starts.

Tests (write first, `gossip::tests`, two in-process nodes with gossip and a shared registry):

- `a_message_from_a_member_reaches_the_other_node` — A broadcasts on `Health`; B's subscriber gets `(a_id, payload)` within 10 s.
- `a_message_from_a_non_member_is_dropped` — a third endpoint, not a member, joins the topic directly (it knows the topic id) and broadcasts a validly sealed message; B never delivers it (wait 3 s).
- `a_message_on_one_topic_is_not_delivered_on_another`.

---

### D2.4

**Announcements on `orchester/ops`.**

iroh-docs syncs live already; announcements make a node that missed a live
update fetch it within seconds instead of at the next reconnect.

Steps:

1. Payload `enum OpsMessage { Announce { hash: [u8; 32] } }` (only grows at the end) in `gossip/messages.rs`.
2. `ClusterState::submit` broadcasts `Announce` after writing. A node that receives an announcement for a hash it does not have starts a sync with the sender (`doc.start_sync(vec![EndpointAddr::new(sender)])`), at most once per hash per minute.

Tests (write first):

- `cluster_state::tests::an_announced_operation_is_fetched_from_the_announcer` — two nodes whose docs are not syncing (no `start_sync` between them); A submits; B, which only gets the announcement, has the operation in its snapshot within 10 s.

---

### S4

**Spike: island gateways as iroh relays.**

Every island (until islands exist: nodes that share a subnet, see Q2) keeps
at least one member that is reachable from outside (§19 keeper, Felix
2026-12-20). That member can be the relay of the cluster, so no third-party
relay (n0) and no extra server is needed.

Questions to answer in `docs/findings/S4.md`:

1. Can a node run `iroh-relay`'s server (feature `server`) inside the daemon process next to its endpoint, on the same or a second port? Which version matches `iroh` 1.0.3?
2. How does an iroh client verify a relay's TLS certificate when the relay has no domain? Options to test: a self-signed certificate whose fingerprint the relay node publishes in its registry report and clients pin (custom `rustls` verifier through the endpoint builder's relay/TLS settings); the relay's iroh node key; plain HTTP plus iroh's own end-to-end encryption (relayed traffic is encrypted end to end anyway, but the relay connection itself must not be hijackable). Say which works with the public API.
3. With a `RelayMap` made only of member relays and `--n0-services false`: do two nodes behind different NATs (Docker networks with masquerading) establish a connection, hole-punch to a direct path when possible, and fall back to relayed traffic when not?
4. What does a relay cost on the gateway (CPU, memory) idle and for 10 MB/s relayed?
5. Can the relay refuse clients that are not cluster members (an access hook on the client's node id)?

Proof: scratch crate `spikes/s4/` and a Docker compose setup with two NATed networks and one public one; paste commands and output.

---

### D2.5

**Gateways relay for the cluster.** (After S4; steps follow its findings.)

Steps:

1. Every node has the relay built in; it switches it on only when it is reachable from outside: its reported addresses include a public one and another member confirmed it can connect to the relay port (or `relay = true` in its `config.toml` forces it). The relay serves cluster members only (access check per S4: the client's node id must be a member). Such a node runs the embedded relay and reports it in a new node report `relay/<id>` (`RelayReport { node_id, url, cert_fingerprint /* per S4 */ }`, author-checked).
2. Every node builds its `RelayMap` from the members' relay reports (all of them; iroh picks the closest) and updates it when they change; the certificate check follows S4.
3. With at least one member relay, `--n0-services` defaults to false; without any, the daemon logs once "No member can relay; nodes behind NAT can only reach members they have a direct path to. Set relay = true on a reachable node or pass --n0-services true." (The flag stays and wins when given.)

Tests (write first; names may be refined by the S4 findings in a supervised pass):

- `relay::tests::the_relay_map_lists_member_relays_only`.
- e2e `crates/e2e/tests/relay.rs` `two_nodes_behind_nat_connect_through_a_member_relay` — compose networks with NAT for node2 and node3, node1 public; node2 and node3 list each other and sync with `--n0-services false`.

---

## D9 — Failure detection and self-healing

§8 (failure detection), §13 (majority, self-healing).
Part 1 (D9.1–D9.3) comes before D8, part 2 (D9.4–D9.6) after it (Q1).
Depends on D2.3.

---

### D9.1

**Heartbeats and a liveness state machine.**

Steps:

1. Payload on `Topic::Health`, in `crates/daemon/src/gossip/messages.rs` (only grows at the end):
   ```rust
   pub(crate) enum HealthMessage {
       Heartbeat { sequence: u64, free_memory_mb: u64, free_cpu_millicores: u32, containers: u32 },
   }
   ```
   (Capacity rides along so D8 owners need no second topic.) Until D8.5 measures running replicas, a node sends `free_memory_mb` = `MemAvailable` from `/proc/meminfo`, `free_cpu_millicores` = number of CPUs × 1000 and `containers` = 0; put the reading in `health::capacity_now()` so D8.5 replaces it in one place.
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

### D9.2

**Majority.**

Steps:

1. `Tracker::sees_majority(&self, members: &[PublicKey]) -> bool` — the number of `Alive` members (self included) is greater than `members.len() / 2`. For a single-node cluster it is true; for two nodes both must be alive.
2. `Node::sees_majority()` helper using the registry's member list.

Tests (write first):

- `health::tests::majority_counts_self_and_needs_more_than_half` — 1 of 1 true; 1 of 2 false; 2 of 3 true; 2 of 4 false.

---

### D9.3

**`orchester nodes` shows names and liveness.**

Steps:

1. Node names (Q10): the daemon writes `names/<id>` (postcard `NodeName { node_id: [u8; 32], name: String }`, the machine's hostname from `/proc/sys/kernel/hostname`, trimmed, at most 63 bytes) at every start; `NodeRegistry::names() -> BTreeMap<PublicKey, String>` reads them with the author check of `list_nodes`.
2. Append `ControlRequest::NodeStatus` and `ControlResponse::NodeStatus { nodes: Vec<types::NodeStatusEntry> }` (`NodeStatusEntry { entry: NodeRegistryEntry, name: Option<String>, liveness: Liveness }`). Keep `Nodes` unchanged for old CLIs.
3. `orchester nodes` uses `NodeStatus` and renders `NODE ID  NAME  STATUS  ADDRESSES  CAPABILITIES` (`STATUS` is `alive`, `suspect` or `dead`; `NAME` `-` if none).

Tests (write first):

- `nodes::tests::render_shows_name_and_status` (update `render_lists_nodes_sorted_by_id` only by adding columns — it must keep passing as written or be extended, not weakened).
- e2e (`crates/e2e/tests/cluster.rs`) `nodes_shows_a_stopped_node_as_dead` — 3 nodes; stop node3's container (`docker compose stop`, through a new `Cluster::stop(n)` helper in `crates/e2e/src/lib.rs`); `nodes --via node1` eventually shows node3 `dead` and the others `alive`, and shows hostnames `node1`…`node3`.

---

### D9.4

**Owners reschedule replicas of dead nodes.** (After D8.)

D8.4's owner loop already moves replicas off `Dead` nodes (it treats them
like non-members), leaves `Suspect` nodes alone and writes nothing without a
majority; those behaviours are regression tests here (`keeps_passing`). What
is new: a sticky replica waits for its dead node instead of moving.

Steps:

1. In `crates/daemon/src/scheduler/owner.rs` (D8.4), a replica is moved only if its node is `Dead` (not merely `Suspect`), the owner sees a majority (D9.2), and the replica is not `sticky` (Q11). Sticky replicas wait for their node; the reason is reported in `ps` (`waiting for node <name>`).
2. When a dead node comes back, its reconciler (D8.5) stops replicas whose newest placement names another node (it reads the placements; fencing).

Tests (write first, `scheduler::owner::tests`):

- `a_sticky_replica_waits_for_its_node` — a sticky replica on a `Dead` node keeps its placement (D8.4 alone would move it).
- Regression tests (`keeps_passing`): `a_replica_on_a_suspect_node_stays` and `without_a_majority_the_owner_writes_nothing` (both written by D8.4), and `a_replica_on_a_dead_node_moves` (write it in this task: a non-sticky replica on a `Dead` node gets a new placement with a higher fencing token; it passes before the change too).

---

### D9.5

**Self-healing end to end.**

Tests (write first, e2e `crates/e2e/tests/healing.rs`; uses the real runtime from D7):

- `a_container_moves_when_its_node_stops` — 3 nodes, deploy one container, find its node with `ps`, stop that machine; within 60 s `ps` shows it running on another node.
- `a_returning_node_stops_its_moved_container` — continue: start the machine again; its daemon stops the old replica (`ps` shows exactly one running replica; the returning node's runtime lists it stopped).

Steps:

1. `crates/e2e/src/lib.rs`: `pub fn start_machine(&self, n: usize)` — `docker compose -p <project> start node<n>`, then wait (up to 60 s) until the machine's healthcheck passes and its daemon answers `orchester nodes --local` (the node entrypoint restarts the user service on boot, so no extra start command is needed). Pair it with `Cluster::stop(n)` from D9.3.
2. No daemon change is expected: D8.5 (reconciler), D9.2 (majority) and D9.4 (moving dead replicas, fencing) should make both tests pass. If a test fails because of daemon behaviour, the bug is in the module that owns it: first add a unit test there that fails for the same reason (named in the PR, not in `done_when`), then fix it. A fix that needs a wire or `redb` change is a question (Part II).

---

### D9.6

**The minority side starts nothing.**

Tests (write first, e2e `healing.rs`):

- `the_minority_side_of_a_partition_starts_nothing` — 3 nodes, deploy one container with one replica (no pin) and find its node A with `ps`; cut A off from the other two; the majority side moves the container to one of them within 60 s; A, alone, keeps running its replica but writes no placement (`ps --local` on A shows the same placements as before the cut). After healing the partition, within 60 s exactly one replica runs (`ps` from a majority node) and A's runtime lists its old replica stopped (`orchester helper check --list` on A).

Steps:

1. `crates/e2e/src/lib.rs`: `pub fn partition(&self, alone: &[usize])` — for each machine `n` in `alone`, `docker network disconnect <project>_default <project>-node<n>-1` (the compose project's default network and container name; `<project>` is `Cluster::project`). The admin machine stays on the network, so it reaches the other side; commands for a cut-off node run through `cluster.node(n, …)` (`docker compose exec`, which does not use the network). `pub fn heal(&self)` reconnects every machine it disconnected (remember them in a `RefCell<Vec<usize>>`); `Drop` heals before `down`.
2. No daemon change is expected (D9.2 majority, D9.4, D8.4 fencing). If the test fails because of daemon behaviour, proceed as in D9.5 step 2.

---

## D7 — Privileged helper and the containerd runtime

§16. Depends on Q14, Q15, Q19. The helper is built first
(§23: "Build the helper skeleton first"); D6 adds its network requests.

The daemon stays an unprivileged user service. `orchester helper` runs as
root, owns the containerd client, and builds every OCI spec itself from a
validated request, so the daemon user can never ask for more than a
container orchestrator needs.

---

### S3

**Spike: `containerd-client` against containerd 2.x.**

Questions to answer in `docs/findings/S3.md`:

1. Which `containerd-client` version works with the current tonic/prost and containerd 2.x (and 1.7)? Name versions.
2. The exact call sequence to pull an image (transfer service or content/images API), create a container with a runtime spec in a given namespace, create and start its task, stop it (SIGTERM, then SIGKILL after a timeout), delete task and container, read its status, and stream its stdout/stderr (FIFO paths or a log file). Which of these need the `oci-spec` crate?
3. How a task's network namespace is set (a netns path in the OCI spec's `linux.namespaces`), so D6 can hand one over.
4. Does it work inside a privileged Docker container with containerd and runc installed (the e2e machine of D7.2)?

Proof: a scratch crate `spikes/s3/` (not a workspace member) and a Dockerfile; paste commands and output into the findings file. `done_when` checks the file exists.

---

### D7.1

**The helper skeleton: install, socket, peer check, version.**

Steps:

1. New crate `crates/helper` (workspace member, library), dependencies `tokio`, `serde`, `postcard`, `anyhow`, `tracing`, `nix` (feature `socket`, `user`) for `SO_PEERCRED`.
   - `protocol.rs`: `pub enum HelperRequest { Version }`, `pub enum HelperResponse { Version { version: String }, Error { message: String } }`. Both only grow at the end. One request, one response per connection, postcard, at most 1 MiB, like the control socket. (`Logs` in D7.3 streams.)
   - `config.rs`: `/etc/orchester/helper.toml` → `HelperConfig { user: String, uid: u32, root_key: String }`.
   - `server.rs`: `pub async fn serve(socket: &Path, config: HelperConfig, handler: impl Handler) -> anyhow::Result<()>`; creates the socket's directory (`/run/orchester/` in production, 0755) and the socket (0660); when running as root it sets owner root and group = the configured user's primary group (`chown` only as root; tests run unprivileged and skip it, so `serve` takes the socket path and the tests use a temp dir); for each connection, reads the peer's uid with `SO_PEERCRED` and closes the connection unless it equals `config.uid` (log `warn`); 5 s read timeout.
   - `client.rs`: `pub async fn request(socket: &Path, &HelperRequest) -> anyhow::Result<HelperResponse>`.
2. `crates/orchester/src/helper.rs`: `orchester helper` (hidden; runs the service; refuses to run unless uid 0: "orchester helper must run as root"), `orchester helper install --user <name>` (root only: writes `helper.toml`, `/etc/systemd/system/orchester-helper.service` with `ExecStart=<this binary> helper`, `Restart=always`, then `systemctl daemon-reload` and `systemctl enable --now orchester-helper`), `orchester helper check` (as the daemon user: asks `Version` and prints `Helper {version} is reachable`).
3. `orchester init` and `orchester join` on the machine (not the SSH side): after registering the user service, install the helper: when already running as uid 0 (as in the e2e machines), call `helper install --user <current user>` directly; otherwise try `sudo -n <this binary> helper install --user $USER`. If that fails, print "Run `sudo orchester helper install --user {user}` on this machine to let orchester run containers." and continue.

Tests (write first):

- `server::tests::answers_version_to_the_configured_uid` — socket in a temp dir, `uid` = the test process's uid; `Version` answers the crate version.
- `server::tests::refuses_a_peer_with_another_uid` — `uid` = test uid + 1; the connection closes without a response.
- `protocol::tests::requests_survive_a_postcard_round_trip`.

---

### D7.2

**e2e machines with containerd and a local registry.**

Steps (all in `crates/e2e/docker/` and `crates/e2e/src/lib.rs`; no `justfile` change):

1. The `machine` image installs `containerd` and `runc` (Debian packages); node services run `privileged: true` with a `tmpfs` at `/run`. Because the tmpfs is empty after every container restart, move the stand-in's enable marker from `/run/orchester/enabled` to `/var/lib/orchester-e2e/enabled` (in `systemctl` and `node-entrypoint`), so `a_restarted_node_is_still_a_node_others_join_through` keeps passing. The node entrypoint starts `containerd` before sshd and runs the helper (`orchester helper`) the way the systemctl stand-in runs the user unit — a second unit file `/etc/systemd/system/orchester-helper.service` written by `helper install`; extend the `systemctl` stand-in to start system units on `enable --now`.
2. A `registry` service (`registry:2` image, or `distribution` from Debian) and a one-shot build stage that pushes a test image `registry:5000/orchester-test:1` built `FROM scratch` with a static busybox (`busybox-static` package) and `CMD ["busybox", "httpd", "-f", "-p", "8080"]`. containerd on the nodes trusts `registry:5000` over plain HTTP (`/etc/containerd/certs.d/registry:5000/hosts.toml`).
3. `Cluster::start` waits for the registry to be healthy.

Tests (write first, e2e `crates/e2e/tests/runtime.rs`):

- `helper_check_reaches_the_helper_on_a_joined_node` — init node1; `orchester helper check` on node1 prints "is reachable".

---

### D7.3

**Container requests: the helper builds the OCI spec.**

Steps:

1. `cargo add -p helper containerd-client oci-spec` (versions from S3). Append to `HelperRequest` in this order: `PullImage { image: String }`, `CreateContainer { id: HelperContainerId, spec: HelperContainerSpec }`, `Start { id }`, `Stop { id, timeout_secs: u32 }`, `Delete { id }`, `Status { id }`, `Logs { id }`; to `HelperResponse`: `Done`, `Status { status: types::ContainerStatus }`, `LogLine { line: String }` (a `Logs` connection gets many `LogLine`s, then `Done`).
   ```rust
   pub struct HelperContainerId { pub space: SpacePath, pub name: String, pub replica: u32 }   // namespace "orchester-" + space with '/' → '.'; containerd id "<name>-<replica>"
   pub struct HelperContainerSpec { pub image: String, pub command: Option<Vec<String>>, pub env: BTreeMap<String, String>, pub memory_mb: Option<u64>, pub cpu_millicores: Option<u32>, pub network: bool /* D6: join the netns the helper made for this id */, pub resolv_conf: Option<String> /* D11 */, pub labels: BTreeMap<String, String> }
   ```
   `labels` become containerd container labels (keys must start with `orchester.`); D8.5 stores its bookkeeping there.
   `command` is `ContainerSpec::command` (D3.1, Q20): when set, it replaces the image's entrypoint and cmd as the process args.

2. `oci.rs`: `pub fn runtime_spec(id: &HelperContainerId, spec: &HelperContainerSpec, image_config: &ImageConfig) -> anyhow::Result<oci_spec::runtime::Spec>` — pure: the image's entrypoint/cmd (or `spec.command` instead of both, when set), workdir and user, the env (image env overlaid by `spec.env`), default Linux namespaces (pid, ipc, uts, mount, network), no extra mounts beyond the runtime defaults (`/proc`, `/dev`, `/sys` read-only, `/dev/shm`), no added capabilities beyond the containerd defaults, `no_new_privileges = true`, memory limit `memory_mb × 2^20`, CPU quota `cpu_millicores × 100` per 100 000 µs period, and, when `network` is true, the netns `/run/netns/orchester-<hash of id>` that `ContainerNetwork` (D6.2) created for this id (the helper derives the path from the id itself; the request carries no path, so the daemon can never point a container at the host's or another container's namespace), and, when `resolv_conf` is given, a read-only bind mount of a helper-written file at `/etc/resolv.conf` (the only mount a request can cause; the content is checked to hold only `nameserver`, `search` and `options` lines). Nothing else from the request can add a mount, a device, a capability or a host namespace.
3. `containerd.rs`: the calls S3 found, in the namespace from the id. Validation before any call: `image` is a plain reference (no whitespace, at most 255 bytes), `command` (when set) has 1–64 arguments of at most 4096 bytes each, env keys match `[A-Za-z_][A-Za-z0-9_]*`, the namespace starts with `orchester-`; with `network: true`, the derived netns must exist (else "no network for {id}; send ContainerNetwork first").
4. The `orchester helper` service handles the new requests.

Tests (write first, `helper` crate):

- `oci::tests::the_spec_has_the_image_command_and_the_env`.
- `oci::tests::a_command_replaces_the_image_entrypoint_and_cmd` — image entrypoint `["/bin/a"]`, cmd `["b"]`, request command `["busybox", "sh", "-c", "echo hi"]`: the process args are exactly the request's.
- `oci::tests::limits_become_cgroup_values`.
- `oci::tests::nothing_in_the_request_adds_a_mount_or_capability` — the spec's mounts and capabilities equal those of a request with an empty env and no limits.
- `containerd::tests::refuses_an_invalid_image_or_env_key` (validation only, no containerd needed).
- `oci::tests::the_netns_is_derived_from_the_id` — with `network: true` the spec's network namespace path is `/run/netns/orchester-<hash of id>` for that id and differs for another id; with `false` the spec has a fresh network namespace (no path).
- e2e `crates/e2e/tests/runtime.rs` `helper_check_runs_the_test_image` — extend `orchester helper check` with `--image <ref>`: pulls the image, runs it for 2 s, reads its status `Running`, stops and deletes it, prints "ran {image}". Run on node1 with `registry:5000/orchester-test:1`.

---

### D7.4

**The daemon runs containers through the helper.**

Steps:

1. New `crates/daemon/src/runtime.rs`: `pub struct HelperRuntime { socket: PathBuf }` implementing `types::ContainerRuntime` by translating to helper requests. `ContainerRuntime::create_container` takes a `&ContainerSpec` today; change the trait (in `types/src/runtime.rs`) to `create_container(&self, id: &ContainerId, spec: &RunSpec)` where `RunSpec { space, name, replica, image, command, env (placeholders already resolved, D13), memory_mb, cpu_millicores, network: bool, resolv_conf }` — the trait has no implementations but `testkit::MockContainerRuntime`, which is updated with it.
2. `daemon::run_until` gets a variant that takes the runtime: `pub async fn run_until_with(db, config, runtime: Arc<dyn ContainerRuntime>, shutdown)`; `run_until` picks `HelperRuntime` for `Runtime::Containerd`, and fails with "The podman runtime is not supported yet" for `Runtime::Podman` (Q2). `testkit` starts nodes with `MockContainerRuntime`.
3. The runtime goes into the `Node` handle as `Arc<dyn ContainerRuntime>`, so `Node` and the later phases stay non-generic. Today's trait returns `impl Future`, which is not object-safe: change every method to return `futures_core::future::BoxFuture<'_, Result<…, RuntimeError>>` (`futures-core` is already a dependency of `types`; update `MockContainerRuntime` with `Box::pin(async move { … })`). `run_until_with` then takes `Arc<dyn ContainerRuntime>` instead of a generic `R`.

Tests (write first):

- `runtime::tests::helper_runtime_translates_calls` — a fake helper server on a temp socket records requests; `create_container`, `start_container`, `stop_container`, `container_status` produce the expected `HelperRequest`s and results.
- `testkit` `cluster.rs` keeps passing with the mock runtime (no new test).

---

## D8 — Placement and running containers

§13. Depends on D3, D9.1–D9.2, D7.4, Q10, Q11, Q19.

After D8 a deployed container runs: one owner per container decides where
each replica goes, writes a placement, and the chosen node's reconciler
starts it through the runtime. `orchester ps` shows where everything runs.

### Shared definitions

- **Container path**: `types::ContainerPath { space: SpacePath, name: String }`, `Display` as `<space>/<name>` (add in D8.1 to `crates/types/src/spec.rs`).
- **Eligible node** for a replica: a member, `Alive` (D9), not cordoned or draining (D8.8), and, if the container has a pin, the pinned node.
- **Owner** of a container: the highest `blake3(container path ‖ node id)` over the `Alive` members the node sees. Only the owner writes placements for that container, and only while it sees a majority (§13 rules 1–2).

---

### D8.1

**Rendezvous owners.**

Steps:

1. `ContainerPath` in `types`.
2. New `crates/daemon/src/scheduler/mod.rs` and `scheduler/owner.rs`: `pub(crate) fn owner(container: &ContainerPath, alive: &[PublicKey]) -> Option<PublicKey>` and `pub(crate) fn rendezvous_order(key: &[u8], nodes: &[PublicKey]) -> Vec<PublicKey>` (highest hash first; D14 reuses it for island keepers).

Tests (write first, `scheduler::owner::tests`):

- `the_owner_is_the_same_whatever_the_order_of_nodes`.
- `losing_a_node_moves_only_its_containers` — 100 container paths over 5 nodes; remove one node; only containers it owned change owner.
- `no_alive_nodes_means_no_owner`.

---

### D8.2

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

### D8.3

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

### D8.4

**The owner loop writes placements.**

Steps:

1. `crates/daemon/src/scheduler/owner.rs`: `pub(crate) fn plan(snapshot: &Snapshot, placements: &[Placement], liveness: &dyn Fn(PublicKey) -> Liveness, capacity: &BTreeMap<PublicKey, Capacity>, members: &[PublicKey], own_id: PublicKey, sees_majority: bool) -> Vec<Placement>` — pure; returns the placements this node must write:
   - nothing if `!sees_majority`;
   - for every container of every deployment that this node owns, for replica `0..replicas`: if the resolved placement is missing, unplaced, on a node that is not a member, or not eligible for the pin (D8.7 adds pins, D8.8 adds draining), choose a node (D8.3) and write it with `fencing + 1` (`sticky` if the pin is `Pin::Auto`); if it is on a `Dead` node, leave it for D9.4 (until D9.4: treat `Dead` like "not a member"). A placement on a `Suspect` node stays where it is: for an existing placement, only membership, `Dead`, the pin (D8.7) and draining (D8.8) count, not the `Alive` part of "eligible", which applies when choosing a new node;
   - replicas with an index `>= replicas`: write them unplaced (`node: None`, `fencing + 1`).
2. A task in `run_until` runs `plan` when the snapshot, the placements, liveness or capacity change (debounced to once per second) and writes the result through `PlacementStore`.

Tests (write first, `scheduler::owner::tests`):

- `the_owner_places_every_replica_of_a_new_deployment`.
- `a_non_owner_writes_nothing`.
- `a_placement_on_a_removed_node_is_replaced_with_a_higher_fencing_token`.
- `scaling_down_unplaces_the_extra_replicas`.
- `without_a_majority_the_owner_writes_nothing`.
- `a_replica_on_a_suspect_node_stays` — a placement on a `Suspect` member is not rewritten.

---

### D8.5

**The node runs what is placed on it.**

Steps:

1. New `crates/daemon/src/reconciler.rs`: `pub(crate) fn actions(desired: &[DesiredReplica], running: &[RunningReplica]) -> Vec<Action>` — pure. `DesiredReplica { container: ContainerPath, replica, fencing, spec: ContainerSpec, restarts: u32 }` (resolved placements naming this node, joined with the snapshot); `RunningReplica { container, replica, fencing, spec_hash: [u8; 32], restarts }`; `Action::{Start(DesiredReplica), Restart(DesiredReplica), Stop(ContainerPath, u32)}`. Restart when the spec hash (blake3 of postcard `ContainerSpec`) or `restarts` differ; stop replicas that are no longer desired or whose desired fencing is higher than the one they run under (it moved away and back).
2. A task applies the actions through the runtime (pull, create, start; stop, delete) and keeps `running` in memory, rebuilt at start from the runtime's list: append `HelperRequest::List` → `HelperResponse::Containers { containers: Vec<HelperContainer> }` with `HelperContainer { id: HelperContainerId, status: types::ContainerStatus, labels: BTreeMap<String, String> }`, add `list_containers` to `ContainerRuntime`, update the mock. When it creates a container the reconciler sets the labels `orchester.fencing`, `orchester.spec-hash` (hex) and `orchester.restarts` (D7.3 `labels`) and rebuilds `RunningReplica` from them; a container without them is stopped and deleted.
3. Node report `status/<id>` (Q10): `NodeContainers { node_id: [u8; 32], containers: Vec<ContainerReport> }` with `ContainerReport { container: ContainerPath, replica: u32, fencing: u64, status: ContainerStatus, message: Option<String>, address: Option<Ipv4Addr> /* D6 */ }`, rewritten after every change and every 30 s. The free capacity in heartbeats (D9.1) comes from `/proc/meminfo` and the sum of `cpu_millicores` of running replicas against the node's CPU count × 1000.

Tests (write first):

- `reconciler::tests::starts_what_is_missing_and_stops_what_is_extra`.
- `reconciler::tests::a_changed_spec_or_a_redeploy_restarts`.
- `reconciler::tests::a_replica_that_moved_away_is_stopped`.
- `a_deployed_container_starts_on_two_nodes` in `crates/testkit/tests/scheduler.rs` — `TestCluster::start(3)` with mock runtimes; deploy one container with 2 replicas; within 10 s exactly two different nodes' mocks recorded `create_container` + `start_container` for it (expose each node's mock from `TestNode`).

---

### D8.6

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

### D8.7

**Pins.**

Steps:

1. Append `Operation::SetPin { container: ContainerPath, pin: types::Pin, seq: u64 }` and `Operation::ClearPin { container, seq: u64 }` (right `pin`); `types::ObjectKey` appends `Pin(ContainerPath)`; `Snapshot` appends `pins: BTreeMap<ContainerPath, PinInfo>`. An operator pin wins over the `pin` field in `compose.rhai`.
2. Resolution: `Pin::NodeId(prefix)` matches the one member whose id starts with the prefix (at least 8 hex characters); `Pin::Node(name)` the one member with that name (D9.3). No match or several: the replica stays unplaced with "pin {pin} matches no node" / "matches several nodes". `plan` (D8.4) gains a parameter `names: &BTreeMap<PublicKey, String>`; add an empty map to the existing D8.4 test calls, without changing their assertions.
3. `orchester pin set <container> <node>` (by name or id prefix), `pin set <container> --auto`, `pin clear <container>`, `pin show <container>`, with `TargetArgs` and signing args.

Tests (write first):

- `scheduler::owner::tests::a_pinned_replica_goes_only_to_its_node`.
- `scheduler::owner::tests::an_ambiguous_name_leaves_the_replica_unplaced`.
- `fold::tests::set_and_clear_pin`.
- e2e `pin_set_moves_a_container_to_the_named_node` (in `scheduler.rs`).

---

### D8.8

**Drain and cordon.**

Steps:

1. Append `Operation::SetNodeState { node: [u8; 32], state: NodeState, seq: u64 }` with `types::NodeState { Active, Cordoned, Draining }` (right `nodes`); `ObjectKey` appends `NodeState([u8; 32])`; `Snapshot` appends `node_states`.
2. `scheduler::owner::plan` (D8.4) gains a last parameter `node_states: &BTreeMap<PublicKey, NodeState>` (from `Snapshot::node_states`; a missing node is `Active`). Owners never choose cordoned or draining nodes; a placement on a draining node counts as one to replace, but owners move replicas off draining nodes one per container per 10 s (so a container with several replicas keeps some running). Update the D8.4 tests' calls with an empty map; their assertions do not change.
3. `orchester node cordon <id>`, `node drain <id> [--cancel]` (cancel sets `Active`). `nodes` shows the state in `STATUS` (`alive, draining`).

Tests (write first):

- `scheduler::owner::tests::a_draining_node_is_emptied_and_a_cordoned_one_keeps_its_replicas`.
- e2e `drain_moves_containers_off_a_node` (in `scheduler.rs`).

---

### D8.9

**`orchester logs`.**

Steps:

1. Append `ControlRequest::Logs { container: ContainerPath, replica: u32, lines: u32 }` and `ControlResponse::Logs { lines: Vec<String> }` (the last `lines` lines; following is deferred).
2. The node answers only for replicas it runs ("Replica {n} of {container} does not run on this node; it runs on {node}"). The CLI finds the node with `ps` data, then asks that node (`--via` its SSH target from the cluster file, or over iroh).
3. `orchester logs <container> [--replica N] [--lines 100]`.

Tests (write first):

- e2e `logs_show_the_output_of_a_container` (in `scheduler.rs`) — deploy the test image with `command: ["busybox", "sh", "-c", "echo started; exec busybox httpd -f -p 8080"]` (the image's own `CMD` from D7.2 stays as it is); `logs my-app/web` contains `started`.

---

## D6 — Container network

§10 (isolation), §16 (helper), §17 (overlay). Depends on D8,
D7, Q12, Q13, Q14.

**Two paths between nodes (Q12, answered: maximum throughput by default,
maximum compatibility as fallback).** Between two nodes that reach each
other directly over UDP, packets go through **kernel WireGuard** (`orchwg0`,
managed by the helper). For every pair where the WireGuard handshake does
not complete (NAT, firewall), packets go as **QUIC datagrams over iroh**
through the TUN device `orch0`. The choice is per peer and is re-checked
continuously. The kernel module is a node prerequisite (§4: Linux ≥ 5.6),
so `boringtun` is not used and the `--wg-backend` flag goes away.

After D6 every container has an overlay address, reaches containers in its
own space, its ancestors and descendants on any node, and nothing else.

### Shared definitions

- **Overlay prefix**: `10.213.0.0/16` (constant `OVERLAY_PREFIX` in `crates/daemon/src/net/mod.rs`; configurable in a later phase).
- **Node subnet**: a /24 inside the prefix, claimed by the node (D6.1). The node's address is `.1`; containers get `.2`–`.254`.
- **IPv6, dual stack** (Felix, 2026-12-20: "mach ipv6 trotzdem jetzt"): the cluster's ULA /48 is `fd` followed by the first 40 bits of `blake3::derive_key("orchester overlay v6", cluster_id)`. A node's /64 uses its IPv4 claim as subnet id (`<ula48>:00<third octet as hex>::/64`), and every address mirrors its IPv4 one (`…::<last octet>`), so IPv6 needs no allocation of its own and both stacks always agree. Every route, WireGuard `allowed-ips` entry, firewall rule and DNS answer exists for both families (D6.9).
- **Devices** on each node: one WireGuard interface `orchwg0` (kernel, created and configured by the helper, UDP port 51820, configurable later); one TUN device `orch0` (owned by the daemon user, created by the helper) carrying the node address; one veth pair per container (`oc<hash>` on the host, `eth0` inside), routed, no bridge. The host side gets a /32 route to the container.
- **Routes**: per peer subnet, `10.213.x.0/24` goes either `dev orchwg0` (direct path) or `dev orch0` (iroh path). The helper sets them on the daemon's request; the default for a new peer is the iroh path until WireGuard has proven itself (no packet loss while switching on).
- **WireGuard keys**: each node generates an X25519 key pair on first start, kept in `redb` (new `StoredValue` `wg_key` in `crates/db`), and publishes the public key and port in its `net/<id>` report. The private key goes to the helper only in `ConfigureWireGuard`; the helper keeps no copy on disk.

---

### D6.1

**Subnet claims.** (Q13)

Steps:

1. Node report `net/<id>` (Q10): `NetReport { node_id: [u8; 32], subnet: [u8; 3] /* first three octets */, claimed_at_ms: u64, wg_public: [u8; 32], wg_port: u16 }`, author-checked.
2. Pure `crates/daemon/src/net/subnets.rs`: `pub(crate) fn assign(claims: &[NetReport], members: &[PublicKey]) -> BTreeMap<PublicKey, [u8; 3]>` — members only; on a collision the earlier `claimed_at_ms` wins, ties the lower node id; a loser gets nothing (it must reclaim). `pub(crate) fn next_claim(own: PublicKey, taken: &BTreeSet<[u8; 3]>) -> Option<[u8; 3]>` — probe `10.213.(blake3(node id ‖ i)[0])` for `i = 0..`, skipping `.0` and taken ones; `None` when all 255 are taken.
3. At start, the daemon keeps its last claim if it still wins, else claims `next_claim` and writes `net/<id>`; it re-checks when `net/` entries change and reclaims if it lost (its containers are restarted with new addresses by D6.4).

Tests (write first, `net::subnets::tests`):

- `the_earlier_claim_wins_a_collision`.
- `next_claim_skips_taken_subnets_and_is_stable_per_node`.
- `claims_of_non_members_are_ignored`.

---

### D6.2

**Helper network requests.**

Steps:

1. Append to `HelperRequest`: `CreateTun { address: Ipv4Addr /* node .1 */, prefix_len: u8 /* 16 */ }`, `ContainerNetwork { id: HelperContainerId, address: Ipv4Addr, gateway: Ipv4Addr }`, `DeleteContainerNetwork { id }`; to `HelperResponse`: `Netns { path: PathBuf }`.
2. `crates/helper/src/net.rs` (with `rtnetlink`, or `ip` commands only if rtnetlink cannot do it — rule which; never a shell):
   - `CreateTun`: create (or reuse) TUN `orch0` with `owner = config.uid`, `multi_queue` off, set the address, MTU 1280, up, route the overlay prefix to it, enable `net.ipv4.ip_forward`. Idempotent.
   - `ContainerNetwork`: create netns `/run/netns/orchester-<hash of id>`, a veth pair, move one end in as `eth0` with `address/32`, default route via `gateway` (onlink), host end `oc<first 10 hex of hash>` up with a `/32` route to `address`. Returns the netns path (for logs and the e2e tests; `CreateContainer` derives it from the id, D7.3).
   - Validation: `address` and `gateway` inside the overlay prefix; interface names only ever built by the helper.
3. The daemon sends `CreateTun` (address from D6.1) once at start in `run_until`, after the first sync; without a reachable helper it logs one warning and runs without a network.

Tests (write first, `helper` crate):

- `net::tests::names_are_derived_from_the_id_and_fit_in_ifnamsiz` — host interface names ≤ 15 bytes, stable per id.
- `net::tests::refuses_addresses_outside_the_overlay`.
- e2e `crates/e2e/tests/network.rs` `helper_creates_the_tun_device_for_the_daemon_user` — after `init`, `ip -br link show orch0` on node1 succeeds and the device is owned by the daemon user (`/sys/class/net/orch0/owner` equals its uid).

---

### D6.3

**The iroh path: packets as QUIC datagrams.** (Q12, the fallback path)

Steps:

1. `crates/daemon/src/net/forward.rs`:
   - `pub(crate) const ALPN: &[u8] = b"orchester/net/0";` (behind the membership gate).
   - A `PacketDevice` trait (`read`/`write` of whole IPv4 packets); `TunDevice` opens `/dev/net/tun` attaching to `orch0` (crate `tun-rs`), a channel-backed fake for tests.
   - Pure `pub(crate) fn route(dst: Ipv4Addr, subnets: &BTreeMap<PublicKey, [u8; 3]>, own: PublicKey) -> Route` (`Local`, `Node(PublicKey)`, `Drop`).
   - Sending: packets arriving on `orch0` (the kernel only routes a peer's subnet there while it uses the iroh path) are routed; for `Node(peer)` they go as one QUIC datagram, prefixed with one hop byte (0 here; D6.8 uses it), on a cached connection to `peer` on `ALPN` (`Connection::send_datagram`; packets larger than `max_datagram_size()` are dropped and counted — the TUN MTU of 1280 keeps that rare).
   - Receiving: datagrams from a peer are written to the device only if the packet's source address is inside that peer's subnet (no spoofing) and its destination inside ours.
2. Started in `run_until` once D6.2's `CreateTun` succeeded; without `orch0` the forwarder does not start.

Tests (write first):

- `net::forward::tests::routes_by_subnet_and_drops_unknown_destinations`.
- `net::forward::tests::a_packet_crosses_two_nodes` — two in-process nodes with fake devices and a shared subnet map; a packet written into A's device for an address in B's subnet comes out of B's device unchanged.
- `net::forward::tests::a_spoofed_source_is_dropped`.

---

### D6.4

**Containers get addresses.**

Steps:

1. The reconciler (D8.5), before creating a replica, picks a free address in the node's subnet (lowest free from `.2`, stable per `(container, replica)` while it runs), asks the helper for `ContainerNetwork`, and sets `RunSpec::network = true`. On stop it sends `DeleteContainerNetwork`.
2. `ContainerReport::address` carries the address.
3. `orchester ps` gains an `ADDRESS` column.

Tests (write first):

- `reconciler::tests::addresses_are_unique_and_reused_after_stop`.
- e2e `crates/e2e/tests/network.rs` `containers_on_two_nodes_reach_each_other` — deploy `web` with 2 replicas on 2 nodes (test image runs `httpd`); from replica 0's node, `nsenter --net=<netns> busybox wget -qO- http://<replica 1 address>:8080/` succeeds (find the netns with `ip netns list`; helper in `crates/e2e/src/lib.rs`).

---

### D6.5

**Space isolation.** (§10)

Steps:

1. Pure `crates/daemon/src/net/isolation.rs`: `pub(crate) fn allowed_sources(local: &[(Ipv4Addr, SpacePath)], all: &[(Ipv4Addr, SpacePath)]) -> BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>` — for each local container address, every address (any node) whose space is the same, an ancestor or a descendant. `pub(crate) fn related(a: &SpacePath, b: &SpacePath) -> bool`.
2. Append `HelperRequest::ApplyFirewall { allowed: BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>> }`; the helper replaces the `inet orchester` nftables table (crate `nftables`) atomically: in the `forward` chain, accept established/related, accept `ip saddr @allowed_<dst> ip daddr <dst>` per local container, drop anything else to an overlay address. Node `.1` (DNS, D11) is reachable from local containers. The same table has a `prerouting` chain (priority `raw`) that drops what a container sends with a source address that is not its own: `iifname "oc*" fib saddr . iif oif missing drop` (the host end of each veth has only the /32 route to its container, so a spoofed source has no route back through that interface). Containers keep the containerd default capabilities, including `NET_RAW`, so without this rule a container could send packets as a related container and pass the source-address checks. Build the ruleset in a pure `crates/helper/src/firewall.rs` `fn ruleset(allowed) -> nftables::schema::Nftables` and apply it in the handler.
3. The daemon recomputes and applies on every change of `status/` reports (addresses of all containers come from there).

Tests (write first):

- `net::isolation::tests::parents_children_and_the_same_space_are_related_siblings_are_not` — `my-app` ↔ `my-app/api` yes; `my-app/api` ↔ `my-app/workers` no; `my-app/workers` ↔ `my-app/workers/heavy` yes; `my-app/api` ↔ `my-app/workers/heavy` no.
- `net::isolation::tests::allowed_sources_cover_other_nodes`.
- `firewall::tests::the_ruleset_drops_spoofed_container_sources` (`helper` crate) — the built ruleset has the `prerouting` rule above for interfaces `oc*`, and one accept rule per local container in `forward`.
- e2e `crates/e2e/tests/network.rs` `a_container_reaches_its_parent_space_but_not_its_sibling` — deploy `my-app` with `web` in `my-app`, `api` in `my-app/api`, `worker` in `my-app/workers`; `api` reaches `web`, `web` reaches `api`, `api` cannot reach `worker` (wget times out).

---

### D6.6

**The direct path: kernel WireGuard.** (Q12, the default path)

Steps:

1. Append to `HelperRequest`: `ConfigureWireGuard { private_key: [u8; 32], port: u16, address: Ipv4Addr, peers: Vec<WgPeer> }` with `WgPeer { public_key: [u8; 32], endpoints: Vec<SocketAddr>, subnet: [u8; 3] }`, `WireGuardStatus` → `HelperResponse::WireGuardStatus { peers: Vec<(/* public key */ [u8; 32], /* last handshake, s since epoch */ Option<u64>, /* rx, tx bytes */ u64, u64)> }`, and `SetPeerRoute { subnet: [u8; 3], path: PeerPath { WireGuard, Iroh } }`.
2. `crates/helper/src/wireguard.rs`: create or reuse `orchwg0` over netlink (crate `wireguard-control` or `defguard_wireguard_rs` with the kernel backend only; rule which), set key, port, address, `allowed-ips` = the peer's /24 and `persistent-keepalive` 25 s, up. Endpoints: the peer's first reported address with `port`; the daemon rotates through its other addresses on failure. Idempotent; peers not in the list are removed (a removed node loses its tunnel at the next configuration).
3. `SetPeerRoute` replaces the route of that /24 to `orchwg0` or `orch0`.
4. The daemon (`crates/daemon/src/net/wireguard.rs`) sends `ConfigureWireGuard` at start and when `net/` or `nodes/` reports of members change.

Tests (write first, `helper` crate):

- `wireguard::tests::peers_get_their_subnet_as_allowed_ips_and_keepalive` (the pure function that builds the device configuration).
- `wireguard::tests::refuses_a_subnet_outside_the_overlay`.
- e2e `crates/e2e/tests/network.rs` `two_nodes_on_one_network_use_wireguard` — 2 nodes, a container on each; traffic between them works and `wg show orchwg0 latest-handshakes` on node1 shows a recent handshake with node2, and the route to node2's /24 is `dev orchwg0`.

---

### D6.7

**Choosing the path per peer.**

Steps:

1. Pure `crates/daemon/src/net/path.rs`: `pub(crate) fn choose(previous: PeerPath, last_handshake: Option<u64>, configured_at: u64, now: u64) -> PeerPath`. Switch to `WireGuard` when a handshake is younger than 30 s; back to `Iroh` when the last handshake is older than 180 s (WireGuard renews every 120 s while traffic flows; keepalive keeps it fresh); a peer configured less than 10 s ago stays where it is.
2. Every 5 s the daemon asks `WireGuardStatus`, runs `choose` per peer and sends `SetPeerRoute` for each change. Both paths stay up, so switching loses at most the packets in flight. Log every switch with the peer and the reason.
3. **Relay warning.** For each peer on the iroh path, the forwarder counts bytes sent and received and asks iroh whether the connection currently goes through a relay (the connection's selected path / remote info). Pure `pub(crate) fn relay_warning(samples: &[(u64 /* s */, u64 /* bytes */, bool /* relayed */)], now: u64) -> Option<String>`: warn when relayed traffic to one peer averages more than 1 MB/s over the last 60 s, or exceeds 1 GB within 24 h. The daemon logs the warning at `warn` (at most once per peer per 10 min) with the peer and a hint ("open UDP 51820 between these nodes, or run your own relay"), and `nodes` marks the pair `iroh (relay)` with a trailing `!` while the warning holds.
4. `orchester nodes` shows the path in a `NET` column (`wireguard`, `iroh`, `iroh (relay)`, `-`), via the node status (D9.3's `NodeStatusEntry` gains nothing; add `ControlRequest::NetPaths` → `ControlResponse::NetPaths { paths: Vec<([u8; 32], PeerPath)> }`, appended).

Tests (write first):

- `net::path::tests::a_fresh_handshake_switches_to_wireguard`.
- `net::path::tests::a_stale_handshake_falls_back_to_iroh`.
- `net::path::tests::a_new_peer_waits_before_switching`.
- `net::path::tests::heavy_relayed_traffic_warns_and_direct_traffic_does_not`.
- e2e `crates/e2e/tests/network.rs` `blocked_udp_falls_back_to_iroh` — 2 nodes; drop UDP port 51820 between them (`iptables -A INPUT -p udp --dport 51820 -j DROP` on node2, helper `Cluster::exec`); containers on both still reach each other, and `nodes` shows `iroh` for the pair; after removing the rule, the pair moves to `wireguard`.

---

### D6.8

**Overlay packets through a member when two nodes have no path at all.**

If the iroh connection between A and B fails (no direct path and no relay
reaches both), A forwards overlay packets for B's subnet to a member that
reaches both (an island gateway, D2.5), which passes them on. This is the
last fallback; D6.7's relay warning covers it too.

Steps:

1. Pure `net::forward::next_hop(dst_node, reachable: &BTreeMap<PublicKey, BTreeSet<PublicKey>>, own) -> Option<PublicKey>`: B itself if reachable, else the member with the highest rendezvous hash among those that report reaching B. Nodes gossip their reachable set on `Topic::Topology` as `TopologyMessage::Reachable { peers: Vec<[u8; 32]> }` (appended) every 10 s.
2. IPv6 packets (D6.9) are forwarded exactly like IPv4 ones, with the /64 counterparts of the subnets. A forwarding node accepts packets whose destination is another member's subnet and whose source is the sending peer's subnet, and sends them on; it never forwards a packet back to where it came from (no loops), and a packet is forwarded at most once (the hop byte from D6.3, set to 1 by a forwarding node).
3. The receiving end of a forwarded packet: D6.3 accepts a datagram only if its source lies in the sending peer's subnet. A datagram with hop byte 1 is accepted instead if its source lies in the subnet of a member A, its destination in ours, and the sender is exactly `next_hop(own, reachable, A)` as this node computes it from the gossiped reachable sets (the member A would choose). Any other hop-1 datagram is dropped and counted. So a member can forward for others but cannot send with another member's address on its own.

Tests (write first):

- `net::forward::tests::next_hop_prefers_the_destination_then_a_shared_member`.
- `net::forward::tests::a_forwarded_packet_is_not_forwarded_again`.
- `net::forward::tests::a_forwarded_packet_is_delivered_and_a_spoofed_one_is_not` — three in-process nodes with fake devices, A and B not reachable from each other: A's packet for B arrives through C; a hop-1 datagram from C with a source in A's subnet is dropped while C is not A's next hop to B.

---

### D6.9

**IPv6 alongside IPv4.**

Steps:

1. Pure `net::v6::{cluster_prefix(cluster_id) -> Ipv6Addr, node_subnet(prefix, v4_subnet) -> Ipv6Net, mirror(prefix, v4_addr) -> Ipv6Addr}` in `crates/daemon/src/net/v6.rs`.
2. Helper: D6.2 and D6.6 ship first (`depends_on`), so their request variants stay as they are. Append, in this order, `HelperRequest::CreateTunDual`, `ContainerNetworkDual`, `ConfigureWireGuardDual` and `SetPeerRouteDual`: each carries the same fields as its IPv4 variant plus the IPv6 counterpart (`Ipv6Net` subnet or `Ipv6Addr` address, named `subnet_v6` / `address_v6`). The daemon sends only the `Dual` variants from now on; the helper keeps serving the old ones (a helper may be newer than its daemon during an upgrade). Containers get `eth0` with both addresses and both default routes; `net.ipv6.conf.all.forwarding = 1`.
3. The iroh path forwards IPv6 packets the same way (source check against the peer's /64).
4. `net::isolation` produces IPv6 sets too; the helper's nftables table is `inet`, so one ruleset covers both.
5. `ContainerReport` already has `address: Option<Ipv4Addr>`; the IPv6 address is derived with `mirror`, so no report change. `ps` shows the IPv4 address in `ADDRESS`; with the new flag `--wide` it shows both, separated by a space.

Tests (write first):

- `net::v6::tests::the_prefix_is_a_ula_and_stable_per_cluster`.
- `net::v6::tests::addresses_mirror_their_ipv4_counterpart`.
- `net::forward::tests::an_ipv6_packet_crosses_two_nodes`.
- `net::isolation::tests::ipv6_rules_match_the_ipv4_ones`.
- e2e `crates/e2e/tests/network.rs` `containers_reach_each_other_over_ipv6` — like `containers_on_two_nodes_reach_each_other`, with the IPv6 address.

---

## D10 — Secrets

§12. Depends on D3, D4.1, Q17, Q19.

After D10, `orchester secrets set my-app/db_password` encrypts a value on
the admin's machine to the cluster secrets key; every node can decrypt it;
the admin's machine keeps no copy of the key (it generates the first one, wraps it to the nodes and forgets it, D10.3). D13 puts the values into
containers.

### Shared definitions

- **Secret path** (new `crates/types/src/secret_path.rs`): `types::SecretPath { scope: Option<SpacePath>, name: String }`, written `[<space path>/]<name>`; `name` is 1–63 characters `[A-Za-z0-9_]`, so the last segment tells name from space (`my-app/db_password`: scope `my-app`, name `db_password`; `db_password`: cluster-wide). `FromStr`/`Display`/serde like `SpacePath`.
- **Cluster secrets key**: an age X25519 identity, one per generation. Wrapped to node ids with age's `ssh-ed25519` recipient (`age::ssh::Recipient` from the node id as an OpenSSH Ed25519 public key; nodes decrypt with `age::ssh::Identity` from the node key).

---

### D10.1

**Secret operations and the fold.**

Steps:

1. `cargo add -p state age` (feature `ssh`). Add `SecretPath` to `types`.
2. Append to `Operation`: `SetSecretsKey { generation: u32, recipient: String /* age1… */, wrapped: Vec<([u8; 32], Vec<u8>)>, seq: u64 }` (right `secrets` with cluster-wide scope), `SetSecret { path: SecretPath, generation: u32, ciphertext: Vec<u8>, seq: u64 }` (right `secrets`, touched space = the scope; cluster-wide secrets need cluster-wide scope), `DeleteSecret { path, seq: u64 }` (same rights). `ObjectKey` appends `SecretsKey` and `Secret(SecretPath)`.
3. `Snapshot` appends `secrets_keys: BTreeMap<u32, SecretsKeyInfo>` (every generation stays, `SecretsKeyInfo { version, recipient, wrapped }`) and `secrets: BTreeMap<SecretPath, SecretInfo { version, generation, ciphertext }>`. A `SetSecretsKey` must have `generation` = last + 1 (or 1). A `SetSecret` naming an unknown generation is `Invalid("unknown secrets key generation {n}")`. Values are at most 64 KiB.

Tests (write first, `fold::tests`):

- `secrets_key_generations_must_count_up`.
- `a_secret_of_an_unknown_generation_is_invalid`.
- `a_cluster_wide_secret_needs_cluster_wide_scope` — a delegated key with `secrets` on `my-app` may set `my-app/x`, not `x`.
- `types` `secret_path::tests::parses_scope_and_name` and `secret_path::tests::rejects_invalid_names`.

---

### D10.2

**Nodes hold the secrets key.**

Steps:

1. New `crates/daemon/src/secrets.rs`: `pub(crate) struct SecretsKeys` (in the `Node` handle) holding the decrypted identity of every generation this node could unwrap, in memory only.
2. Unwrap: for each generation in the snapshot, take this node's entry in `wrapped`; else every `secrets-key/<own id>` entry (any member's author) whose payload `WrappedKey { node_id, generation, ciphertext }` names this node and generation. Accept the first that decrypts to an identity whose recipient equals the signed `recipient`.
3. Wrap for others: when this node holds generation `g` and a member has neither an entry in `wrapped` nor a valid `secrets-key/<id>` for `g` (check by recipient match is impossible for others; check only presence of an entry written by a member), it writes `secrets-key/<id>` for that member after a random delay of 0–10 s (to avoid every node writing at once; duplicates are harmless).
4. `pub(crate) fn decrypt(&self, info: &SecretInfo) -> anyhow::Result<Zeroizing<String>>` (crate `zeroize`).

Tests (write first, `secrets::tests`):

- `a_node_unwraps_its_entry_in_the_signed_operation`.
- `a_wrap_that_decrypts_to_another_key_is_refused` — a member writes a wrap of a different identity: the node keeps looking and ignores it.
- `a_joining_node_gets_the_key_from_a_member` (two in-process nodes: the operation wraps only to A; B gets it through `secrets-key/<b>` written by A).

---

### D10.3

**`orchester secrets set`, `list`, `delete`.**

Steps:

1. Append `ControlRequest::SecretsKey` → `ControlResponse::SecretsKey { generation: u32, recipient: Option<String> }`, and `ControlRequest::Secrets { scope: Option<SpacePath> }` → `ControlResponse::Secrets { secrets: Vec<types::SecretEntry { path, generation, version: [u8; 32] }> }` (no values, ever).
2. `secrets set <path>`: read the value from stdin (no echo when stdin is a terminal: `inquire::Password`; trailing newline stripped when piped); if the cluster has no secrets key yet, generate one, wrap it to every member's node id (`nodes`), sign `SetSecretsKey` generation 1 first; encrypt the value to the newest recipient; submit `SetSecret`. Output `Set secret {path}`.
3. `secrets list [<scope>]`: table `SECRET  GENERATION` sorted. `secrets delete <path>`.
4. The value is never printed, logged or put in an error message.

Tests (write first):

- `secrets::tests::the_value_is_encrypted_to_the_newest_recipient` (CLI side, `crates/orchester/src/secrets.rs`).
- e2e `crates/e2e/tests/secrets.rs`: `secrets_set_then_list_shows_it_without_the_value` — `secrets set my-app/db_password` with stdin `hunter2`; `secrets list` shows the path; neither `list`, the daemon logs nor the registry dump (`orchester` has none; grep the node's data dir) contain `hunter2`.
- e2e `secrets_delete_removes_it`.

---

### D10.4

**Rotate the secrets key on removal.** (§12, Q17)

Steps:

1. `node remove <id> --rotate-secrets-key`: after the removal, sign `SetSecretsKey` with the next generation wrapped to the remaining members, then print the secrets still encrypted to older generations: "These secrets are still readable by the removed node until you set them again: …". Without the flag, if the cluster has a secrets key, print "The removed node keeps the secrets it could read. Pass --rotate-secrets-key to stop it reading new ones."
2. New secrets use the newest generation (D10.3 already does).

Tests (write first):

- e2e (`secrets.rs`) `removing_a_node_with_rotation_starts_a_new_generation` — `secrets list` shows generation 1 for the old secret; after `node remove … --rotate-secrets-key` and setting a new secret, it shows generation 2 for the new one, and the remove output lists the old secret.

---

## D13 — Secret placeholders at container start

§12 ("Placeholders"), finding H2. Depends on D10.2, D8.5.
`keys.rhai` and `secrets.rhai` are deferred past v1 (Q2), so D13 is only
the placeholder resolution.

---

### D13.1

**Resolve placeholders against the container's own space and its ancestors.**

Steps:

1. New `crates/daemon/src/placeholders.rs`:
   ```rust
   pub(crate) fn resolve(
       env: &BTreeMap<String, String>,
       space: &SpacePath,
       lookup: impl Fn(&SecretPath) -> Option<Zeroizing<String>>,
   ) -> Result<BTreeMap<String, Zeroizing<String>>, PlaceholderError>
   ```
   - A placeholder is `${secret:<name>}` where `<name>` is a secret path as typed (`db_password` or `my-app/db_password`). Text outside placeholders is kept as is. `$${` is a literal `${` (escape), so a value can contain the characters.
   - Visibility (§12): a name with a scope resolves only if the scope is the container's space or one of its ancestors; a bare name looks for `<space>/<name>`, then each ancestor's `<ancestor>/<name>`, then the cluster-wide `<name>` — the nearest wins.
   - Resolution is one pass: placeholders inside a secret's value are never resolved (the value is inserted verbatim).
   - Errors: `PlaceholderError::NotVisible { name }` ("secret {name} is not visible from {space}"), `Unknown { name }`, `Malformed { at }`. Error texts never contain a value.
2. The reconciler resolves before `create_container` (passing values in `RunSpec::env`); a failure marks the replica failed with the error as its `message` in `status/<id>` and does not start it.

Tests (write first, `placeholders::tests`):

- `a_placeholder_is_replaced_inside_other_text` — `postgres://app:${secret:db_password}@db:5432` resolves.
- `the_nearest_scope_wins` — `my-app/api/x` beats `my-app/x` beats `x` for a container in `my-app/api`.
- `a_sibling_scope_is_not_visible` — a container in `my-app/api` asking for `my-app/workers/key` gets `NotVisible`.
- `a_literal_placeholder_obeys_the_same_rules` — typed text (not from `secret()`) resolves exactly like one from `secret()`.
- `placeholders_inside_a_secret_value_stay_as_they_are`.
- `an_escaped_placeholder_is_literal`.
- `errors_never_contain_a_value`.
- e2e `crates/e2e/tests/secrets.rs` `a_container_gets_its_secret_in_its_environment` — `secrets set my-app/greeting` = `hello`; deploy the test image with `env: #{ GREETING: secret("greeting") }` and `command: ["busybox", "sh", "-c", "echo $GREETING; exec busybox httpd -f -p 8080"]`; `logs` shows `hello`.
- e2e `a_container_cannot_read_a_sibling_spaces_secret` — `ps` shows the replica failed with "is not visible".

---

## D11 — Service discovery (DNS)

§14. Depends on D6 (addresses, node `.1`), D2.3, Q16.

After D11, a container finds `db` in its own space, `db.api` in a child
space and `db.api.my-app.internal` fully qualified, and gets NXDOMAIN for
names in spaces it may not reach.

### Shared definitions

- Zone `internal.`. The fully qualified name of replica set `name` in space `a/b` is `name.b.a.internal.` (segments reversed). One A and one AAAA record per running replica with an address (the AAAA address mirrors the A one, D6).
- A container's search list: its space and every ancestor, then `internal` (`api.my-app.internal my-app.internal internal`).

---

### D11.1

**DNS records from the cluster state.**

Steps:

1. Payload on `Topic::Dns` (`gossip/messages.rs`, only grows at the end): `DnsMessage::Records { records: Vec<(ContainerPath, u32 /* replica */, Ipv4Addr)> }` — each node announces the replicas it runs every 10 s and on change. (Records also follow from `status/` reports; gossip makes them fresh within a second.)
2. Pure `crates/daemon/src/dns/zone.rs`: `pub(crate) fn fqdn(container: &ContainerPath) -> String` and `pub(crate) struct Zone` built from announcements, dropping a node's records 30 s after its last announcement or when it is `Dead`; `lookup(&self, name: &str) -> Vec<Ipv4Addr>`.

Tests (write first, `dns::zone::tests`):

- `the_fqdn_reverses_the_space`.
- `stale_records_expire`.

---

### D11.2

**A resolver on every node.**

Steps:

1. `cargo add -p daemon hickory-server hickory-resolver` (versions matching the `hickory-*` already in `Cargo.lock`). Append `HelperRequest::BindPort { address: Ipv4Addr, port: u16, protocol: Protocol }` and `HelperResponse::Socket` — the helper binds the socket and passes the file descriptor over the Unix socket (`SCM_RIGHTS`); allowed only for `53` on the node's `.1` address and for ports named in a placement the daemon holds (D15).
2. `crates/daemon/src/dns/server.rs`: a `hickory-server` request handler on UDP and TCP port 53 of the node address: names under `internal.` answer from the `Zone`, filtered by the asking container (source address → its space via the local `status/` data): a record is returned only if `net::isolation::related(asker_space, record_space)`; otherwise NXDOMAIN. Other names are forwarded to the host's resolvers (`hickory-resolver` from `/etc/resolv.conf`).
3. The reconciler gives each container a `resolv.conf` (`nameserver <node .1>`, `search …`, `options ndots:2`) through `HelperContainerSpec::resolv_conf` (in place since D7.3).

Tests (write first):

- `dns::server::tests::answers_a_name_in_the_same_space_and_hides_a_sibling` — handler with a fixed zone and source map.
- `dns::server::tests::forwards_other_names` — with a fake upstream.
- e2e `crates/e2e/tests/dns.rs`: `a_container_resolves_a_service_in_its_parent_space` — `api` in `my-app/api` resolves `web` (in `my-app`) by `web.my-app.internal` and by `web` via the search list.
- e2e `a_container_cannot_resolve_a_sibling_space` — `api` gets NXDOMAIN for `worker.workers.my-app.internal`.
- e2e `names_follow_a_moved_container` — stop the node running `web`; after it moved (D9.5), `api` resolves the new address.

---

## D12 — Rolling upgrades

§20. Depends on D3, D9.1, D2.3, Q18, Q19.

After D12, `orchester cluster upgrade --version 1.2.0 --binary …` replaces
the user-space binary on every node, one node at a time, with rollback on a
failed self-check. The helper is not upgraded automatically (Q14).

### Shared definitions

- **Version**: `daemon::VERSION = option_env!("ORCHESTER_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))`, parsed with `semver` (add the crate).
- **Target**: the Rust target triple the binary was built for, `daemon::TARGET` (set by a `build.rs` in `crates/daemon` from the `TARGET` env var cargo passes to build scripts).
- **Binary paths**: the running binary's path (`std::env::current_exe`, normally `~/.local/bin/orchester`), `<same dir>/orchester.prev` (kept until the upgrade completes everywhere) and `<same dir>/orchester.new`.

---

### D12.1

**The upgrade operation.**

Steps:

1. Append `Operation::Upgrade { version: String, binaries: Vec<UpgradeBinary { target: String, hash: [u8; 32] /* blake3, iroh-blobs */, size: u64 }>, rollback: bool, seq: u64 }`. Root key or a delegated key with the `upgrade` right and cluster-wide scope (Q7; §20 says the same). `ObjectKey` appends `Upgrade`; `Snapshot` appends `upgrade: Option<UpgradeInfo>`.
2. Fold rule (monotonic versions): an `Upgrade` whose version is lower than or equal to the current upgrade's version is `Invalid("version {v} is not newer than {current}")` unless `rollback` is true. A rollback may only name a version that an earlier valid `Upgrade` in the fold named, or, with empty `binaries`, the version the nodes ran before the first upgrade (nodes roll back to their `orchester.prev`). The fold cannot know that version, so it accepts any version lower than the current one for a rollback with empty `binaries`; the nodes check it against the version of their `orchester.prev` and report `Failed { "no previous binary for {v}" }` if it does not match.

Tests (write first, `fold::tests`):

- `an_upgrade_needs_the_upgrade_right`.
- `an_older_version_is_refused_unless_it_is_a_rollback`.
- `a_rollback_must_name_an_earlier_upgrade`.
- `the_first_upgrade_can_be_rolled_back_with_empty_binaries`.

---

### D12.2

**Binaries into the cluster's blob store.**

Steps:

1. Append `ControlRequest::AddBlob { path: String }` → `ControlResponse::BlobAdded { hash: [u8; 32], size: u64 }`: the daemon imports the file into its `iroh-blobs` store (`blobs.add_path`) and tags it so it is not garbage-collected while an upgrade names it. The path must be inside the data directory's `incoming/` folder (created 0700); the file is removed after import.
2. Hidden `orchester blob add --local --file -`: streams stdin into `<data dir>/incoming/<random>`, then sends `AddBlob`, prints the hex hash.
3. `cluster upgrade --version <v> --binary <target>=<path> [--binary …]` (plus `TargetArgs`, signing args): for each binary, compute blake3 locally, stream it to a node (`ssh … orchester blob add --local --file -`), compare the returned hash, then sign and submit `Upgrade`. Over iroh there is no blob upload in v1: `cluster upgrade --iroh` fails with "cluster upgrade needs SSH access to one node (--via or the cluster file); --iroh cannot upload binaries yet". `AddBlob` is served only on the control socket, never over iroh (see "Control requests over iroh" in Part III). `--rollback` signs an upgrade to the previous version with `rollback: true` (the hashes are those of that earlier upgrade).

4. `cluster upgrade --status` (first version): prints the snapshot's current upgrade, `Target version {v} ({n} binaries)` or `No upgrade published`. D12.4 adds each node's state below it. Needs `ControlRequest::Upgrade` → `ControlResponse::Upgrade { upgrade: Option<types::UpgradeEntry { version, targets: Vec<String>, rollback } > }`, appended.
5. The e2e builder (`crates/e2e/docker/builder`) also builds a second binary with `ORCHESTER_VERSION=99.0.0` into the target volume as `orchester-99` (D12.4 uses it to roll out).

Tests (write first):

- `cluster::tests::parses_binaries_as_target_and_path`.
- e2e `crates/e2e/tests/upgrade.rs` `upgrade_publishes_the_binary` — `cluster upgrade --version 99.0.0 --binary x86_64-unknown-linux-gnu=/target/…/orchester-99` succeeds; `cluster upgrade --status` lists version 99.0.0 as the target.

---

### D12.3

**Nodes upgrade one at a time.**

Steps:

1. Node report `version/<id>` (Q10): `VersionReport { node_id, version: String, target: String, state: UpgradeState }` with `UpgradeState { Running, Downloading, Restarting, Failed { reason: String } }`, written at start and on every state change.
2. Order: nodes upgrade in `rendezvous_order(upgrade op hash, members)`. A node starts when every node before it reports the target version (or is `Dead`, or is not a member any more), and it sees a majority.
3. Steps on the node (`crates/daemon/src/upgrade.rs`): refuse if the target version is lower than `VERSION` and the operation is not a rollback ("Refusing to downgrade from {VERSION} to {v}"); find the binary for `TARGET` (none: report `Failed { "no binary for {target}" }`); download the blob from any member (`iroh-blobs` downloader), verify size and hash; write `orchester.new` (0755); run `orchester.new self-check` (D12.4) with a 30 s timeout; on success rename the running binary to `orchester.prev` and `orchester.new` over it, report `Restarting`, and exit with status 75 so systemd (`Restart=on-failure`, `crates/orchester/src/init/service.rs`) starts the new binary.
4. The node keeps `orchester.prev` until every member reports the target version, then deletes it.
5. e2e: today every machine runs `/usr/local/bin/orchester`, a symlink (`crates/e2e/docker/Dockerfile`) to `/target/e2e/orchester` in the volume `orchester-e2e-target`, which all machines of all e2e clusters share (`compose.yaml`, `--test-threads 4`). `current_exe()` resolves the symlink, so step 3 would swap the binary of every machine in every running cluster. Change the image and the entrypoints so each machine runs its own copy: drop the symlink from the `Dockerfile`, and have `node-entrypoint` and `admin-entrypoint` run `[ -e /usr/local/bin/orchester ] || install -m 0755 /target/e2e/orchester /usr/local/bin/orchester` before anything else (only when missing, so an upgraded binary survives a machine restart, D9.5). Coverage profiles still land in `/target` through `LLVM_PROFILE_FILE`. `just e2e` must stay green.

Tests (write first):

- `upgrade::tests::waits_for_the_nodes_before_it` (pure decision function `fn may_start(order, reports, liveness, own) -> bool`).
- `upgrade::tests::refuses_a_downgrade_without_rollback`.
- `upgrade::tests::a_corrupt_blob_is_not_installed` (hash mismatch → `Failed`, no file swap; use a temp dir as the binary dir).

---

### D12.4

**Self-check and rollback.**

Steps:

1. Hidden `orchester self-check`: prints `VERSION` and `TARGET`, opens nothing exclusive (the daemon holds `redb`), checks it can parse the config and reach the control socket of the running daemon, exits 0.
2. After a restart into a new binary, the daemon has 60 s to start, finish its first sync with a member and report `Running` at the new version. If startup fails within that time (the `run_until` future errors) and `orchester.prev` exists and is a different version, the daemon swaps `orchester.prev` back, reports `Failed { reason }` (if it got far enough to write) and exits 75, so the old binary comes back. A marker file `<data dir>/upgrade-attempt` (version + start time) tells the next start that it is a fresh upgrade.
3. A failed node blocks the rollout: the nodes after it wait (D12.3 rule 2). `cluster upgrade --status` (D12.2) adds a table `NODE  VERSION  STATE` from the `version/` reports (append `ControlRequest::UpgradeStatus` → `ControlResponse::UpgradeStatus { nodes: Vec<types::VersionEntry> }`); `--rollback` is how the admin gets out.
4. Nothing to add for restarts: the user unit has `Restart=on-failure` and the e2e node entrypoint already restarts the daemon after any non-zero exit, 75 included.

Tests (write first):

- `upgrade::tests::a_failed_start_restores_the_previous_binary` — with a temp binary dir and a marker, the start-failure path swaps the files back.
- e2e `crates/e2e/tests/upgrade.rs` `an_upgrade_rolls_through_all_nodes` — publish the `orchester-99` binary from D12.2; 3 nodes upgrade to it; `cluster upgrade --status` eventually shows `99.0.0` on all; `nodes` still lists all three.
- e2e `a_binary_that_fails_its_self_check_is_not_installed` — upgrade to a file that is not a valid binary (but whose hash matches what was published): the first node reports `Failed`, the others stay on the old version.

---

## D14 — Power management

§19 (decided in detail). Depends on D3, D9, D8 (triggers),
D11 (DNS trigger), Q10, Q19. Suspend, wake and the power report come first
(D14.1–D14.3); policy and triggers after.

e2e containers cannot suspend: e2e daemons run with fakes when
`ORCHESTER_FAKE_POWER=<dir>` is set (the fake writes `suspended`/`woken`
marker files into `<dir>` and reports what a real machine would).

---

### D14.1

**`PowerControl` and `Waker`, with the magic packet.**

Steps:

1. `crates/types/src/power.rs` (exported): `PowerReport { node_id: [u8; 32], state: PowerState { Awake, Asleep }, since_ms: u64, mac: Option<[u8; 6]>, interface: Option<String>, wol_armed: bool, subnets: Vec<(Ipv4Addr, u8)> }`; traits
   ```rust
   pub trait PowerControl: Send + Sync + 'static {
       fn suspend(&self) -> BoxFuture<'_, Result<(), PowerError>>;
       fn hibernate(&self) -> BoxFuture<'_, Result<(), PowerError>>;
       fn can_suspend(&self) -> BoxFuture<'_, Result<bool, PowerError>>;
       fn hold_delay_inhibitor(&self) -> BoxFuture<'_, Result<InhibitorGuard, PowerError>>;
       fn sleep_signals(&self) -> BoxFuture<'_, Result<SleepSignals /* Stream<Item = bool> of PrepareForSleep */, PowerError>>;
   }
   pub trait Waker: Send + Sync + 'static {
       fn wake<'a>(&'a self, target: &'a PowerReport) -> BoxFuture<'a, Result<(), PowerError>>;
   }
   ```
   `BoxFuture` is `futures_core::future::BoxFuture`, as in `ContainerRuntime` since D7.4: the daemon picks `LogindPower` or `MarkerPower` at runtime and keeps them in the `Node` handle as `Arc<dyn PowerControl>` / `Arc<dyn Waker>`.
2. `crates/daemon/src/power/magic.rs`: `pub(crate) fn magic_packet(mac: [u8; 6]) -> [u8; 102]` (6 × `0xFF`, then the MAC 16 times) and `MagicPacketWaker` sending it as UDP broadcast to port 9 on the interface whose subnet contains one of the target's subnets (`SO_BROADCAST`).
3. `crates/daemon/src/power/logind.rs`: `LogindPower` over `zbus` (`cargo add -p daemon zbus`): `org.freedesktop.login1.Manager.Suspend(false)`, `Hibernate(false)`, `CanSuspend`, `Inhibit("sleep", "orchester", "report power state", "delay")`, signal `PrepareForSleep`.
4. `testkit::FakePower` and `testkit::FakeWaker` recording calls; `daemon::power::fake::MarkerPower` for `ORCHESTER_FAKE_POWER`.

Tests (write first):

- `power::magic::tests::the_packet_is_six_ff_and_sixteen_macs`.
- `power::magic::tests::picks_the_interface_on_the_targets_subnet` (pure helper taking interface list and target subnets).

---

### D14.2

**The power report.**

Steps:

1. Node report `power/<id>` (Q10) with `PowerReport`; MAC and interface from `/sys/class/net/<if>/address` of the interface carrying the default route, `wol_armed` from `ethtool`-free reading of `/sys/class/net/<if>/device/power/wakeup` (`enabled`), subnets from the interface addresses.
2. The daemon holds a delay inhibitor (when logind is not reachable over D-Bus, as in the e2e machines and CI, it logs one `info` line and runs without one); on `PrepareForSleep(true)` it writes `Asleep` and releases the inhibitor; on `PrepareForSleep(false)` it writes `Awake` and takes a new one. Each suspend/resume is logged with reason and duration.
3. D9 liveness: an `Asleep` node is neither suspect nor dead (`Tracker` gets the power reports) until a wake was sent and it did not report `Awake` within 60 s.

Tests (write first):

- `health::tests::an_asleep_node_is_not_suspect_until_a_wake_fails`.
- `power::tests::prepare_for_sleep_writes_asleep_then_awake` (with `FakePower` signals).

---

### D14.3

**`cluster.rhai` and `orchester cluster apply`.**

Steps:

1. `crates/compose`: `pub fn evaluate_cluster(file: &Path) -> Result<ClusterConfig, Vec<ComposeError>>` — the same sandboxed engine with constructors `node(#{ name | id, power })` and `power(#{ enabled, idle_timeout, mode })` and the static module `PowerMode::{Suspend, Hibernate}`; every top-level `node(..)` value is a section. `types::ClusterConfig { nodes: Vec<NodeSection> }`, `NodeSection { selector: NodeSelector { Name(String), Id(String) }, power: PowerPolicy { enabled: bool /* false */, idle_timeout_secs: u64 /* 1800, from humantime */, mode: PowerMode /* Suspend */ } }`. `wake_hook` is not a field (unknown field error).
2. Append `Operation::ApplyClusterConfig { config: ClusterConfig, seq: u64 }` (right `cluster-config`, cluster-wide scope); `ObjectKey` appends `ClusterConfig`; `Snapshot` appends `cluster_config`.
3. `orchester cluster apply <file>` (signing + `TargetArgs`).
4. At start and when the cluster config changes, a node whose section enables power warns when its power report (D14.2) has `wol_armed` false or `can_suspend` false.
5. `config.toml` gains `[power] wake_hook = "<command>"` (`crates/config`), never read from the cluster file.

Tests (write first):

- `compose` `tests/cluster.rs` `a_cluster_file_defines_power_per_node`, `wake_hook_is_refused_in_the_cluster_file`, `defaults_are_disabled_thirty_minutes_suspend`.
- e2e `crates/e2e/tests/power.rs` `cluster_apply_records_the_config` — after `cluster apply`, a new `orchester cluster show [--via|--local|--iroh]` prints the applied config, one line per node section: `{selector}  power {on|off}  idle {humantime}  {suspend|hibernate}` (append `ControlRequest::ClusterConfig` → `ControlResponse::ClusterConfig { config: Option<types::ClusterConfig> }`). The `POWER` column of `nodes` belongs to D14.5 and shows the power state, not the policy.

---

### D14.4

**Idle nodes suspend; one keeper per island stays awake.**

Steps:

1. Pure `crates/daemon/src/power/policy.rs`: `pub(crate) fn decide(input: &PolicyInput) -> Decision { StayAwake(reason), Suspend }` with `PolicyInput { policy: PowerPolicy, idle_since: Option<Duration>, own_work: bool, inhibitors_or_sessions: bool, holding_containers: bool, island: Vec<(PublicKey, Vec<(Ipv4Addr, u8)>, PowerState, Liveness)>, own_subnets: Vec<(Ipv4Addr, u8)>, own: PublicKey, has_wake_hook: bool }`. Rules from §19: disabled → awake; keepers are per subnet: for each subnet a node reports (`(network address, prefix_len)`, encoded as the bytes of the address followed by the prefix length), the keeper is the awake member on that subnet with the highest `rendezvous_order(subnet bytes, members on it)`; `island` lists the members that share at least one subnet with us, with their subnets. A node that is the keeper of any of its subnets never sleeps; others only if the keeper of every one of their subnets is awake and reachable (`Alive`). (Preferring nodes that run a member relay waits for D2.5.) alone in the island → never unless `has_wake_hook`; anything holding the node (containers per `AwakeWhen`, own work, inhibitors, sessions) → awake.
2. `ContainerSpec::power` (added in D3.1, Q20) decides what holds the node: `None` or `AwakeWhen::Running` → any running replica holds it; `AwakeWhen::Busy { busy_check }` → only while the check command (run in the container through a new appended `HelperRequest::Exec { id, command }`, exit 0 = busy) says busy, or without a check, while the container's CPU is above 5 % or it has open connections on its ports.
3. A task checks every 30 s and suspends through `PowerControl` when `decide` says so for `idle_timeout`.

Tests (write first, `power::policy::tests`):

- `the_keeper_never_suspends`.
- `a_node_alone_in_its_island_needs_a_wake_hook`.
- `a_running_container_holds_the_node_by_default`.
- `a_busy_only_container_lets_an_idle_node_sleep`.
- `nobody_sleeps_while_the_keeper_is_unreachable`.

---

### D14.5

**Waking nodes.**

Steps:

1. Append `ControlRequest::WakeNode { node: [u8; 32] }` / `ControlResponse::WakeSent`; members on the target's subnet send the magic packet (or run `wake_hook` with the target's id and MAC in env vars `ORCHESTER_WAKE_NODE`, `ORCHESTER_WAKE_MAC`); the request is relayed on `Topic::Health` as `HealthMessage::Wake { node }` (appended) so a member on the right subnet acts.
2. Triggers: `orchester node wake <id>`; an owner (D8.4) whose replica can only go to an asleep node (pin, or not enough awake capacity) wakes it and waits; a DNS lookup (D11) of a name whose replicas all sit on asleep nodes wakes one; members send a check wake to a node asleep longer than 24 h, and mark it suspect if it does not report back.
3. `orchester node sleep <id> [--force]`: the admin signs a `SleepClaims { cluster_id, node: [u8; 32], force: bool, expires_at: u64 /* now + 60 s */ }` statement (namespace `orchester-sleep`) as a `Statement<SleepClaims>` (D4.8: root-signed, or endorsed by a delegated key whose token grants `nodes` for all spaces), sends it to one node (`ControlRequest::SleepNode { statement: Vec<u8> }` → `ControlResponse::SleepSent`, appended), which relays it on `Topic::Health` as `HealthMessage::Sleep { statement: Vec<u8> }` (appended). The target verifies the statement as a new action (D4.8: current root key, the snapshot's revocation ids; signature, right, cluster id, itself as `node`, `expires_at` not passed by its own clock and at most 5 min ahead) and drops it otherwise, so a member node cannot put another node to sleep on its own. A valid request suspends if `decide` allows it, ignoring containers with `force` but never its own work. Waking needs no statement: an unauthenticated wake costs only power.
4. `orchester nodes` gets the `POWER` column (`awake`, `asleep 2h`, `-`).

Tests (write first):

- `power::tests::a_wake_request_is_sent_by_a_member_on_the_same_subnet`.
- `power::tests::a_node_asleep_for_a_day_gets_a_check_wake`.
- `power::tests::a_sleep_request_without_a_valid_statement_is_ignored` — unsigned, signed by a key without `nodes`, for another node, or expired: the fake records no suspend.
- e2e `crates/e2e/tests/power.rs` `node_sleep_then_wake_with_the_fake` — `ORCHESTER_FAKE_POWER` set in the e2e compose environment; `node sleep node2` → node2's fake writes `suspended` and `nodes` shows `asleep`; `node wake node2` → `woken`, `awake`.
- e2e `an_idle_node_suspends_and_the_keeper_stays_awake` — cluster config with `idle_timeout: "10s"` for all; the island keeper stays awake, the others suspend (fake), and deploying a container pinned to a sleeping node wakes it.

---

## D19 — orchester-os, the node image

§27. Depends on everything up to D14 (it builds on PR 8's state of the code).

After D19 a server becomes a node by flashing an image and approving it, and
the cluster keeps its system packages up to date by itself.

### Shared definitions (D19)

- **`nix/`**: `nix/nixpkgs.nix` pins nixpkgs (`fetchTarball` with `url` of a `releases.nixos.org/nixos/26.11/…/nixexprs.tar.xz` and `sha256`; no flake, because this repository has SHA-256 object ids). `nix/default.nix` returns an attribute set: `orchester` (the binary), `image` (the disk image), `system-parts` (what an update needs: store, store-verity, UKI) and `tests.<name>`, one per file `nix/tests/<name>.nix`, with `tests.recurseForDerivations = true` so that `just os-test` builds all of them. The system's modules are in `nix/os/`.
- **Image tests** are NixOS VM tests. `just os-test [name]` runs one or all of them; CI's `os` job runs all. A task names its image test as `test -s nix/tests/<name>.nix` next to `just os-test <name>`. Write it first and watch it fail; `scripts/done-when --red` cannot check that, so put the failing output into the PR. Without KVM the tests run slowly in emulation; CI has KVM.
- **OS version**: `nix/os/version`, semver, on its own track. The image exports it as `IMAGE_VERSION` in `/etc/os-release`.
- **Managed**: `AppConfig::managed` (`ORCHESTER_MANAGED=true`, default false), set by the image's units: this machine's services come from the image.
- **Users and paths**: user and group `orchester`, uid and gid 900; `ORCHESTER_DATA_DIR=/var/lib/orchester/data`; `/var/lib/orchester/seed.toml` (0600, `orchester`); `/var/lib/orchester-os/` (root) for what the setup keeps between boots.
- **Release manifest** (`crates/helper/src/release.rs`, since the helper, the daemon and the CLI all check it): `OsManifest { version: String, target: String, released_at: u64, security: bool, image: OsFile, store: OsFile, verity: OsFile, uki: OsFile, roothash: [u8; 32] }`, `OsFile { name: String, hash: [u8; 32] /* blake3 */, size: u64 }`. `SignedManifest { manifest: Vec<u8> /* postcard */, signature: String /* PEM sshsig, namespace orchester-os-release */ }` with `verify(&self, key: &PublicKey) -> anyhow::Result<OsManifest>`. The release public key is `crates/helper/src/release.pub`; `ORCHESTER_RELEASE_KEY` replaces it at build time (`option_env!`) for the tests.

---

### S5

**Spike: encrypted state, A/B slots and boot counting.**

Questions to answer in `docs/findings/S5.md`, in QEMU with OVMF and `swtpm`:

1. **State partition.** Can a oneshot unit in stage 2, ordered before `var.mount`, create and open the `state` partition with `systemd-repart` and mount it at `/var`? Which units write to `/var` before that, and does journald move over? The system has a tmpfs root, so `systemd-repart` needs its device named.
2. **TPM.** Which PCRs should the LUKS key be bound to so that an update still opens the partition: a signed PCR 11 policy (`ukify --pcr-private-key`), with or without PCR 7? What happens with no TPM; can one definition cover both, or does the setup choose between two?
3. **Slots.** The verity generator finds the partitions by the root hash in the UKI. Confirm that writing `store` and `store-verity` to two unused partitions, setting their partition UUIDs to the two halves of the root hash, and copying the UKI to the ESP as `orchester-os_<version>+3.efi` is all an update needs. Which crate or tool sets the partition UUID on a disk in use?
4. **Boot counting.** Does systemd-boot count the tries down, does `systemd-bless-boot` mark the version good after `boot-complete.target`, and does it boot the old UKI after three failures? Does `ConditionPathExists=/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f` tell a boot that is still being counted from an ordinary one?
5. **Installing.** Can the running system copy its own `store`, `store-verity` and ESP to an empty disk (`CopyBlocks=auto`, `bootctl install`), and does the firmware then boot that disk with the stick still plugged in (`BootNext`)?
6. **Secure Boot.** Does systemd-boot enrol keys from the ESP by itself when the firmware is in setup mode, and do a UKI and a systemd-boot signed at build time then start?

Proof: `spikes/s5/` with the Nix files and the commands; paste the output.

---

### D19.1

**Build and boot the image.**

The probe's findings are the starting point:
`profiles/image-based-appliance.nix`, `profiles/bashless.nix` and
`image/repart.nix` with `verityStore.enable`; `environment.usrbinenv = null`,
because creating `/usr/bin` on the read-only `/usr` stops the boot;
containerd as a unit of our own with `runc` in its path, because the NixOS
module needs iptables.

Steps:

1. `nix/nixpkgs.nix` and `nix/default.nix` as above. `orchester`: `rustPlatform.buildRustPackage` with `cargoLock.lockFile = ../Cargo.lock`, `protobuf` as a native build input, `doCheck = false` (CI's `check` job runs the tests). nixpkgs 26.11 has Rust 1.99, the workspace 1.100; if the code needs the newer one, that is a question.
2. `nix/os/image.nix`: partitions of §27 with ESP 512 MiB, `store` and `store-verity` minimized (erofs, `-zzstd`), `seed` (vfat, 16 MiB, empty). The second slot and `state` are created on the server (D19.6). Room stays behind `store` (`PaddingMinBytes`), so that the slot can grow there. The image's own UKI has no tries: on a stick they would count down with every start.
3. `nix/os/system.nix`: networkd with DHCP and IPv6 autoconfiguration on every wired interface, resolved, timesyncd; an nftables rule set of our own that drops incoming traffic except the ports of §27; no getty; kernel modules for common server disks and NICs plus `wireguard`, `tun`, `veth`, `overlay`, `nf_tables`; `security.lockKernelModules` once they are loaded; redistributable firmware for NICs only; `systemd.machine_id=firmware` on the kernel command line; `emergency.service` restarts the machine, in the initrd too, because boot counting needs a restart and nobody can log in.
4. `nix/tests/boot.nix`.

Image test `boot`: the image reaches `multi-user.target` with no failed unit; `/usr` is a verity device; writing to `/nix/store` and `/usr` fails; containerd answers; no listening TCP port but orchester's; the system closure has no path matching `bash`, `perl`, `python` or `openssh`.

Put the size of `system-parts` into the PR; above 600 MiB is a question.

---

### D19.2

**orchester as a system service.**

Steps:

1. `AppConfig::managed` (`crates/config/src/lib.rs`, pattern: `relay`), environment `ORCHESTER_MANAGED`. `init::finish_setup` (`crates/orchester/src/init/mod.rs`) skips the user service and the helper installation when it is set. `cluster upgrade`'s follower (`daemon::upgrade::run`) is not started either.
2. `HelperConfig` (`crates/helper/src/config.rs`) appends `ip: Option<PathBuf>` with `#[serde(default)]`; `helper::net::ip` uses it before `IP_PATHS`. Only root can write `helper.toml`, so the rule "no command by a name from `PATH`" stays.
3. `nix/os/orchester.nix`: `/etc/orchester/helper.toml` (user, uid, `ip`), `orchester-helper.service` (root, after containerd), `orchester.service` (user `orchester`, `ORCHESTER_MANAGED=true`, `StateDirectory=orchester`, `NoNewPrivileges`, `ProtectSystem=strict`, `Restart=on-failure`), started only when `/var/lib/orchester/data/data.db` exists.
4. polkit with one rule: user `orchester` may use `org.freedesktop.login1.*` suspend, hibernate and inhibit actions (§19).

Tests (write first):

- `orchester init::tests::a_managed_machine_registers_no_service`.
- `helper config::tests::the_ip_path_is_optional`.
- Image test `container`: a node made with `orchester init` in the test runs the test image from a registry in a second VM, the container has an overlay address, and the daemon logs no missing `ip` and no refused logind.

---

### D19.3

**Enrolment claims and the enrol protocol.**

Steps:

1. New `crates/daemon/src/enroll.rs`, pattern `join.rs`. `EnrolClaims { cluster_id: ClusterId, enrol_key: [u8; 32], name: String, expires_at: u64 }`, namespace `orchester-enrol`, `Endorsable`; carried as `Statement<EnrolClaims>` and checked with the right `join`, the current root key and the revoked ids. At most `MAX_TOKEN_VALIDITY` ahead, like join tokens. `name` follows the rules of a host name label (1–63 of `a-z0-9-`, no `-` at the ends).
2. ALPN `orchester/enroll/0`, added to the open protocols of `MembershipGate::new`. One request and one response per connection, at most 64 KiB, `ConnectionLimit` and `REQUEST_TIMEOUT` like join. `EnrolRequest { statement: Vec<u8>, proof: Vec<u8> }`: `proof` is the enrolment key's Ed25519 signature over `"orchester-enrol-proof" || cluster_id || node_id`, with the node id the connection authenticated. `EnrolResponse { Waiting, Approved { token: String }, Rejected { reason: String } }`.
3. A valid request is stored in the registry as `pending/<node id>` = `PendingNode { node_id, statement, proof, since }`. Any member writes it; it counts only if the statement and the proof verify, it has not expired, and the node is neither a member nor removed. A member stores at most 4 node ids per enrolment key and 64 in all, and answers `Rejected` beyond that. Expired entries of its own a member deletes.
4. If the node is a member by now, the response is `Approved` with its join token from `members/<id>` as `AnyJoinToken` text; a delegated token gets the current root key added.
5. `ControlRequest::PendingNodes` → `ControlResponse::PendingNodes { nodes: Vec<types::PendingEntry { node_id, name, enrol_key, since, expires_at, conflict: bool }> }`; `conflict` is set when two node ids show one enrolment key. `ControlRequest::AdmitNode { token: String }` → `ControlResponse::NodeAdmitted { node_id }`: `verify_join` with the current root key, then `NodeRegistry::admit` or `admit_endorsed`. A conflicting enrolment key is refused ("Two machines used this image; write a new one"). Over iroh both need any valid session; the token carries its own signature.

Tests (write first, `daemon enroll::tests`):

- `a_valid_request_is_pending_and_not_a_member`.
- `rejects_claims_not_signed_by_the_root_key`.
- `rejects_expired_claims_and_claims_valid_for_too_long`.
- `rejects_a_proof_made_for_another_node`.
- `two_nodes_with_one_enrolment_key_are_a_conflict`.
- `a_fifth_node_id_for_one_key_is_rejected`.
- `testkit` `an_admitted_node_gets_its_token_and_joins` (`crates/testkit/tests/enroll.rs`).

---

### D19.4

**`node pending` and `node approve`.**

Steps:

1. `NodeCommand` (`crates/orchester/src/node.rs`) gains `Pending` and `Approve { node: String }`, both with `TargetArgs` (SSH, `--local`, `--iroh`), pattern `Drain`. `pending` prints `NAME  NODE ID  WAITING  EXPIRES` and marks conflicts.
2. `approve` takes a name or a node id prefix of at least 8 characters. It refuses no match, several matches, and a conflict; prints the node id; signs a join token (`token::sign`, root key or a delegated key with `join`); sends `AdmitNode`.
3. It then waits up to 60 s for the node in `NodeStatus` and adds it to the cluster file with its first reported address and no `ssh`. Commands over SSH already skip nodes without one; `logs` names `--iroh` in its error for them.
4. `orchester image write --wait` (D19.5's command): after writing, poll `PendingNodes` for this image's enrolment key, then approve as above; on a conflict or when the claims expire it stops with an error.

Tests (write first):

- `orchester node::tests::approve_refuses_an_ambiguous_name`.
- `orchester node::tests::approve_refuses_a_conflict`.
- e2e `crates/e2e/tests/enroll.rs` `an_approved_machine_becomes_a_member`: a machine without a cluster runs the hidden `orchester os enroll --seed <file>` (D19.5), `node pending` lists it, `nodes` does not; after `node approve` it is a member.

---

### D19.5

**`orchester image write`.**

Steps:

1. `daemon::enroll::Seed`, TOML: `cluster_id`, `root_key`, `name`, `peers` (as `Peer`), `enrol_secret`, `statement`, optional `network { address, gateway, dns }`, `disk`, `require_tpm`, `require_secure_boot`.
2. The release manifest as in the shared definitions (`crates/helper/src/release.rs`; `helper` gets `ssh-key` and `blake3`). Until D19.11 `release.pub` holds a throwaway key whose private half is in `nix/tests/keys/`.
3. Hidden `orchester os enroll --seed <file>`: opens the database, creates the node key, asks each peer in turn every 5 s, and on `Approved` checks that the token's root key and cluster are the seed's, calls `join_cluster` and deletes the seed. `Rejected` is logged and retried every 60 s until the claims expire. The image runs it as `orchester-enroll.service` before `orchester.service`, if the seed exists.
4. `crates/orchester/src/image.rs`: `orchester image write [DEVICE | --out <file>] --name <name> [--expires 24h] [--peer …] [--ip <addr/prefix> --gateway <ip> --dns <ip>] [--disk <id>] [--require-tpm] [--require-secure-boot] [--image <file> --manifest <file>] [--source <url>]`. Without `--image` it fetches `os-manifest` and the image from `--source` (default this repository's latest release). It checks the manifest's signature and the image's hash before it writes anything.
5. `DEVICE` works on Linux only: refuse a mounted device and one that holds the running system, show model and size, and ask before overwriting (`--yes` skips it). Elsewhere say to use `--out`.
6. The seed goes into the partition labelled `seed` as `seed.toml`. Only writing to a device needs root.

Dependencies: `gpt`, `fatfs`, `reqwest` (already in `Cargo.lock`).

Tests (write first):

- `orchester image::tests::the_seed_can_be_read_back_from_the_image` — with a small disk image built in the test.
- `orchester image::tests::refuses_an_image_that_does_not_match_its_manifest`.
- `helper release::tests::refuses_a_manifest_signed_by_another_key`.
- `daemon enroll::tests::refuses_a_token_of_another_root_key`.
- `daemon enroll::tests::the_seed_is_deleted_after_joining`.

---

### D19.6

**First start: disk, encryption, seed.**

Adjusted to what S5 found (`docs/findings/S5.md`).

Steps:

1. Hidden `orchester os setup` (`crates/orchester/src/os/setup.rs`), a root oneshot before `var.mount`. A pure `fn decide(input: &SetupInput) -> Decision` picks one of:
   - *Open*: this disk has a `state` partition: open and mount it.
   - *Prepare*: started from an internal disk without one (a VPS, or a disk flashed directly): create the second slot and `state`.
   - *Install*: started from a removable disk with a seed: copy the system and the seed to the target disk, wipe the stick's seed, set the boot entry, restart.
   - *Hand over*: started from a stick without a seed, and an internal disk holds orchester-os: boot that one.
   - *Refuse*: anything else; the reason goes to the console and the setup stops.

   The disk it works on is the one whose ESP was started: the EFI variable `LoaderDevicePartUUID` holds that partition's UUID. A stick and the disk it installed have the same store UUIDs, so a udev rule in the initrd lets only the started disk offer its store (`ID_PART_GPT_AUTO_ROOT_DISK`, see `spikes/s5/default.nix`).
2. The target of *Install* is the seed's `disk`, else the only internal disk without a partition table or file system. Two such disks, or none, refuse. With `disk` set the disk is overwritten: naming it was the approval.
3. Copy the seed to `/var/lib/orchester/seed.toml`, sync, then overwrite the whole seed partition with zeros.
4. The host name is the seed's `name`, a static network goes to `/run/systemd/network/`; both are kept in `/var/lib/orchester-os/` and set again on each boot.
5. `state` is LUKS2, made by `systemd-repart` and opened by `systemd-cryptsetup`:
   - With a TPM its key is bound to the signed PCR 11 policy of the phase `enter-initrd:leave-initrd`, and to PCR 7 only when Secure Boot is on. This needs `boot.initrd.systemd.tpm2.pcrphases.enable`, `systemd.tpm2.pcrphases.enable` and systemd's `20-systemd-stub.conf` in the initrd. Until D19.9 the policy is signed with a throwaway key from `nix/tests/keys/`.
   - The setup uses the TPM only if the EFI variable `StubPcrKernelImage` exists: a firmware that does not know its TPM measured nothing, although `/dev/tpmrm0` is there.
   - Without a TPM the key is empty. That protects nothing and only keeps one layout, so the setup says on the console that the node is not encrypted, and `orchester nodes` shows it (D19.8).
6. `/var` is a `systemd.mounts` unit, not a `fileSystems` entry (those are mounted in the initrd). Its device unit has `JobRunningTimeoutSec=infinity`, since installing takes longer than 90 s.
7. *Install* copies both store partitions with `CopyBlocks`, sets their UUIDs from `usrhash=`, uses `--seed=random` so the new ESP gets a UUID of its own, fills the ESP with `CopyFiles=/boot:/`, and makes the boot entry and `BootNext` with `efibootmgr`.
8. `require_tpm` and `require_secure_boot` refuse before anything is written.

Tests (write first, `orchester os::setup::tests`):

- `a_disk_with_data_is_never_chosen`.
- `two_empty_disks_need_a_name`.
- `a_stick_without_a_seed_hands_over`.
- `a_missing_tpm_refuses_when_it_is_required`.
- Image test `install`: a VM boots from a removable disk with a seed and an empty internal disk, restarts from the internal disk, is approved and becomes a member of a cluster in a second VM. The stick's seed partition is zeros, `state` is encrypted with the VM's TPM, and a second internal disk with a file system is unchanged.

---

### D19.7

**Update one node.**

Adjusted to what S5 found (`docs/findings/S5.md`).

Steps:

1. Append `HelperRequest::InstallSystem { manifest: Vec<u8> /* postcard SignedManifest */, dir: String }` and `HelperRequest::SystemStatus`, `HelperRequest::RestartSystem`; responses `Done` and an appended `HelperResponse::SystemStatus { version: String, other: Option<String>, counting: bool, tpm: bool, secure_boot: bool, encrypted: bool }`. On a machine that is not orchester-os they fail with "This machine does not run orchester-os".
2. `InstallSystem` (`crates/helper/src/system.rs`): verify the manifest with the built-in release key; refuse another target and a version that is not newer than the running one; open the files in `dir` without following links; write `store` and `store-verity` to the inactive slot, hashing what is written; set the partition UUIDs from `roothash` with the crate `gpt` (the first half is `store`'s, the second `store-verity`'s; the kernel keeps the old ones until the restart, which does no harm); only when every hash matches, copy the UKI to the ESP with three tries. A failure leaves the ESP as it was. The ESP keeps the running and the new UKI only.
3. `orchester os healthy` (hidden) succeeds when the control socket, the helper and containerd answer and another member is alive (or there is none). `orchester-healthy.service` runs it for up to 10 min, `RequiredBy=boot-complete.target`, only while the boot is being counted, and restarts the machine when it fails. Later boots never restart for an unreachable cluster.
4. `orchester os update --local --manifest <file> --dir <dir>` (hidden) does this on one node by hand, for the test and for recovery.

Tests (write first):

- `helper system::tests::refuses_an_older_version`.
- `helper system::tests::a_wrong_hash_leaves_the_boot_entries_alone` — with files in a temp dir as the slot and the ESP.
- Image test `update`: version 1 updates to version 2 and keeps its data and its membership; then to a version whose daemon does not start: after three tries version 2 runs again.

---

### D19.8

**The cluster updates itself.**

Steps:

1. Append `Operation::SetOsUpdates { policy: Option<OsUpdatePolicy>, seq: u64 }`, `OsUpdatePolicy { window: Option<(u16, u16)> /* minutes of the day, UTC */, soak_secs: u64, strict_window: bool, source: String }`; right `upgrade` for all spaces. `ObjectKey` appends `OsUpdates`, `Snapshot` appends `os_updates`; no anchor. CLI: `orchester cluster os-updates [--window 02:00-05:00] [--soak 24h] [--strict-window] [--source <url>] | --off | --status`.
2. `crates/daemon/src/os_update.rs`, started when managed. The checker is the first `Alive` orchester-os node in `rendezvous_order(b"os-releases", …)`. Every hour it fetches `os-manifest` from `source`, verifies it, writes `os-release/<version>` (the `SignedManifest`) to the registry, and downloads `store`, `verity` and `uki` into the blob store under a tag. The entry counts if the release key signed it.
3. The target is the highest version among the valid entries whose soak time is over: `released_at + soak_secs`, or for a security release `released_at + min(soak_secs, 2 h)`.
4. Each orchester-os node writes `os/<id>` = `OsReport { node_id, version, state: OsState, since: u64 /* unix seconds it runs this version without a restart */, tpm: bool, secure_boot: bool, encrypted: bool }`, `OsState { Running, Downloading, Draining, Installing, Restarting, Failed { reason } }`.
5. A node starts when it is in the window (a security release ignores the window unless `strict_window`), sees a majority, and every orchester-os node before it in `rendezvous_order(blake3(version), …)` runs the target or is `Dead`; reuse `upgrade::may_start`. The first node in the order is the trial: the second one also waits until the first has been `Alive` and `Running` at the target for 1 h, 30 min for a security release (`OsReport::since`), and a restart of the first starts that time again. A failed node stops the rollout until a newer release or `SetOsUpdates`.
6. It downloads the files from any member, then reports `Draining`: owners treat that like `NodeState::Draining`. When nothing movable runs on it any more, or after 10 min, it calls `InstallSystem`, reports `Restarting` and restarts. A replica that cannot move (pinned, no room) goes down for the restart.
7. `may_start` of D12 skips nodes with an `os/` report. `orchester nodes` gets an `OS` column: version, and `no tpm`, `no secure boot`, or the state if it is not `Running`; `-` for other nodes. A security release that a node has not installed 48 h after `released_at` shows as `security update overdue`, and the daemon logs a warning.

Tests (write first):

- `state fold::tests::os_updates_need_the_upgrade_right`.
- `daemon os_update::tests::a_release_waits_for_its_soak_time`.
- `daemon os_update::tests::a_security_release_skips_the_window_and_most_of_the_soak`.
- `daemon os_update::tests::the_second_node_waits_for_the_trial`.
- `daemon os_update::tests::nothing_starts_outside_the_window` — also a window across midnight.
- `daemon os_update::tests::nodes_update_one_at_a_time`.
- `daemon os_update::tests::an_unsigned_release_does_not_count`.
- `daemon scheduler::owner::tests::a_node_draining_for_an_update_keeps_no_movable_replica`.
- `daemon upgrade::tests::a_binary_upgrade_does_not_wait_for_os_nodes`.
- Image test `rollout`: three nodes and a web server with a release; all three reach it one after another, and a container with two replicas answers throughout.

---

### D19.9

**Secure Boot and signed PCR policy.**

Adjusted to what S5 found (`docs/findings/S5.md`).

Steps:

1. `nix/os/secure-boot.nix`: sign systemd-boot and the UKI with a db key, add the enrolment files to the ESP with `secure-boot-enroll force`, and sign the PCR 11 policy into the UKI. `db` also holds Microsoft's UEFI CA certificates, because the firmware of network and storage cards is signed with them and a server may not start without it. A loader signed by Microsoft can start then, but not open `state`: PCR 7 records which certificate vouched for the loader. The keys are build arguments that point outside the Nix store; `nix/tests/keys/` holds throwaway ones for the tests.
2. Signing is a step after the build, so the private keys never enter a derivation: `system-parts` is built unsigned, and `nix/sign.nix` builds a program that signs it with the key files it is given (`systemd-sbsign`, `ukify` with `SignKernel=false`). The NixOS module for Secure Boot signs inside the build, so it is not used.
3. Bind the LUKS key to the signed policy as S5 found, and to PCR 7 once Secure Boot is on.

Image test `secure-boot`: firmware in setup mode enrols the keys and starts the image; a loader signed with a second key in `db` starts but cannot open `state`; a UKI with a changed command line does not start; with Secure Boot off, that UKI starts but cannot open `state`.

---

### D19.10

**Looking after a node without SSH.**

Steps:

1. `ControlRequest::SystemLogs { unit: Option<String>, lines: u32 }` → `ControlResponse::SystemLogs { lines: Vec<String> }`, at most 1000 lines, from journald through an appended `HelperRequest::SystemLogs` that allows only the units `orchester`, `orchester-helper`, `orchester-enroll`, `containerd` and the kernel. Over iroh it needs the right `nodes` for all spaces. CLI: `orchester node journal <node> [--unit <u>] [--lines 200]`.
2. `orchester node reset <node>`: a statement `ResetClaims { cluster_id, node, expires_at }` (namespace `orchester-reset`, right `remove-node`), handled like `SleepClaims`. The node must be removed from the cluster first or in the same command. It destroys the LUKS header (or the file system) of `state` and powers off; the server needs a new image to come back.

Tests (write first):

- `helper system::tests::refuses_logs_of_other_units`.
- `daemon client::tests::system_logs_need_the_nodes_right`.
- `daemon reset::tests::a_reset_without_a_valid_statement_is_ignored`.
- Image test `reset`: `node journal` shows the daemon's log; after `node reset` the disk has no readable `state`.

---

### D19.11

**Release workflow (supervised).**

Not for an unsupervised agent: it changes `.github/` and needs keys only
Felix can create (release key, Secure Boot keys, PCR key). It replaces the
throwaway `release.pub` of D19.5; no image may be handed out before that.

Steps:

1. Felix creates three keys and keeps a copy of each offline: the release key, the Secure Boot keys and the key of the PCR 11 policy. **The PCR key must never get lost or be replaced at once:** the LUKS header on every node holds its public half, so after an update signed with another key no node opens `/var`. A new one is enrolled by a version still signed with the old one.
2. `.github/workflows/os-release.yml`: on a tag `os-v<version>`, build, sign (`nix/sign.nix`), run `just os-test`, and publish a GitHub release with `os-manifest`, the zstd-compressed image and the three `system-parts`. The keys are secrets of a protected environment that only this workflow can use; Felix approves each run.
3. `.github/workflows/os-packages.yml`, daily:
   - Build the last released tag with the newest `nixos-26.11-small` pin. That channel follows the same stable branch as `nixos-26.11`, but moves without waiting for desktop packages; our own image tests take the place of that wait. Never build from `main`, so no unreleased orchester code gets out this way.
   - Scan the closure of the last release and of the new build with `vulnix`. If the new build closes a CVE of CVSS 7 or higher, release it as a security release (`security: true`, the CVE ids in the release notes). Otherwise release once a week, and only if the closure changed.
   - Before releasing raise the patch version in `nix/os/version` and run all image tests. No approval is needed (Q81).
   - Open an issue assigned to `m1212e`, one per cause, when a build or test fails, when a CVE of CVSS 9 or higher has no fix in the branch for 3 days, and 30 days before the NixOS release loses support.
   - The keys are in two environments: one for `os-release.yml` with Felix as required reviewer, one without a reviewer that only this workflow on `main` can use.
4. Pin every action to a commit in both workflows; a changed action could otherwise read the keys.

Done when a node in a test cluster has installed a normal and a security release of the daily workflow by itself.

---

# Part V — Design questions Q1–Q20 and Felix's answers

All of Q1–Q20 were answered on 2026-12-20, and Parts I, III and IV
follow the answers; the D tasks are `todo` (except those
waiting for a spike's findings). The text below is kept as the record of
what was asked and decided.

## Q1 — all D phases — Phase order, and splitting D9

- Context: §23 lists D0–D14 "in rough order". Several phases need later ones: D0 sessions for CI should accept delegated keys (D4); placement owners (D8) need liveness from heartbeats (D9); self-healing (D9) needs placement (D8). D1 and D5 have no work left (D1's `orchester/peer/0` placeholder gets its first use in D8 `logs` forwarding only if needed, see Part IV, D8).
- Recommendation: build in this order: D3 → D4 → D0 → D2 → D9 part 1 (heartbeats, liveness, majority) → D7 → D8 → D6 → D9 part 2 (self-healing) → D10 → D13 → D11 → D12 → D14. D1 and D5 get no tasks. §23 would be updated to say so.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q2 — scope — What is v1, and what is deferred?

- Context: §23 says "Not yet phased: topology and islands (§9), volumes (§15), resource management (§18), proxy integration (§11)". §15 has no host path field on `VolumeSpec`; dynamic volumes are replicated block storage, a project of their own. §10 names `keys.rhai`/`secrets.rhai` without saying what they contain. §12 names a `ReadSecrets` capability, but an SSH agent cannot decrypt, so no CLI command could use it.
- Recommendation:
  - New phases after D14: **D15** proxy integration (Caddy admin API, Traefik HTTP provider, §11), **D16** static volumes (adds `host_path` to `VolumeSpec`, `HostAccess` only), **D17** live TUI data. Specs for these follow in a second design pass.
  - Deferred past v1: dynamic (replicated) volumes, the measured topology graph and islands (§9; v1 uses "same subnet" wherever §19 says "until islands exist"), automatic resource adjustment (§18; v1 applies `resources` as cgroup limits), learned scheduler weights and weight overrides in `compose.rhai` (v1 uses fixed weights), `keys.rhai` and `secrets.rhai`, the `ReadSecrets` capability, the podman runtime.
- Answer: (Felix, 2026-12-20) The recommendation, but dynamic (replicated) volumes are in v1 too, as their own phase after D16 (call it D18); it needs its own design pass. Everything else in the deferred list stays deferred.

## Q3 — D3 — Store operations in the node registry document?

- Context: §7 says operations live in iroh-docs under `ops/<blake3>`; it does not say which document. A second document needs a second ticket in the join protocol (`JoinResponse::Accepted` is a postcard struct variant; adding a field breaks old nodes) and a second first-sync.
- Options: (a) the registry document, under the prefix `ops/`; (b) a new state document, its ticket sent in a new appended `JoinResponse` variant.
- Recommendation: (a). One document, one sync, the R4 limits cover it, and the registry's rule "an entry counts only for its signature" already holds. The registry will grow with the operation log; compaction is deferred past v1.
- Answer: (Felix, 2026-12-20) (b): a separate state document, kept small by a retention policy ("e.g. the last 5 updates per entity or 1 year"). Worked out in Part III "Retention" and task D3.7: per-object sequence numbers instead of `supersedes` hashes, keep the last 5 versions and tombstones, drop conflicts/invalid after 30 days of cluster time. The ticket travels in a founder-written `state-doc` registry entry, so the join protocol stays unchanged.

## Q4 — D3 — The signed operation envelope

- Context: §7 sketches `SignedOperation { schema_version, payload, token, signer, signature, clock }` with a raw signature. Root and delegated keys are SSH keys in an agent, which signs `sshsig` best and gives domain separation for free.
- Recommendation:
  - `SignedOperation { schema_version: u16, payload: Vec<u8>, token: Vec<u8>, clock: Hlc, signature: String }`, where `signature` is a PEM `sshsig` in the new namespace `orchester-operation` over the postcard bytes of `(schema_version, payload, token, clock)`. The signer is the public key inside the `sshsig`, so there is no separate `signer` field. `token` is empty for the root key.
  - The operation hash is `blake3(postcard(SignedOperation))`; the entry key is `ops/<hex hash>`.
  - `Hlc { wall_ms: u64, logical: u32 }`, set by the signer's machine. Nodes never refuse an operation for its clock (validity must not depend on when a node saw it); a far-future clock only orders that operation last.
  - The fold lives in a new pure crate `crates/state` (no iroh, no tokio), so it is tested without a network.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q5 — D3 — Objects, versions and conflicts

- Context: §7 says every object carries a version and an operation names the version it replaces (`supersedes`), but not what an object is or what happens on a mismatch.
- Recommendation: objects are a deployment (keyed by its root space, the deployed directory's name), a pin (container path), a secret (secret path), a node's scheduling state (node id), the secrets key, the cluster config and the upgrade (singletons). An object's version is the hash of the operation that last changed it; `supersedes` is `None` to create. In `(clock, hash)` order, an operation whose `supersedes` is not the current version is a **conflict**: kept out of the fold and reported. The CLI reads the current version from a node before it signs, waits for the outcome and reports "changed by someone else, run again" on a conflict.
- Update after Q3: versions are now per-object sequence numbers (`seq`), not `supersedes` hashes, so old versions can be pruned (see Part III "Retention"). The question is whether that model and the conflict behaviour are right.
- Answer: Recommendation accepted with per-object sequence numbers (Felix, 2026-12-20).

## Q6 — D4 — Revocation and root key rotation: what stays valid?

- Context: §7 says a revocation has an "effective clock" and everything the key signed after it becomes invalid. But a thief with the key can backdate the clock, which the signer sets. §6 says after a rotation "every signature by the old key is refused" — that would also invalidate every deployment and secret the old root key signed.
- Recommendation: both statements carry a **keep list**: the hashes of the operations signed by the revoked (or old) key that stay valid, which the CLI fills from the current fold. Every other operation signed by that key, earlier or later, backdated or not, is invalid. Deterministic, and immune to backdating. A rotation (`RootRotation { cluster_id, sequence, new_key, members, keep }`) is signed by the old key and countersigned by the new key (proves the new key is in the agent, so a typo cannot lock the cluster out). CLI: `orchester root-key rotate --new-pubkey <file>`.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q7 — D4 — Rights of delegated keys, and the `keys` CLI

- Context: §7 names `Deploy` and `HostAccess`, §12 `ReadSecrets`; nothing lists the full set or the CLI flags.
- Recommendation: rights `deploy` (deploy, undeploy, redeploy), `host-access` (host ports, proxy backends, later host paths; only the root key can grant it, Biscuit attenuation cannot add rights), `secrets` (set and delete), `pin`, `nodes` (drain, cordon, wake, sleep). Not delegable: node removal, key management, root rotation, cluster config, upgrades. A token is scoped by space prefixes (a prefix `p` matches `p` and `p/…`) and expiry; expiry is judged against the operation's clock. A deploy replaces a whole root space, so deploying needs a scope that covers the root; keys scoped to a subspace are for secrets and pins. `orchester keys add <name> --pubkey <file> --allow deploy,pin --space my-app [--space …] [--expires 90d] [--out <file>]` signs the token with the root key and records a root-signed `RegisterKey` operation so `keys list` works; `keys revoke <name>` signs a revocation with a keep list (Q6). `keys add` without `--pubkey` takes the key from the agent (fixes the stub's help text).
- Answer: (Felix, 2026-12-20) Everything is delegable except root key rotation; with Biscuit kept, minting tokens (keys add/revoke) also stays with the root key, since a Biscuit cannot be handed to a new holder. Delegable rights: deploy, host-access, secrets, pin, nodes, join, remove-node, cluster-config, upgrade (overrides §20's root-only upgrades). Space-less operations need cluster-wide scope (--space '*'). New task D4.8 for delegated join tokens and removals.

## Q8 — D0 — Client protocol and flags, built after D4

- Context: §5 specifies a root-signed `Signed<SessionClaims>`. A CI runner should not hold the root key.
- Recommendation: build D0 after D4. A session is `Session { claims: SessionClaims { cluster_id, client_id, expires_at }, token, signature }` (namespace `orchester-session`), signed by the root key or by a delegated key with its Biscuit token; sessions live at most 1 h. On `orchester/client/0` (open in the gate) the client sends the session on the first stream, then one `ControlRequest` / `ControlResponse` per stream, the same enums as the control socket. CLI: `--iroh` on every command that takes `--via`/`--local` (dial the nodes of the cluster file over iroh instead of SSH), and a global `--identity <file>` / `ORCHESTER_IDENTITY` (sign with an OpenSSH private key file instead of the agent).
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q9 — D2 — Gossip messages

- Context: iroh-gossip tells only which neighbour delivered a message, not who wrote it.
- Recommendation: every gossip message is `GossipEnvelope { sender: [u8; 32], sent_at_ms: u64, payload: Vec<u8>, signature: [u8; 64] }`, signed with the sender's node key over the topic name, `sent_at_ms` and `payload`. Receivers drop messages from non-members, with a bad signature, older than 5 minutes or more than 1 minute in the future. Topic ids are `blake3::derive_key("orchester gossip topic v0", cluster_id ‖ topic name)`, so two clusters never share a topic. Payloads are postcard enums that only grow at the end.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q10 — D8, D6, D14, D12 — Node names and new node reports

- Context: `Pin::Node("node-4")` and `cluster.rhai` sections pin nodes "by name", but nodes have no names anywhere. Later phases need more node-written facts (WireGuard/overlay data, power state, version, running containers). `NodeRegistryEntry` is postcard, so it cannot grow fields.
- Recommendation: each new fact is its own author-checked registry key, written by the node about itself like `nodes/<id>`: `names/<id>` (the machine's hostname, sent at every start), `net/<id>` (D6), `power/<id>` (D14), `version/<id>` (D12), `status/<id>` (running containers, D8). A name that two members report is ambiguous: a pin by that name is refused with a clear error. `orchester nodes` gets a `NAME` column.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q11 — D8 — Placement records, and where `Pin::Auto` is locked

- Context: §13 says the owner writes the placement and "`Pin::Auto` picks once, then the pin is recorded as an operation". Nodes cannot sign operations (only the root key and delegated keys can).
- Recommendation: placements are node-written entries `placements/<container path>/<replica>` (author = the owner that wrote it) holding `{ node, fencing, deployment version, restarts, sticky }`. A reader takes, per replica, the entry with the highest fencing token whose author is a member; ties go to the higher rendezvous hash of the author. `Pin::Auto` sets `sticky = true`, and owners keep a sticky placement on its node while that node is a member and not drained (it waits through a node failure instead of moving). `orchester pin set <container> --auto` records it as a signed pin operation; the lock itself lives in the placement.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q12 — D6 — WireGuard, or IP packets over iroh?

- Context: §17 decides a `boringtun` WireGuard mesh. WireGuard needs direct UDP reachability between nodes; iroh's NAT traversal and relays do not help it, so a node behind NAT without a forwarded port could not join the overlay, though it is a full member over iroh. iroh's QUIC already encrypts and authenticates by node id.
- Options: (a) `boringtun` on its own UDP port as decided (second port, fails behind NAT); (b) a TUN device whose IP packets travel as QUIC datagrams over the existing iroh connection on a new ALPN `orchester/net/0` (no WireGuard; NAT traversal, relays and one port for free; encryption by QUIC/TLS with the node keys); (c) `boringtun` encapsulated over iroh (double encryption, no gain over b).
- Recommendation: (b). It keeps "one port, dial by key" (§8), works for every member, drops a dependency, and `--wg-backend` goes away. Throughput is lower than kernel WireGuard, which §17 itself says only matters at 10+ Gbps. This changes a decided section, so it needs your OK.
- Answer: (Felix, 2026-12-20) Both: maximum throughput by default, iroh as fallback. Kernel WireGuard (orchwg0, via the helper) for every pair of nodes that reach each other over UDP; IP packets as QUIC datagrams over iroh (orch0) for pairs where the WireGuard handshake fails. Chosen per peer, re-checked every 5 s (D6.6, D6.7). boringtun is dropped (the kernel module is a prerequisite), and so is --wg-backend. Heavy relayed traffic (> 1 MB/s over 60 s or > 1 GB/day to one peer) logs a warning and shows in `nodes`; orchester.md §17 gets updated.

## Q13 — D6 — Overlay addresses

- Context: §17 does not say how containers get addresses. No consensus is allowed for allocation.
- Recommendation: one IPv4 overlay prefix per cluster, default `10.213.0.0/16`, set by `cluster.rhai` later. Each node claims a /24 in its `net/<id>` report; on a collision the earlier claim wins (ties: lower node id) and the loser takes the next free /24 in a probe order derived from its node id. Containers get addresses from their node's /24, chosen by the node. The node's own overlay address is `.1` of its /24 and serves DNS (D11). IPv6 later.
- Answer: Recommendation accepted (Felix, 2026-12-20), and IPv6 now, not later: dual stack with a ULA /48 derived from the cluster id, node /64s and addresses mirroring the IPv4 ones (D6.9).

## Q14 — D6, D7 — The privileged helper

- Context: §16 decides `orchester-helper` but leaves open how it is installed, whether it forwards containerd gRPC or offers its own requests ("D7 decides"), and lists only WireGuard, containerd and ports, not the per-container network namespace, veth and firewall rules the overlay needs.
- Recommendation:
  - Install: `sudo orchester helper install --user <name>` writes `/etc/orchester/helper.toml` (user, uid, root public key), a system unit `orchester-helper.service` and starts it; it listens on `/run/orchester/helper.sock` (0660, the user's group) and checks `SO_PEERCRED` uid. `orchester init`/`join` over SSH run it with `sudo -n` when that works and print the command otherwise.
  - Requests are high level (`PullImage`, `CreateContainer` from a validated spec, `Start`, `Stop`, `Delete`, `Status`, `Logs`, `CreateTun`, `ContainerNetwork`, `ApplyFirewall`, `BindPort`, `Version`); the helper builds the OCI spec itself. Forwarding raw gRPC would let the daemon user pass any OCI spec, i.e. mount `/` and become root.
  - The helper also creates container network namespaces and veths and applies the nftables isolation rules.
  - In v1 the helper is upgraded by rerunning `helper install`; D12 upgrades only the user-space binary.
- Answer: Recommendation accepted (Felix, 2026-12-20). With Q12's answer the helper also manages the kernel WireGuard interface.

## Q15 — D7 — containerd bindings and e2e with real containers

- Context: §16 plans own bindings via `tonic` + `prost-build`. The containerd project publishes `containerd-client` (0.9, tonic 0.14), generated from its protobufs. The e2e machines have no container runtime today.
- Recommendation: use `containerd-client` (a spike S3 confirms it against containerd 2.x first). e2e node machines get containerd and runc and run `privileged: true`; a `registry` service in the e2e compose file serves a tiny test image built from `scratch`, so tests never pull from the internet.
- Answer: Recommendation accepted (Felix, 2026-12-20): containerd-client crate after spike S3; privileged e2e nodes with containerd+runc and a local registry with a test image.

## Q16 — D11 — DNS zone and resolver

- Context: §14 shows `db`, `db.api`, `db.api.my-app` but no zone, and no resolver address or library.
- Recommendation: zone `internal.` (reserved by ICANN for private use): `db.api.my-app.internal`. Each container's `resolv.conf` names its node's overlay address and the search list of its space and ancestors (`api.my-app.internal my-app.internal internal`). The resolver is `hickory-server` on port 53 of the node's overlay address (socket bound by the helper); names outside `internal.` go to the host's upstream resolvers. A container asking for a name in a sibling space gets NXDOMAIN.
- Answer: Recommendation accepted (Felix, 2026-12-20): zone internal., hickory-server on the node's overlay address, search list per space.

## Q17 — D10 — The cluster secrets key

- Context: §12 decides one cluster secrets key wrapped to each node key, but not the encoding or who writes the wraps.
- Recommendation: the key is an age X25519 identity. It is wrapped to each node with age's `ssh-ed25519` recipient built from the node id (node ids are Ed25519 keys), so nodes need no extra key. The admin's CLI generates it on the first `secrets set` and signs `SetSecretsKey { recipient, wrapped, generation }`. For nodes that join later, any member that holds the key writes `secrets-key/<node id>` (node-written); a node accepts a wrap only if it decrypts to a key whose recipient matches the signed operation. `node remove --rotate-secrets-key` signs a new generation wrapped only to the remaining members. The admin's machine never holds the key, so it cannot re-encrypt existing values: secrets set under the old generation stay readable by the nodes that have it (including the removed one) until the admin sets them again, and the command lists them. This matches §12 ("rotating the secret values themselves is the admin's call").
- Answer: Recommendation accepted (Felix, 2026-12-20): age X25519 key wrapped to node ids via age ssh-ed25519; members wrap for new nodes.

## Q18 — D12 — Upgrade binaries

- Context: §20 says one content hash; nodes may run x86_64 and aarch64. The binary (~30 MB) must get into iroh-blobs from the admin's machine.
- Recommendation: the upgrade operation lists one `(target triple, blake3 hash, size)` per architecture. `orchester cluster upgrade --version 1.2.0 --binary x86_64-unknown-linux-gnu=<path> [--binary …]` streams each binary over SSH (or `--iroh`) into one node's blob store, then signs the operation; nodes fetch the blob for their own target. The running version is `CARGO_PKG_VERSION`, overridable at build time with `ORCHESTER_VERSION` (the e2e builder uses this for a second binary).
- Answer: Recommendation accepted (Felix, 2026-12-20): one (target, hash, size) per architecture, uploaded over SSH or iroh.

## Q19 — all — New CLI surface

- Context: the specs need commands and output the CLI table in §21 does not list.
- Recommendation, all following the existing `--via`/`--local` pattern:
  - `orchester deployments` (table: ROOT, VERSION, CONTAINERS, RESTARTS) and `orchester ps [<space>]` (CONTAINER, REPLICA, NODE, STATUS).
  - `orchester root-key rotate --new-pubkey <file>` (Q6), `keys add` flags (Q7), `--iroh` and `--identity` (Q8).
  - `orchester cluster apply <file>` (§19, already decided), `orchester node wake|sleep` (decided).
  - `orchester helper install|check` and the hidden `orchester helper` service command (Q14).
  - `node remove --rotate-secrets-key` (Q17), `cluster upgrade --binary` (Q18).
  - `orchester nodes` gets `NAME`, `STATUS` (alive/suspect/dead) and later `POWER` columns.
  - From Q7/Q12/D2.5: `keys add --space '*'` for space-less rights, an `orchester nodes` `NET` column (wg/iroh/forwarded/relayed per peer) with the relay-traffic warning, and `relay = true` in the node config.
  - Hidden plumbing commands for SSH (like today's `--removal-file`): `orchester op submit --local --op-file -`, `orchester op status --local <hash>`, `orchester op version --local <object>`, `orchester blob add --local --file -`.
- Answer: Recommendation accepted as listed (Felix, 2026-12-20).

## Q20 — D3 — Freeze `ContainerSpec` before operations store it

- Context: D3 is the first phase that stores `ContainerSpec` with postcard (inside signed operations, kept forever). Postcard cannot add fields later without a schema version and a compatibility path. Later phases need fields the spec does not have: §19's `power` (`AwakeWhen`), a host path for static volumes (§15, Q2's D16), and an explicit command (most images need one, and the e2e tests do).
- Recommendation: add them in D3.1, before anything is stored: `ContainerSpec::command: Option<Vec<String>>`, `ContainerSpec::power: Option<AwakeWhen>`, `VolumeSpec::host_path: Option<String>`, all optional in Rhai. Unused fields are ignored until their phase.
- Answer: Recommendation accepted (Felix, 2026-12-20): add the three optional fields in D3.1.

---

## Q77–Q82 — D19 — The node image (2026-12-22)

Q21–Q76 are questions of the implementation, in `docs/questions.md`.

### Q77 — How does a flashed server join?

- Recommendation: it enrols and the admin's machine approves it. The alternative, a ready node key and join token in the image, needs no approval but lets whoever copies the stick act as that node for good.
- Answer: Approval from the admin's machine (Felix, 2026-12-22).

### Q78 — Who starts a system update?

- Recommendation: the cluster itself, under a policy signed once, with a window and a soak time of 24 h. The alternative is a signature per update.
- Answer: Recommendation accepted (Felix, 2026-12-22). The point of the updates is the system's packages, so that nobody has to run `apt upgrade` or the like on a node.

### Q79 — What if a server has no TPM or no Secure Boot?

- Recommendation: it joins and `orchester nodes` shows what is missing; `--require-tpm` and `--require-secure-boot` enforce them.
- Answer: Recommendation accepted (Felix, 2026-12-22).

### Q80 — Where is the release key?

- Recommendation: in a protected GitHub environment. The alternative, offline on Felix's machine, also holds if the GitHub account is taken over, but needs work for each release.
- Answer: Recommendation accepted (Felix, 2026-12-22).

### Q81 — Do releases with new system packages only need Felix's approval?

- Recommendation: no. They are released once the image tests pass; the soak time, the rollout one node at a time and the rollback limit the damage of a bad one. New orchester versions are still released by Felix. With an approval per release, security updates wait for a click.
- Answer: Recommendation accepted (Felix, 2026-12-22).

### Q82 — How fast do security updates arrive, and how is a bad one contained?

- Context: Felix, 2026-12-22: stability and closing CVEs quickly matter most.
- Decided from that in this design pass; Felix can veto: a daily check, security releases that wait 2 h instead of 24 h and ignore the window, a trial node before the rest, stable branch and LTS kernel only.
