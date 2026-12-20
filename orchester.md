# Orchester

> A peer-to-peer container orchestrator written in Rust. Opinionated, self-healing, and designed for sysadmins who want things to just work.

---

## 1. Project Goals & Philosophy

Orchester eliminates the operational complexity of traditional manager/worker orchestration. Every node is equal. The system manages itself — learning from observed behaviour, self-healing on failure, and requiring manual intervention only as an explicit override.

**Core principles:**

- **No managers, no workers** — fully peer-to-peer; all nodes are equal participants
- **No consensus layer** — correctness is achieved through cryptographically signed operations and CRDT-based state convergence, not distributed locks or quorum votes
- **Self-healing by default** — the cluster detects and recovers from failures automatically
- **Opinionated but escapable** — sensible defaults everywhere, overrides always available
- **Single binary** — one Rust binary is both the daemon and the CLI; no external tooling beyond the container runtime
- **Minimal sysadmin burden** — if it can be automated, it is

---

## 2. Technology Stack

| Concern | Choice | Rationale |
|---|---|---|
| Language | Rust | Performance, safety, single binary |
| Async runtime | `tokio` | De facto standard, required by most crates |
| P2P transport + identity + NAT/relay | `iroh` | Dial by key not IP; built-in relay; cohesive Rust P2P stack |
| Gossip pub/sub | `iroh-gossip` | HyParView/PlumTree epidemic broadcast, native iroh integration |
| Distributed cluster state | `iroh-docs` | Eventually-consistent key-value store built on gossip + blobs |
| Binary blob transfer | `iroh-blobs` | Content-addressed transfer; binary upgrades and future image caching |
| Node-local persistent state | `redb` | Pure Rust, ACID, typed tables, no C dependencies |
| WireGuard overlay | `boringtun` default + kernel module runtime fallback | Pure Rust, Cloudflare-maintained, matches kernel perf at typical cluster scale |
| Container runtime | Pluggable trait — `containerd` default, `podman` alternative | Present on virtually all production Linux nodes |
| containerd gRPC client | `tonic` + `prost` generated from containerd protobufs | Avoids community client maintenance lag |
| Workload scripting | `rhai` embedded | Purpose-built for Rust embedding, statically typed, no external runtime |
| TUI | `ratatui` + `crossterm` | Pure Rust, actively maintained, composable widgets |
| Serialization | `serde` + `postcard` | Compact binary on the wire, no schema overhead |
| CLI | `clap` | Standard, derive macro support |
| SSH key parsing | `ssh-key` | Join token verification against sysadmin SSH keys |
| TLS | `rustls` | Pure Rust, no OpenSSL dependency |
| Structured logging | `tracing` | Async-aware, integrates across the ecosystem |
| Topology graph | `petgraph` | Island-aware routing and path cost calculations |

---

## 3. Authorization & Signed Operations

### How It Works

Every mutation to cluster state is a `SignedOperation`:

```rust
struct SignedOperation {
    schema_version: u16,       // forward/backward compatibility
    payload: Vec<u8>,          // postcard-serialized operation payload
    key_fingerprint: String,   // which key signed this
    signature: Signature,      // Ed25519 over (payload + timestamp + key_fingerprint)
    timestamp: u64,            // logical clock (not wall clock)
}
```

Any node receiving a `SignedOperation` via `iroh-gossip`:
1. Looks up the key fingerprint in its local `redb` key registry
2. Verifies the Ed25519 signature
3. Checks the operation is within the key's declared scope and capabilities
4. If valid: applies it to `redb` state and the relevant `iroh-docs` document
5. If invalid: silently discards — no error, no response

### Trust Chain

```
master key  (set at init, stored in redb as the hardcoded trust anchor)
  └─ registers admin keys
       └─ admin keys grant scoped keys
            └─ scoped keys sign space-scoped operations
                 └─ node keys sign operational events (health, placement)
```

Each level can only be established by the level above it. The master key never leaves the sysadmin's SSH agent.

### Key Hierarchy & HKDF

Secrets are encrypted using keys derived via **HKDF** from the master key, with the space path as the derivation input:

```
HKDF(master_key, "my-app")        → encryption key for my-app/ secrets
HKDF(master_key, "my-app/api")    → encryption key for my-app/api/ secrets
```

The master key holder can always derive any space key. A space key cannot derive sibling or parent keys.

### Key Declarations (`keys.rhai`)

Keys are registered in the cluster key store via CLI and referenced by name in `keys.rhai`. The deploy process resolves names to stored public keys automatically — no public key material appears in config files.

```rhai
// /my-app/keys.rhai
let ci = ClusterKey {
    name: "ci-deploy",          // must be registered via `orchester keys add` first
    expires_at: "2027-01-01",
    grants: [
        Grant {
            scope: Scope::Current,           // my-app and below
            capabilities: [Capability::Deploy, Capability::ReadSecrets],
        }
    ]
};
```

```bash
orchester keys add ci-deploy --pubkey ~/.ssh/id_ed25519.pub   # register a key by name
orchester keys add ci-deploy                                   # read from ssh-agent
orchester keys list
orchester keys revoke ci-deploy
```

---

## 4. Node Identity & Cluster Bootstrap

### First Node

```bash
orchester init --pubkey ~/.ssh/id_ed25519.pub
```

- Generates a node Ed25519 keypair stored in the data directory (`chmod 600`)
- Bakes the master public key from the sysadmin's SSH key into `redb` as the root trust anchor
- Initialises `iroh-docs` documents for cluster state
- Starts the iroh endpoint on the configured port

### Joining a Cluster

```bash
orchester token generate                     # signs a join token via local ssh-agent
orchester join --token <token> --peer 1.2.3.4
```

Join flow:
1. Sysadmin signs a nonce via `ssh-agent` — key material never leaves the agent
2. Joining node dials the peer; peer verifies the token signature against the master public key in its `redb`
3. On success: joining node receives the master public key and syncs current cluster state via `iroh-docs`
4. Joining node's iroh `NodeId` is written as a signed operation and gossip'd cluster-wide

Node identities are **long-lived** — retained across restarts, re-authenticated automatically from the stored keypair.

### Data Directory

```
/var/lib/orchester/
  node.key        # node Ed25519 keypair, chmod 600
  master.pub      # master public key
  state.redb      # node-local persistent state
  iroh/           # iroh-docs and iroh-blobs local storage
```

### Node Prerequisites

```
Linux kernel >= 5.6         WireGuard support
containerd >= 1.7           or podman >= 4.0 with --runtime podman
runc or crun                typically installed alongside containerd
cgroups v2 enabled
```

---

## 5. Cluster Communication

### Transport

All inter-node communication uses **iroh** over QUIC on a **single port**. iroh provides:

- **NodeId** — cryptographic identity derived from the node keypair; the key is the address
- **Dial by key** — iroh resolves the current IP for a NodeId automatically
- **Built-in relay** — NAT traversal and cross-firewall connectivity handled transparently
- **ALPN multiplexing** — gossip, operational messages, and blob transfer share one QUIC connection on separate ALPN identifiers

### Gossip — `iroh-gossip`

`iroh-gossip` implements HyParView + PlumTree epidemic broadcast trees. All gossip'd state uses **CRDT semantics** — concurrent updates converge automatically.

Gossip topics:

| Topic | Content |
|---|---|
| `orchester/health` | Node heartbeats, liveness |
| `orchester/placement` | Container placement metadata |
| `orchester/topology` | Space/subspace tree, island routing tables |
| `orchester/dns` | Service discovery records |
| `orchester/scheduler` | Cluster-wide learned scheduling model |
| `orchester/ops` | All signed cluster operations |

### Cluster State — `iroh-docs`

`iroh-docs` provides an eventually-consistent key-value store built on `iroh-gossip` and `iroh-blobs`. Used for persistent, queryable cluster state:

- Node registry (NodeIds, capabilities)
- Space and container deployment records
- Volume registry
- Key registry (for signed operation verification)
- Signed operation log

`iroh-docs` handles CRDT merge, gossip propagation, and persistence automatically.

### State Model

| Tier | Mechanism | Examples |
|---|---|---|
| Eventually consistent + queryable | `iroh-docs` | Node registry, deployments, key registry, volume registry |
| Gossip-only ephemeral | `iroh-gossip` | Heartbeats, scheduling model, DNS records |
| Node-local hot-path cache | `redb` | Materialised frequently-accessed state, keypair, master pubkey |

`redb` is a materialised cache of hot-path `iroh-docs` state — avoiding repeated doc lookups on the critical path (e.g. signature verification on every incoming operation).

### Failure Detection

Nodes emit heartbeats on `orchester/health` at a regular interval. A node is marked suspect after missing a configurable number of heartbeats and dead after a further threshold. Hysteresis prevents flapping on transient network issues.

---

## 6. Network Topology & Emergent Islands

### Concept

Islands are not a system primitive — they are an analytical concept that emerges from continuously observing the actual physical relationships between nodes. Orchester never asks a sysadmin to describe the network. Instead, every node regularly probes every other node and the cluster builds an increasingly accurate picture of real-world network conditions from the bottom up.

Over time, the goal is for the cluster to reach a state where a solid, confident statement can be made about node topology — which nodes are physically close, which are far, which are behind firewalls — without any manual definition whatsoever.

### Continuous Measurement

Each node continuously probes all peers across several dimensions:

- **Latency** — round-trip ping time, measured regularly and averaged over time
- **Throughput** — periodic bandwidth sampling between node pairs
- **Local IP reachability** — direct connection attempts on private IP addresses to detect same-LAN or same-datacenter neighbours
- **Public IP reachability** — connection attempts on public addresses to detect cross-datacenter or cross-cloud reachability
- **Relay dependency** — whether a connection requires iroh relay infrastructure, indicating a firewall or NAT boundary exists between the two nodes

All measurements are gossip'd cluster-wide via `iroh-gossip` and accumulated in `iroh-docs`. Every node contributes observations about its own peers; the aggregate gives the cluster a complete view.

### Topology Graph

Measurements feed into a weighted graph maintained in `petgraph`. Nodes are vertices; edges carry the measured latency, throughput, reachability type (direct-local, direct-public, relayed), and a confidence score that increases as more observations accumulate. Orchester analyses this graph continuously to identify clusters of nodes that share similar connectivity characteristics — these clusters are what become known as islands.

Islands are therefore a derived property of the graph, not a configured entity. As observations accumulate, island boundaries sharpen. A freshly joined cluster has a fuzzy topology picture; a mature cluster has a high-confidence map that closely mirrors physical reality.

### Effect on Scheduling

The topology graph is a first-class input to the scheduler:

- **Locality preference** — containers that communicate frequently are preferentially placed on nodes with low measured latency between them
- **Cross-boundary penalty** — placement across a relay boundary (firewall, NAT, different cloud) incurs a scored cost proportional to the measured latency and throughput difference
- **Gateway load awareness** — nodes that carry disproportionate relay traffic are deprioritised for additional workloads
- **Fault spread** — replicas are spread across distinct topology clusters so a single physical failure domain cannot take down all replicas

All scheduling weights derived from topology are learned and refined over time alongside the rest of the adaptive model. The topology graph and the scheduling model converge together as the cluster matures.

---

## 7. Encrypted Container Networking (WireGuard)

Orchester automatically manages a WireGuard mesh overlay. Sysadmins never touch WireGuard configuration directly. When a container is placed on a node, WireGuard peers and tunnels are configured automatically and routing rules enforce the space/subspace isolation model.

### Backend Selection

`boringtun` is the default. Research confirms it matches kernel WireGuard throughput at typical cluster traffic volumes and maintains more stable per-connection performance during session ramp-up. Kernel WireGuard's advantage only materialises at sustained 10+ Gbps via hardware offloads.

The WireGuard backend is configured via CLI flag at daemon start — no config file:

```bash
orchester daemon                          # default: boringtun, auto-falls back to kernel
orchester daemon --wg-backend boringtun   # force userspace
orchester daemon --wg-backend kernel      # force kernel module (requires wireguard-tools)
```

---

## 8. Workload Model — Spaces & Subspaces

The fundamental deployment unit is a **Space** — a filesystem directory hierarchy. `compose.rhai` files define containers. The directory structure defines network topology. Each space gets its own isolated WireGuard-backed virtual network.

```
/my-app/
  compose.rhai            # containers at this level
  keys.rhai               # optional: key declarations for this space
  secrets.rhai            # optional: custom secret resolver hook
  /api/                   # subspace — isolated from /workers/ by default
    compose.rhai
    keys.rhai             # optional: keys scoped to my-app/api/
  /workers/
    compose.rhai
    /heavy/
      compose.rhai
```

**Network isolation:** containers can reach peers in their own subspace and all ancestor spaces. Sibling subspaces are isolated by default. All cross-node traffic is WireGuard-encrypted.

```bash
orchester deploy ./my-app
orchester validate ./my-app
orchester redeploy my-app
orchester undeploy my-app
```

---

## 9. Workload Configuration — Rhai DSL

Workloads are defined in **Rhai** (`.rhai`) files. Statically typed, purpose-built for Rust embedding, compiled into the Orchester binary — no external runtime. Types are registered by Orchester and validated at deploy time.

```rhai
let db = Container {
    image: "postgres:16",
    replicas: 3,
    volumes: [
        Volume {
            name: "pgdata",
            mount: "/var/lib/postgresql/data",
            mode: VolumeMode::Dynamic,
            replicas: 2,
        }
    ],
    env: #{
        POSTGRES_PASSWORD: secret("db_password"),
        POSTGRES_DB: "myapp",
    },
    ports: [Port { container: 5432 }],
    resources: ResourceHints { memory_mb: 512, cpu_millicores: 250 },
    pin: Pin::Auto,
};

let api = Container {
    image: "myapp/api:latest",
    replicas: 2,
    ports: [Port { container: 8080 }],
    env: #{ DATABASE_URL: "postgres://db.my-app:5432/myapp" },
    proxy: ProxyConfig {
        subdomain: "api",
        port: 8080,
        strategy: LoadBalance::RoundRobin,
        health_check: HealthCheck { path: "/health", interval_seconds: 10 },
    },
};
```

| File | Purpose |
|---|---|
| `compose.rhai` | Container definitions |
| `keys.rhai` | Key and permission declarations for this space |
| `secrets.rhai` | Custom secret resolver hook |

---

## 10. Proxy Integration

Orchester has no built-in reverse proxy. The proxy is a first-class container in a subspace. Sysadmins bring their own (Caddy, Traefik, etc.). Orchester generates and maintains its dynamic configuration automatically from `ProxyConfig` labels on containers.

```
/my-app/
  compose.rhai          # containers with optional ProxyConfig
  /proxy/
    compose.rhai        # Caddy or Traefik container
```

```rhai
// /my-app/proxy/compose.rhai
let proxy = Container {
    image: "caddy:2",
    backend: ProxyBackend::Caddy,
    ports: [
        Port { container: 80,  host: 80,  expose: true },
        Port { container: 443, host: 443, expose: true },
    ],
    env: #{ BASE_DOMAIN: "example.com" },
};
```

| Backend | Integration |
|---|---|
| Caddy | Config pushed via Caddy admin API |
| Traefik | Config pushed via Traefik HTTP provider |
| Any other | DNS fallback — route to service discovery name |

Load balancing strategies: `RoundRobin`, `LeastConnections`, `Sticky`, `Random`.

---

## 11. Secrets Management

Secrets are encrypted at rest using HKDF-derived keys scoped to the space path. Written as signed operations, stored in `iroh-docs`, replicated across all nodes. Accessed via `secret()` in Rhai, injected as environment variables at container start.

```
db_password                    # cluster-wide
my-app/db_password             # available to my-app and all subspaces
my-app/api/stripe_key          # available only within my-app/api/ and below
```

`secret()` resolves against the current space scope automatically — inherited secrets need no path prefix. `secrets.rhai` can override the resolver for Vault, AWS Secrets Manager, or any other backend.

```bash
orchester secrets set my-app/db_password
orchester secrets set db_password
orchester secrets list [my-app]
orchester secrets delete my-app/db_password
```

---

## 12. Scheduling & Placement

When a container needs to be placed, the node receiving the deploy request collects metrics from peers, scores each candidate, and writes the placement decision as a signed operation.

**Scoring signals:** available CPU/memory, current load, network latency, communication locality, island locality (cross-island penalty), gateway load, available storage (hard constraint for static volumes), anti-affinity (hard constraint — replicas never co-located).

**Adaptive learning:** signal weights are learned over time from observed traffic patterns, resource utilisation, and inter-container communication frequency. The model is gossip'd cluster-wide via `iroh-gossip`. Sysadmin weight overrides always available in `compose.rhai`.

**Node pinning:**

```rhai
pin: Pin::Node("node-4"),       // always on this node by name
pin: Pin::NodeId("a3f9c12e"),   // always on this node by ID
pin: Pin::Auto,                 // scheduler picks once, then locks permanently
```

```bash
orchester pin set <container> <node>
orchester pin set <container> --auto
orchester pin clear <container>
orchester pin show <container>
```

---

## 13. Resource Management

Resource limits start from sysadmin hints or sensible defaults. The orchestrator observes actual usage and automatically adjusts — tightening for under-utilised containers, loosening proactively when approaching ceilings. Uses the same cluster-wide telemetry as the scheduler. Sysadmin-specified limits in `compose.rhai` are never automatically adjusted.

---

## 14. Service Discovery (DNS)

Each container is addressable by name within its space. A local DNS resolver on each node is kept in sync via `iroh-gossip`. Records are created and removed automatically as containers start and stop.

```
db                     # within the same subspace
db.api                 # from a parent space, into /api/ subspace
db.api.my-app          # fully qualified within the cluster
```

---

## 15. Volume Management

**Static volumes** — host path mapping, pinned to a specific node. Hard placement constraint.

```rhai
Volume { name: "data", mount: "/data", mode: VolumeMode::Static }
```

**Dynamic volumes** — distributed block storage, replicated across nodes. Container can run anywhere; volume follows it.

```rhai
Volume { name: "data", mount: "/data", mode: VolumeMode::Dynamic, replicas: 2 }
```

**Volume registry** maintained in `iroh-docs` — tracks volumes, modes, replica node distribution, and container dependencies. Drives placement constraints and self-healing re-replication.

---

## 16. Self-Healing

**On node failure:**
1. Containers rescheduled on surviving nodes (anti-affinity and volume constraints respected)
2. Dynamic volume replicas re-replicated to restore configured replication factor
3. Static-volume containers cannot reschedule until node recovers — sysadmin notified via TUI alert bar

**Proactive resilience:** replica spread enforced at scheduling time; resource headroom factored into placement; optional cross-island replica spread.

**Node recovery:** dead node re-announces via `iroh-gossip`, syncs state from `iroh-docs`, scheduler gradually rebalances workloads back.

**Planned drain:**

```bash
orchester node drain <id>           # mark draining, live-migrate one by one
orchester node drain <id> --cancel  # abort, return to active
orchester node remove <id>          # clean removal post-drain
orchester node cordon <id>          # stop scheduling, no drain
```

Drain order: re-replicate dynamic volumes first → migrate containers one by one → flag static-volume containers for manual data migration → write signed departure operation → removed from cluster state.

---

## 17. Container Runtime

```rust
trait ContainerRuntime {
    async fn pull_image(&self, image: &str) -> Result<()>;
    async fn create_container(&self, spec: &ContainerSpec) -> Result<ContainerId>;
    async fn start_container(&self, id: &ContainerId) -> Result<()>;
    async fn stop_container(&self, id: &ContainerId) -> Result<()>;
    async fn container_status(&self, id: &ContainerId) -> Result<ContainerStatus>;
    async fn stream_logs(&self, id: &ContainerId) -> Result<LogStream>;
}
```

**containerd (default):** present on virtually all production Linux nodes. Integrated via `tonic` + `prost` with bindings generated from containerd protobufs. containerd namespaces map onto Orchester spaces.

**podman (alternative):** via `--runtime podman`. For rootless environments.

---

## 18. CLI & TUI

### Binary Model

Single Rust binary — daemon and CLI. The CLI talks to the local daemon via a Unix domain socket when running on a cluster node. For remote usage, the same binary can operate without a local daemon using `--peer` and `--peer-id` flags to connect directly to any cluster node over iroh — making it suitable for use from CI/CD pipelines, developer laptops, or any machine that is not itself a cluster member.

```bash
# Local (default — connects to local daemon via Unix socket)
orchester deploy ./my-app

# Remote (no local daemon required — connects directly to a cluster peer)
orchester deploy ./my-app --peer 1.2.3.4 --peer-id <node-id>
```

All mutating commands (`deploy`, `undeploy`, `redeploy`, `secrets set`, `keys add`, `node drain`, etc.) support remote mode. The receiving node validates the signed operation identically regardless of whether it arrived via Unix socket or direct iroh connection. Authentication is via the same SSH key signing flow — the CLI signs the operation with the key registered for the relevant scope.

### Rolling Upgrades

Cluster upgrades are distributed and verified entirely within Orchester — no external package manager or manual binary copy required.

1. Admin signs an upgrade operation specifying the new binary version and its content hash, broadcasts it as a signed operation
2. The new binary is distributed cluster-wide via `iroh-blobs` — content-addressed, verified against the hash before execution
3. Nodes upgrade one at a time: download → verify hash and admin signature → atomic swap to temp path → verify clean startup → replace running binary → restart daemon
4. If a node's new binary fails its startup self-check, it automatically rolls back to the previous binary (retained on disk until the upgrade is confirmed complete across all nodes)
5. The TUI shows per-node upgrade progress and version

```bash
orchester cluster upgrade --version 1.2.0
orchester cluster upgrade --status
orchester cluster upgrade --rollback
```

### CLI Commands

```bash
# Cluster lifecycle
orchester init --pubkey ~/.ssh/id_ed25519.pub
orchester join --token <token> --peer 1.2.3.4
orchester token generate

# Workloads (all accept optional --peer <addr> --peer-id <id> for remote use)
orchester deploy ./my-app
orchester validate ./my-app
orchester undeploy my-app
orchester redeploy my-app

# State
orchester status                # opens TUI
orchester nodes
orchester logs <container>

# Node lifecycle
orchester node drain <id>
orchester node drain <id> --cancel
orchester node remove <id>
orchester node cordon <id>

# Pinning
orchester pin set <container> <node>
orchester pin set <container> --auto
orchester pin clear <container>
orchester pin show <container>

# Secrets
orchester secrets set my-app/db_password
orchester secrets set db_password
orchester secrets list [my-app]
orchester secrets delete my-app/db_password

# Keys
orchester keys add ci-deploy --pubkey ~/.ssh/id_ed25519.pub
orchester keys add ci-deploy                # read from ssh-agent
orchester keys list
orchester keys revoke <name>

# Upgrades
orchester cluster upgrade --version 1.2.0
orchester cluster upgrade --status
orchester cluster upgrade --rollback
```

### TUI

`ratatui` + `crossterm` — keyboard-first (`j`/`k`, `Enter`, `q`, `?`, `/`), persistent alert bar, breadcrumb navigation.

Phase 1: cluster overview, space topology, log streaming.
Phase 2: container detail, volume status, network topology map.
Phase 3: proxy status, scheduler insights, upgrade status.

---

## 19. Library Decisions & Rationale

### `redb`
**Over:** SQLite, `sled`, RocksDB, distributed DBs, `toasty`. Pure Rust, typed tables enforced at compile time, ACID. `sled` stalled. `rust-rocksdb` has C++ dependency. `toasty` designed for relational web-app use cases, not key-value access patterns.

### iroh (`iroh`, `iroh-gossip`, `iroh-docs`, `iroh-blobs`)
Dial-by-key eliminates IP management — the node keypair is the address. `iroh-docs` provides built-in CRDT state sync and persistence, replacing an entire layer Orchester would otherwise build. `iroh-blobs` covers binary upgrades and future image caching. Relay infrastructure covers NAT traversal and cross-firewall connectivity transparently. Pre-1.0 status is the primary risk — pin to stable minor version.

### `boringtun`
**Over:** `wireguard-control`, `wg`/`wg-quick`. Matches kernel WireGuard throughput at typical cluster sizes. Kernel advantage only at 10+ Gbps sustained. Pure Rust, Cloudflare-maintained. Kernel module available as runtime opt-in.

### `containerd` + `tonic`/`prost`
**Over:** `youki`, Docker/`bollard`, direct OCI+runc. No pure-Rust full container management exists. `youki` handles only OCI bundle execution. `containerd` is present on virtually all production nodes. Generated gRPC bindings avoid community client lag. `ContainerRuntime` trait makes backend pluggable.

### User-Defined Proxy (Caddy/Traefik)
**Over:** `pingora`, `hyper`+`tower`. `pingora` requires Clang + Perl build deps, experimental `rustls`, wants to own `main()`. `hyper`+`tower` requires building routing, LB, health checks, and ACME TLS for a non-core feature. User-defined proxy preserves sysadmin knowledge; Orchester's value-add is `ProxyConfig` label-driven config generation.

### `rhai`
**Over:** Lua, JavaScript, YAML/TOML, TypeScript. Static typing at deploy time is decisive. YAML/TOML lack type safety. Lua is dynamically typed. TypeScript requires external runtime. JavaScript is heavyweight to embed.

### `ratatui`
Clear standard for Rust TUIs. No serious alternative.

---

## 20. Open Questions (Deferred Post-v1)

- **Observability export** — Prometheus metrics and OpenTelemetry traces. Likely yes, post-v1.
- **Multi-cluster federation** — Out of scope for v1. iroh NodeId model makes it natural later.
- **Rhai LSP** — Language server for `compose.rhai`/`keys.rhai`. Deferred until type system stabilises.
- **Cluster-wide image cache** — `iroh-blobs` is a natural fit for content-addressed image layer caching. Post-v1.
- **Immutable audit log** — Every operation is already a signed record in `iroh-docs`. Natural extension post-v1.
- **Adaptive scheduler ML** — Pluggable scorer trait leaves the door open for `smartcore`-backed implementation.
- **iroh 1.0 stability** — Highest external dependency risk. Pin to stable minor version and track closely.
- **containerd protobuf generation** — Confirm `tonic`/`prost` generation works with current containerd API before starting runtime integration.
