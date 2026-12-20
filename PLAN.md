# Orchester — Implementation Plan

Follow this plan top-to-bottom. Each phase builds on the last. Check off steps as you complete them.

---

## Phase 0 — Workspace & Crate Structure

The single `orchester` crate will grow large. Split it early so later refactors don't cross module boundaries you've already relied on.

- [x] Add a `crates/orchester-types` crate (no logic — only shared structs, enums, error types, traits)
- [x] Add a `crates/orchester-config` crate (config file loading/parsing)
- [x] Rename `crates/orchester` to `crates/orchester-cli` or keep it as the binary crate and import the libs
- [x] Add workspace-level deps for `serde`, `postcard`, `thiserror` to `Cargo.toml` (already present) and add `clap`, `anyhow`, `tracing`, `tracing-subscriber` as workspace deps too
- [x] Confirm `cargo build` passes with the new structure

> **Why split early:** The types crate is imported by everything. The config crate is imported by the daemon and CLI. If you wait until Phase 3 to split, you'll be fighting circular dependencies.

---

## Phase 1 — CLI Skeleton (all subcommands, no logic)

Goal: `orchester --help` shows all commands. Every subcommand parses its flags and prints a `not yet implemented` message. No real work happens.

Reference: `orchester.md §18 CLI Commands`

### 1.1 — Global flags

```
--peer <addr>      remote peer IP/address
```

### 1.2 — Subcommands to wire up

- [x] `orchester init --pubkey <path>`
- [ ] `orchester join --token <token> --peer <addr>`
- [ ] `orchester token generate`
- [ ] `orchester daemon [--wg-backend boringtun|kernel]`
- [ ] `orchester deploy <path>`
- [ ] `orchester validate <path>`
- [ ] `orchester undeploy <name>`
- [ ] `orchester redeploy <name>`
- [ ] `orchester status` (will open TUI later; for now just print a message)
- [ ] `orchester nodes`
- [ ] `orchester logs <container>`
- [ ] `orchester node drain <id> [--cancel]`
- [ ] `orchester node remove <id>`
- [ ] `orchester node cordon <id>`
- [ ] `orchester pin set <container> <node|--auto>`
- [ ] `orchester pin clear <container>`
- [ ] `orchester pin show <container>`
- [ ] `orchester secrets set <path>`
- [ ] `orchester secrets list [scope]`
- [ ] `orchester secrets delete <path>`
- [ ] `orchester keys add <name> [--pubkey <path>]`
- [ ] `orchester keys list`
- [ ] `orchester keys revoke <name>`
- [ ] `orchester cluster upgrade --version <v>`
- [ ] `orchester cluster upgrade --status`
- [ ] `orchester cluster upgrade --rollback`

### 1.3 — Dispatch skeleton

```rust
// src/main.rs
match cli.command {
    Command::Init(args) => commands::init::run(args).await?,
    Command::Join(args) => commands::join::run(args).await?,
    // ...
}
```

Each `commands::<name>::run` just returns `Ok(())` with a `todo!()` or `eprintln!("not yet implemented")`.

---

## Phase 2 — Config File

Goal: `orchester` reads a config file at startup and merges it with CLI flags. No daemon logic yet.

Reference: `orchester.md §4 Data Directory`

- [ ] Define `OrchestratorConfig` struct in `orchester-config`
- [ ] Fields: `data_dir`, `iroh_port` (default 11204), `wg_backend` (default `boringtun`), `runtime` (default `containerd`)
- [ ] Load from `$data_dir/config.toml` (use `toml` crate)
- [ ] CLI flags override config file values
- [ ] `orchester init` writes a default config file to the data dir
- [ ] Add `serde` derives and `toml` to the config crate

---

## Phase 3 — Types & Trait Definitions

Goal: All major types defined. No logic behind the traits yet — just the signatures.

Reference: `orchester.md §3, §8, §9, §17`

In `orchester-types`:

- [ ] `NodeId` newtype (wraps `[u8; 32]`)
- [ ] `SpacePath` (validated path string, e.g. `my-app/api`)
- [ ] `ContainerSpec` (image, replicas, volumes, env, ports, resources, pin, proxy config)
- [ ] `VolumeSpec` + `VolumeMode` enum (`Static`, `Dynamic`)
- [ ] `Port`, `ResourceHints`, `Pin` enum, `ProxyConfig`, `LoadBalance` enum, `HealthCheck`
- [ ] `ContainerId` newtype
- [ ] `ContainerStatus` enum (`Running`, `Stopped`, `Failed`, `Unknown`)
- [ ] `SignedOperation` struct (schema_version, payload, key_fingerprint, signature bytes, timestamp)
- [ ] `ContainerRuntime` trait with the 6 methods from `orchester.md §17`
- [ ] `ClusterState` trait (placeholder — list nodes, get deployments — fill in signatures only)
- [ ] Error enums: `ConfigError`, `RuntimeError`, `ClusterError` using `thiserror`

> **Scope restriction:** Do not implement `ContainerRuntime` beyond the trait definition. Do not implement `ClusterState`. Ask before writing any logic inside these.

---

## Phase 4 — Logging & Tracing Setup

Goal: structured logging configured at daemon start; log level controlled by `RUST_LOG` or a `--log-level` flag.

- [ ] Add `tracing-subscriber` with `EnvFilter` to the binary
- [ ] In `daemon` subcommand: initialise the subscriber before anything else
- [ ] For CLI subcommands that don't start a daemon: minimal subscriber (warnings only, unless `--verbose`)
- [ ] Add `--verbose` / `-v` global flag that bumps log level to `debug`

---

## Phase 5 — Data Directory & Key Storage (local, no network)

Goal: `orchester init` creates the data directory and generates a node keypair on disk. No iroh, no gossip yet.

Reference: `orchester.md §4`

- [ ] Create `$data_dir/` with correct permissions
- [ ] Generate an Ed25519 keypair, write `node.key` (`chmod 600`)
- [ ] Accept `--pubkey <path>` — read the SSH public key, store the fingerprint as `master.pub`
- [ ] Add `ssh-key` crate to parse Ed25519 SSH public keys
- [ ] Write a `KeyStore` abstraction over `redb` in a new internal module:
  - `fn store_node_keypair(keypair: &NodeKeypair) -> Result<()>`
  - `fn load_node_keypair() -> Result<NodeKeypair>`
  - `fn store_master_pubkey(pubkey: &[u8]) -> Result<()>`
  - `fn load_master_pubkey() -> Result<Vec<u8>>`
- [ ] Add `redb` to the crate
- [ ] `orchester init` fails with a clear error if data dir already exists (idempotency guard)

> **Scope restriction:** `KeyStore` only reads/writes keypairs and the master pubkey. No `SignedOperation` verification logic yet.

---

## Phase 6 — TUI Skeleton

Goal: `orchester status` opens a terminal UI. Shows placeholder panels with hard-coded data. No live data.

Reference: `orchester.md §18 TUI`

- [ ] Add `ratatui` and `crossterm` to the binary crate
- [ ] Create a `tui` module with a main event loop:
  - Render loop at ~30 fps
  - `q` quits
  - `?` shows a help overlay
  - `j`/`k` navigate lists
- [ ] Layout: top alert bar (empty for now), main panel, bottom status bar with breadcrumb
- [ ] Panels (hard-coded placeholder data):
  - Nodes list (name, status, IP)
  - Spaces list (name, container count)
  - Log streaming area (static text for now)
- [ ] `orchester nodes` prints a plain-text table (no TUI) — reuse the same data types

---

## Phase 7 — Rhai Config Parsing (validate only, no deployment)

Goal: `orchester validate ./my-app` parses all `.rhai` files in the space directory tree and reports type errors. No deployment, no network.

Reference: `orchester.md §9 Workload Configuration`

- [ ] Add `rhai` crate
- [ ] Register all custom types: `Container`, `Volume`, `Port`, `ResourceHints`, `Pin`, `ProxyConfig`, `HealthCheck`, `LoadBalance`, `VolumeMode`
- [ ] Write a `RhaiEvaluator` that:
  - Walks the directory tree collecting `compose.rhai` files
  - Evaluates each in a sandboxed engine
  - Returns `Vec<ContainerSpec>` or a typed error with file + line number
- [ ] `orchester validate` prints `OK` or a list of errors, one per line
- [ ] No `keys.rhai` or `secrets.rhai` evaluation yet

> **Scope restriction:** `RhaiEvaluator` only parses and type-checks. No `secret()` resolution, no Rhai DSL execution in deployment context. Ask before implementing secret resolution logic.

---

## Phase 8 — Integration Test Harness

Goal: a test helper crate that later phases can use to spin up an in-process orchester instance without a real container runtime.

- [ ] Add `crates/orchester-testkit`
- [ ] `MockContainerRuntime` that implements `ContainerRuntime` and records calls
- [ ] `TempDataDir` helper that creates a temp dir and cleans up on drop
- [ ] Basic smoke test: `orchester init` in a temp dir → key files exist → `orchester validate ./fixture` passes

---

## Deferred (do not start without explicit permission)

These phases touch the restricted areas listed in `CLAUDE.md`. List them here so the sequence is visible, but **do not begin implementation** until asked.

- **Phase D1** — iroh endpoint setup, NodeId assignment, dial-by-key
- **Phase D2** — iroh-gossip topics (health, placement, topology, ops)
- **Phase D3** — iroh-docs cluster state documents
- **Phase D4** — SignedOperation creation and verification pipeline
- **Phase D5** — Join flow (token generation, peer dialing, state sync)
- **Phase D6** — WireGuard overlay (boringtun / kernel backend)
- **Phase D7** — containerd gRPC client (tonic + prost protobuf bindings)
- **Phase D8** — Scheduler and placement engine
- **Phase D9** — Self-healing (failure detection, rescheduling, re-replication)
- **Phase D10** — Secrets encryption (HKDF, iroh-docs storage)
- **Phase D11** — DNS service discovery (local resolver sync via gossip)
- **Phase D12** — Rolling upgrades (iroh-blobs distribution, atomic binary swap)
- **Phase D13** — Rhai `secret()` resolver and `keys.rhai` / `secrets.rhai` evaluation

---

## Dependency Notes

Add these crates as you reach each phase. Do not add them ahead of time.

| Phase | Crates to add |
|---|---|
| 2 | `toml`, `serde` (workspace) |
| 5 | `redb`, `ssh-key`, `rand` |
| 6 | `ratatui`, `crossterm` |
| 7 | `rhai` |
| D1 | `iroh` |
| D2 | `iroh-gossip` |
| D3 | `iroh-docs` |
| D4 | `iroh-blobs` |
| D6 | `boringtun` |
| D7 | `tonic`, `prost`, `prost-build` |

---

## Conventions

- One module per command in `src/commands/<name>.rs`
- All public structs derived: `Debug`, `Clone`, `serde::Serialize`, `serde::Deserialize` unless there's a specific reason not to
- Return `anyhow::Result` from `main` and command handlers; use `thiserror` for library error types
- No `unwrap()` outside of tests
- Tracing spans on every async function that does I/O: `#[tracing::instrument]`
