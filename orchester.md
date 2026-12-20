# Orchester

> A peer-to-peer container orchestrator written in Rust. Opinionated, self-healing, and designed for sysadmins who want things to just work.

This file is the single source of truth for orchester's design: what it is for, how it is designed, what is built, what is decided and what is still open. It belongs to Felix. Work is broken down into phase specs under `docs/specs/` and tasks in `tasks/tasks.toml`; agents follow `docs/specs/README.md` and never edit this file. When an agent finds this file and the code disagree, it asks in `docs/questions.md`.

**Status markers** used throughout:

- **Built** — implemented and tested on `main`.
- **Decided** — the design is settled; build it this way.
- **Open** — no design yet.

Finished implementation steps are not repeated here; `git log` has them.

---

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

The signer is the public key inside the `sshsig`. Nodes never refuse an operation for its clock; a far-future clock only orders it last. The fold lives in a pure crate `crates/state` (no iroh, no tokio).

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

The owner collects metrics from peers and scores each candidate node. Signals: available CPU and memory, current load, network latency, communication locality, island locality (§9), gateway load, available storage (hard constraint for static volumes), anti-affinity (replicas never co-located), awake versus asleep (§19). v1 uses fixed weights (`docs/specs/roadmap.md`). Learned weights (gossiped on `orchester/scheduler`) and weight overrides in `compose.rhai` are deferred past v1. A pluggable scorer trait leaves room for an ML-backed implementation.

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

**Security rules (Decided, review M5):** an upgrade runs new code on every node, so it needs the root key or a token the root key minted with the `upgrade` right (Felix, 2026-12-20, overriding the review's root-only rule). Versions are monotonic: a node refuses an upgrade to a version older than the one it runs, so an old signed upgrade cannot be replayed to install a vulnerable binary. Explicit rollback is a new root-signed operation. The binaries live where the user service can replace them (`~/.local/bin`); in v1 the helper binary is replaced by running `helper install` again.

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

D0–D14 are specified in `docs/specs/roadmap.md` and `docs/specs/d*.md` (design questions answered in `docs/questions.md`, Felix 2026-12-20). D15–D18 still need a supervised design pass before an agent starts on them. R1–R7, S1 and S2 are specified in `docs/specs/review-fixes.md`.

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

### Phases

Build order (Felix, 2026-12-20): D3 → D4 → D0 → D2 → D9a → D7 → D8 → D6 → D9b → D10 → D13 → D11 → D12 → D14, then D15 → D16 → D18 → D17.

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
- Agents work one task per session, one session at a time, from `tasks/tasks.toml`, following `docs/specs/README.md`: tests from `done_when` first (`scripts/done-when <id> --red`), `just check` before every commit, an entry in `PROGRESS.md`, rulings for what they decide themselves, and questions in `docs/questions.md` instead of edits to this file or a spec. CI's `guard` job (`scripts/guard-pr`) enforces the rules on agent PRs; `check`, `e2e` and `guard` are the required checks on `main`.
- After a phase is done, a supervised session updates this file's status markers and §2.
