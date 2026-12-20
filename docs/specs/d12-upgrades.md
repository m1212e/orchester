# D12 — Rolling upgrades

`orchester.md` §20. Depends on D3, D9.1, D2.3, Q18, Q19.

After D12, `orchester cluster upgrade --version 1.2.0 --binary …` replaces
the user-space binary on every node, one node at a time, with rollback on a
failed self-check. The helper is not upgraded automatically (Q14).

## Shared definitions

- **Version**: `daemon::VERSION = option_env!("ORCHESTER_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))`, parsed with `semver` (add the crate).
- **Target**: the Rust target triple the binary was built for, `daemon::TARGET` (set by a `build.rs` in `crates/daemon` from the `TARGET` env var cargo passes to build scripts).
- **Binary paths**: the running binary's path (`std::env::current_exe`, normally `~/.local/bin/orchester`), `<same dir>/orchester.prev` (kept until the upgrade completes everywhere) and `<same dir>/orchester.new`.

---

## D12.1

**The upgrade operation.**

Steps:

1. Append `Operation::Upgrade { version: String, binaries: Vec<UpgradeBinary { target: String, hash: [u8; 32] /* blake3, iroh-blobs */, size: u64 }>, rollback: bool, seq: u64 }`. Root key or a delegated key with the `upgrade` right and cluster-wide scope (Q7 overrides §20's "root key only"; `orchester.md` §20 gets updated). `ObjectKey` appends `Upgrade`; `Snapshot` appends `upgrade: Option<UpgradeInfo>`.
2. Fold rule (monotonic versions): an `Upgrade` whose version is lower than or equal to the current upgrade's version is `Invalid("version {v} is not newer than {current}")` unless `rollback` is true. A rollback may only name a version that an earlier valid `Upgrade` in the fold named.

Tests (write first, `fold::tests`):

- `an_upgrade_needs_the_upgrade_right`.
- `an_older_version_is_refused_unless_it_is_a_rollback`.
- `a_rollback_must_name_an_earlier_upgrade`.

---

## D12.2

**Binaries into the cluster's blob store.**

Steps:

1. Append `ControlRequest::AddBlob { path: String }` → `ControlResponse::BlobAdded { hash: [u8; 32], size: u64 }`: the daemon imports the file into its `iroh-blobs` store (`blobs.add_path`) and tags it so it is not garbage-collected while an upgrade names it. The path must be inside the data directory's `incoming/` folder (created 0700); the file is removed after import.
2. Hidden `orchester blob add --local --file -`: streams stdin into `<data dir>/incoming/<random>`, then sends `AddBlob`, prints the hex hash.
3. `cluster upgrade --version <v> --binary <target>=<path> [--binary …]` (plus `TargetArgs`, signing args): for each binary, compute blake3 locally, stream it to a node (`ssh … orchester blob add --local --file -`), compare the returned hash, then sign and submit `Upgrade`. Over iroh there is no blob upload in v1: `cluster upgrade --iroh` fails with "cluster upgrade needs SSH access to one node (--via or the cluster file); --iroh cannot upload binaries yet". `AddBlob` is served only on the control socket, never over iroh (see "Control requests over iroh" in `roadmap.md`). `--rollback` signs an upgrade to the previous version with `rollback: true` (the hashes are those of that earlier upgrade).

4. `cluster upgrade --status` (first version): prints the snapshot's current upgrade, `Target version {v} ({n} binaries)` or `No upgrade published`. D12.4 adds each node's state below it. Needs `ControlRequest::Upgrade` → `ControlResponse::Upgrade { upgrade: Option<types::UpgradeEntry { version, targets: Vec<String>, rollback } > }`, appended.
5. The e2e builder (`crates/e2e/docker/builder`) also builds a second binary with `ORCHESTER_VERSION=99.0.0` into the target volume as `orchester-99` (D12.4 uses it to roll out).

Tests (write first):

- `cluster::tests::parses_binaries_as_target_and_path`.
- e2e `crates/e2e/tests/upgrade.rs` `upgrade_publishes_the_binary` — `cluster upgrade --version 99.0.0 --binary x86_64-unknown-linux-gnu=/target/…/orchester-99` succeeds; `cluster upgrade --status` lists version 99.0.0 as the target.

---

## D12.3

**Nodes upgrade one at a time.**

Steps:

1. Node report `version/<id>` (Q10): `VersionReport { node_id, version: String, target: String, state: UpgradeState }` with `UpgradeState { Running, Downloading, Restarting, Failed { reason: String } }`, written at start and on every state change.
2. Order: nodes upgrade in `rendezvous_order(upgrade op hash, members)`. A node starts when every node before it reports the target version (or is `Dead`, or is not a member any more), and it sees a majority.
3. Steps on the node (`crates/daemon/src/upgrade.rs`): refuse if the target version is lower than `VERSION` and the operation is not a rollback ("Refusing to downgrade from {VERSION} to {v}"); find the binary for `TARGET` (none: report `Failed { "no binary for {target}" }`); download the blob from any member (`iroh-blobs` downloader), verify size and hash; write `orchester.new` (0755); run `orchester.new self-check` (D12.4) with a 30 s timeout; on success rename the running binary to `orchester.prev` and `orchester.new` over it, report `Restarting`, and exit with status 75 so systemd (`Restart=always`) starts the new binary.
4. The node keeps `orchester.prev` until every member reports the target version, then deletes it.

Tests (write first):

- `upgrade::tests::waits_for_the_nodes_before_it` (pure decision function `fn may_start(order, reports, liveness, own) -> bool`).
- `upgrade::tests::refuses_a_downgrade_without_rollback`.
- `upgrade::tests::a_corrupt_blob_is_not_installed` (hash mismatch → `Failed`, no file swap; use a temp dir as the binary dir).

---

## D12.4

**Self-check and rollback.**

Steps:

1. Hidden `orchester self-check`: prints `VERSION` and `TARGET`, opens nothing exclusive (the daemon holds `redb`), checks it can parse the config and reach the control socket of the running daemon, exits 0.
2. After a restart into a new binary, the daemon has 60 s to start, finish its first sync with a member and report `Running` at the new version. If startup fails within that time (the `run_until` future errors) and `orchester.prev` exists and is a different version, the daemon swaps `orchester.prev` back, reports `Failed { reason }` (if it got far enough to write) and exits 75, so the old binary comes back. A marker file `<data dir>/upgrade-attempt` (version + start time) tells the next start that it is a fresh upgrade.
3. A failed node blocks the rollout: the nodes after it wait (D12.3 rule 2). `cluster upgrade --status` (D12.2) adds a table `NODE  VERSION  STATE` from the `version/` reports (append `ControlRequest::UpgradeStatus` → `ControlResponse::UpgradeStatus { nodes: Vec<types::VersionEntry> }`); `--rollback` is how the admin gets out.
4. The e2e `systemctl` stand-in (`crates/e2e/docker/`) restarts a unit whose file says `Restart=always` when its process exits (with any status), after 1 s, like systemd. Without this the node would stay down after exit 75.

Tests (write first):

- `upgrade::tests::a_failed_start_restores_the_previous_binary` — with a temp binary dir and a marker, the start-failure path swaps the files back.
- e2e `crates/e2e/tests/upgrade.rs` `an_upgrade_rolls_through_all_nodes` — publish the `orchester-99` binary from D12.2; 3 nodes upgrade to it; `cluster upgrade --status` eventually shows `99.0.0` on all; `nodes` still lists all three.
- e2e `a_binary_that_fails_its_self_check_is_not_installed` — upgrade to a file that is not a valid binary (but whose hash matches what was published): the first node reports `Failed`, the others stay on the old version.
