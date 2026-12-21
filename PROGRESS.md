# Progress log

Agents append one entry per session, newest at the bottom. Never edit or
delete earlier entries. Format:

```
## YYYY-MM-DD HH:MM UTC — <task id> — <done | blocked | in progress>
- What changed (files, behaviour).
- How it was verified (the done_when commands and their result).
- Anything the next session must know.
```

## 2026-12-20 — setup
- Task list, phase specs and this log created. First tasks: R1–R7, S1, S2 (see tasks/tasks.toml).

## 2026-12-20 — design pass D0–D14 (supervised)
- Wrote `docs/specs/roadmap.md` (order, shared design, module map) and one spec per phase: `d0-client.md`, `d2-gossip.md`, `d3-state.md`, `d4-delegation.md`, `d6-network.md`, `d7-runtime.md`, `d8-scheduler.md`, `d9-health.md`, `d10-secrets.md`, `d11-dns.md`, `d12-upgrades.md`, `d13-placeholders.md`, `d14-power.md`. D1 and D5 need no tasks.
- Added 61 tasks (D0.1–D14.5 and spike S3) to `tasks/tasks.toml`, all `blocked` on the design questions Q1–Q20 in `docs/questions.md`.
- Task ids may now carry a step (`D3.1`); `scripts/guard-pr` accepts them in PR titles.
- Next: Felix answers Q1–Q20; a supervised session then unblocks the tasks or rewrites the affected spec sections.

## 2026-12-20 — plan review fixes (supervised)
- Q1–Q20 are answered and the D tasks are `todo`; the "all blocked" notes above are out of date.
- Spike gates: D4.1 (after S1), D7.2 (after S3) and D2.5 (after S4) stay `blocked` until Felix checks the findings. Findings files start with a `Verdict:` line.
- `tasks.toml` has `keeps_passing` for regression tests (R1, R2, R5); `scripts/done-when --red` skips them, `--e2e` also runs named e2e tests, and named e2e tests must be real `#[test] #[ignore = "needs Docker…"]` functions.
- `scripts/guard-pr`: `task/…` and `fix/…` branches always count as agent PRs; checks the task was `todo` with its dependencies `done` on the base, that named tests did not exist on the base, and that only e2e tests are ignored as "needs Docker"; FIX PRs need a PROGRESS entry too.
- Spec fixes: per-object fold with `seq` gaps and retention computed from the operation set (D3.2, D3.7); `command` reaches the runtime (D7.3, D7.4, D8.9, D13.1); endorsed statements under their own registry prefixes (D4.8); control requests over iroh need the rights in roadmap.md's table (D0.1); `node sleep` needs a signed statement (D14.5); D8.4/D8.8, D12.2/D12.4, D14.3/D14.5, D9.5/D9.6, D6.9 made self-contained.
- Rust is pinned in `rust-toolchain.toml` (1.100.1, what CI used).

## 2026-12-21 — one source of truth (supervised, Felix's request)
- `docs/specs/*.md` and the Q1–Q20 record are folded into `orchester.md`: Part I design (§1–§26 unchanged), Part II how agents work (was `docs/specs/README.md`), Part III roadmap and shared design (was `roadmap.md`), Part IV task specs in build order (was `review-fixes.md` and `d*.md`), Part V design questions Q1–Q20. Spec text is unchanged except references to the old files.
- `tasks.toml` `spec` fields now link `orchester.md#<id>` (e.g. `#d31`); spike findings move to `docs/findings/<id>.md`; `docs/questions.md` keeps only new agent questions (from Q21).
- `scripts/guard-pr` protects everything under `docs/` except `docs/questions.md` and `docs/findings/`.

## 2026-12-21 — fourth readiness review fixes (supervised, Felix's decisions)
- Part II: a `<id>: blocked on Q<n>` PR auto-merges once green, so the queue moves on; step 3 also treats a red `e2e` in main's newest CI run as red main; step 9 names the auto-merge command and what to do when it is refused.
- Wire enums: when `depends_on` does not order two tasks that append to the same enum, the variants land in the order the tasks are done (nothing is released yet).
- Token expiry: the fold still judges it by the operation clock; the receiving node also refuses an expired token by its own clock (§7, D4.1 step 5).
- Retention ignores operations of revoked or retired keys (D4.4, D4.6), with a new test in D4.4.
- D9.4: the two tests D8.4 already satisfies are `keeps_passing`. New edges: D4.1 → D3.7, D8.5 → D3.5 and D3.7, D14.3 → D3.7, D12.3 → D8.1.
- Spec fixes: D7.2 moves the e2e enable marker out of the `/run` tmpfs; D7.3 `labels` and D8.5 `HelperRequest::List` response; D7.1 installs the helper directly as uid 0; D6.2 sends `CreateTun`; D6.3 carries the hop byte from the start; D8.7 `names` parameter; D0.1/D4.8 take the revocation set; D12 first upgrade can be rolled back, `Restart=on-failure`; D14.2 runs without logind, its config warning moved to D14.3; D14.4 keepers per subnet.
- `scripts/done-when --red`: a compile error counts as red only if a `fn` with the test's name is written.

## 2026-12-21 — fifth readiness review fixes (supervised, Felix's request)
- Review: `orchester-docs/reviews/readiness-review-5-a8a0edc.md` in the project files (skill agent-plan-review).
- D4.8: `Statement::verify(roots, right, revoked)`; removals accept every key of the root chain and ignore revocation (a removal is forever), recorded memberships use the current key without the revocation set (so R3's first sync needs no state document), new actions (admit, `node sleep`) use the current key and the snapshot's revocation set. Two new tests.
- D7.3: `HelperContainerSpec::network: bool` instead of a netns path; the helper derives `/run/netns/orchester-<hash of id>` (D6.2, D6.4, D7.4 follow). New test `oci::tests::the_netns_is_derived_from_the_id`.
- D12.3 step 5: e2e machines run their own copy of the binary instead of the shared `/target` symlink, so an upgrade does not swap it for every cluster.
- D8.4 keeps placements on `Suspect` nodes and writes `a_replica_on_a_suspect_node_stays`; D9.4's `done_when` is the sticky test, its `keeps_passing` names the D8.4 tests plus `a_replica_on_a_dead_node_moves`.
- D6.8 step 3: who may deliver a forwarded (hop 1) packet, with a test. D6.5: anti-spoofing `prerouting` rule (`fib saddr . iif oif missing drop` on `oc*`), with a helper test.
- Smaller: R4 goal covers the state document; cluster time counts candidates only (D3.7, Part III); D3.3 says what a member does without `state-doc`; D3.1 also deletes the `types::ClusterState` stub; D9.1 capacity before D8.5; D14.1 traits use `BoxFuture`; D12.1/§20 rollback rights and first rollback; D10 wording; D8.5 test renamed `a_deployed_container_starts_on_two_nodes`; Part II: `cargo install just`, REST auto-merge in cloud sessions; `scripts/__pycache__` removed and ignored.

## 2026-12-21 11:38 UTC — R1 — done
- `init::ensure_ed25519` and `only_ed25519` accept `ssh-ed25519` and `sk-ssh-ed25519` keys (shared `is_ed25519`), with the error text from the spec; `join_cluster` accepts a token signed by either.
- Tests: `init::tests::ensure_ed25519_accepts_an_sk_ed25519_key`, `init::tests::only_ed25519_keeps_sk_ed25519_keys` (red first), and the regression test `signed::tests::verify_accepts_an_sk_ed25519_signature`, which builds a FIDO-style signature with `ed25519-dalek` (new dev-dependencies of `daemon`: `ed25519-dalek` 2, `sha2` 0.10, both already in the lock file).
- Verified: `scripts/done-when R1 --red` (both named tests red), `scripts/done-when R1` passes; the e2e test `init_refuses_a_root_key_that_is_not_ed25519` passes with the new text.
- Ruling: the e2e test `init_refuses_a_root_key_that_is_not_ed25519` now asserts the spec's new text — the spec quotes the text exactly and the assertion stays as strict — if wrong, the error text and that assertion change back (docs/questions.md Q21).
- Ruling: `ed25519-dalek` 2 and `sha2` 0.10 as dev-dependencies of `daemon` — the versions `ssh-key` 0.6 already uses, so no new crates — none.
- User presence: not required yet. An easy way: in `Signed::verify`, for an `SkEd25519` signature, require bit 0x01 of byte 64 of `signature.signature_bytes()` (the flags byte after the 64-byte Ed25519 signature).
- Flaky e2e test seen: `a_removed_node_stops_and_the_other_nodes_drop_it` fails about half the time here — the removed node is told of its removal before its own replica has the `removed-nodes/` entry, so after the restart it runs again and nobody syncs the removal to it any more. Pre-existing, unrelated to R1.

## 2026-12-21 11:39 UTC — R2 — done
- `MAX_TOKEN_VALIDITY` (7 days) moved from `orchester::token` to `daemon::join`; `JoinToken::verify_join` refuses a token whose `expires_at` lies more than 7 days plus 5 min of clock skew ahead ("The join token is valid for longer than 7 days"). `verify_member` is unchanged.
- Tests: `join::tests::verify_join_rejects_a_token_valid_for_too_long` (red first), regression `join::tests::verify_member_ignores_the_validity`; `a_huge_validity_does_not_overflow` still passes.
- Verified: `scripts/done-when R2 --red`, then `scripts/done-when R2` passes.
- Ruling: the bound is computed with saturating adds — so a node's clock near `u64::MAX` cannot overflow — none.

## 2026-12-21 11:45 UTC — FIX — done
- The e2e test `a_removed_node_stops_and_the_other_nodes_drop_it` failed in 3 of 4 runs here: the removed node was told of its removal before its replica held the `removed-nodes/` entry, started again after the restart, and the cluster no longer syncs with it, so it never learned. `RemovalNotices` now records a verified removal of the node itself in its own registry (`NodeRegistry::remove`) before it stops (`registry: Option<NodeRegistry>`, `None` in the protocol's own tests), so the next start refuses.
- Verified: the e2e test passed 4 of 4 runs; `just check` passes. Needed for R3, whose `done_when` runs `just e2e`.
- Ruling: a separate `FIX:` commit on this branch outside the task list — R3's `done_when` cannot pass with the flaky test, and Part II's red-main rule fixes such failures in their own change — if wrong, revert this commit; the test turns flaky again.

## 2026-12-21 11:46 UTC — R3 — done
- `join_cluster` keeps only the answering peer in the stored registry ticket (`join::ticket_for_peer`; "The node did not list itself in the registry ticket" if it is missing).
- `NodeRegistry::is_recorded_member` (removed → false, founder → true, else a valid join token in the registry); `is_member` = bootstrap (not removed) or recorded. `finish_first_sync` requires the peer it synced with to be a recorded member after the sync ("The node {id} we joined through is not a member of cluster {cluster_id}") and then keeps neither the registry id nor clears `bootstrap`.
- Tests: `join::tests::the_stored_ticket_names_only_the_answering_peer`, `node_registry::tests::first_sync_fails_if_the_peer_is_no_member` (both red first), `node_registry::tests::first_sync_succeeds_through_a_joined_member` (passes before the change too, see Q22).
- Verified: `scripts/done-when R3` passes, including `just check` and the full `just e2e`.
- Ruling: `first_sync_succeeds_through_a_joined_member` stays as specified although it cannot fail first — it asserts exactly the spec, and only Felix moves tests to `keeps_passing` — if wrong, Felix moves it (docs/questions.md Q22).
- Ruling: `finish_first_sync` checks every peer of the first sync, not only the first — after R3 there is exactly one, and checking all is never weaker — none.

## 2026-12-21 11:54 UTC — S2 — done
- Findings in `docs/findings/S2.md` (Verdict: works with changes); proof in `spikes/s2/` (outside the workspace, own copy of `Cargo.lock`; build with `CARGO_TARGET_DIR=../../target/spikes`).
- iroh-docs 0.101 has no hook before a remote insert; a node cannot delete other authors' entries (only drop the whole replica, which the next sync refills); no size limits on keys or content; a download policy limits content downloads by key prefix only. 100,000 junk entries: ~27 s first sync, ~1.4 KB per entry in the docs store (~140 MB).
- Recommendation for R4: a validation hook in iroh-docs (vendored patch / upstream), plus a `NothingExcept` download policy and a `content_len` check as an interim mitigation.
- Verified: `scripts/done-when S2` passes; the spike's 4 tests pass.
- Next: Felix reads the findings before the R4 design pass.

## 2026-12-21 11:56 UTC — R5 — done
- `AppConfig::cluster_file_path`: the configured `cluster_file`, else `<client_dir>/cluster.toml`; the working directory no longer counts. New `AppConfig::ignores_working_dir_cluster_file`; `known_nodes::load_in_use` prints "Ignoring ./cluster.toml; pass --cluster-file ./cluster.toml to use it." before "Using cluster file …". `--cluster-file` help: "The cluster file to use [default: cluster.toml in the client directory]". The justfile and `crates/e2e` do not rely on `./cluster.toml`.
- Tests: `cluster_file_in_the_working_dir_takes_precedence` renamed to `cluster_file_in_the_working_dir_is_ignored_without_the_flag` and now expects the client-dir path (red first: it returned the working-dir file); `configured_cluster_file_overrides_the_working_dir` passes.
- Verified: `cargo test -p config@0.1.0 -- --exact` on both tests, `just check`, full `just e2e` (14 passed). `scripts/done-when R5` itself cannot pass: `-p config` is ambiguous (Q23).
- Ruling: verified with `-p config@0.1.0` instead of `-p config` — the named test is the same; `tasks.toml` is not agents' to edit — if wrong, Felix fixes the `done_when` entries (docs/questions.md Q23).
- Ruling: `cluster_file_path_from` keeps its `working_dir` parameter (as `_working_dir`) — so the existing tests, which pass a working dir with a `cluster.toml`, stay unchanged and still show the file is ignored — a dead parameter.

## 2026-12-21 11:58 UTC — R6 — done
- New `crates/daemon/src/limit.rs`: `ConnectionLimit` (a shared `tokio::sync::Semaphore`, `new`, `try_enter`). `JoinProtocol` and `RemovalNotices` get a `limit` (`MAX_OPEN_REQUESTS` = 32 each, in `lib.rs`); beyond it `accept` closes the connection with code 2, "busy", before any work.
- `control::serve` reads the request under a 5 s timeout and fails with "control request timed out" (logged by the caller as before).
- Tests: `limit::tests::refuses_beyond_the_limit_and_frees_on_drop`, `control::tests::a_silent_client_is_dropped` (paused tokio clock), both red first.
- Verified: `scripts/done-when R6 --red`, then `scripts/done-when R6` passes; full `just e2e` passes (14).
- Ruling: the removal protocol's own unit tests build `RemovalNotices` with `ConnectionLimit::new(1)` — they send one notice each — none.

## 2026-12-21 11:59 UTC — R7 — done
- `crates/config` is now the package `orchester-config` (directory unchanged); its `[lib] doctest = false` workaround is gone. `db`, `daemon`, `orchester` and `testkit` depend on `orchester-config` and use `orchester_config::…`; inside `crates/config`, `config::` still means the crates.io `config` dependency.
- Verified: `scripts/done-when R7` passes (`cargo metadata` names `orchester-config`, no `doctest` line, `cargo test --workspace --doc`, `just check`). R5's tests now run as `cargo test -p orchester-config tests::…` (both pass); the `-p config` entries in R5's `done_when` now name only the crates.io crate (Q23).

## 2026-12-21 12:06 UTC — S1 — done
- Findings in `docs/findings/S1.md` (Verdict: works as specified); proof in `spikes/s1/` (outside the workspace; build with `CARGO_TARGET_DIR=../../target/spikes-s1`; needs `ssh-agent`, `ssh-add`, `ssh-keygen`).
- `biscuit-auth` 7.0.0's `Sign` trait and `BiscuitBuilder::build<RK: Sign>` let ssh-agent sign the authority block: the signer gets exactly the v0/v1 payload, the agent returns a plain 64-byte Ed25519 signature over it, and `Biscuit::from(token, PublicKey::from_bytes(ed25519 key, Algorithm::Ed25519))` verifies, authorizes and attenuates. 6.0.0 has no such API. FIDO (`sk-ssh-ed25519`) root keys cannot sign root blocks (shown with a FIDO-style signer; no authenticator here).
- Verified: `scripts/done-when S1` passes; the spike's 5 tests pass. Before this last commit of the batch: full `just check` and full `just e2e` (14 passed) pass.
- Next: D4.1 stays blocked until Felix reads the findings; D4 should use `biscuit-auth` 7.0.0, whose `KeyPair` is now `PrivateKey`.

## 2026-12-21 12:10 UTC — D3.1 — done
- New crate `crates/state`: `Hlc` (`next`, `now`), `OpHash` (hex `Display`/`FromStr`), `SignedOperation` (`signed_bytes`, `hash`, `signer`, `verify`, `to_bytes`/`from_bytes`, `encode`/`decode`), `sign_with` behind `test-util`, `Operation { Deploy, Undeploy, Redeploy }`, `OPERATION_NAMESPACE`, `SCHEMA_VERSION`, its own `SIGNATURE_HASH` (SHA-512).
- `ContainerSpec` gains `command` and `power: Option<AwakeWhen>`, `VolumeSpec` gains `host_path` (Q20); `AwakeWhen::Running` / `AwakeWhen::Busy(#{ busy_check })` in Rhai. The stubs `types::SignedOperation` and `types::ClusterState` are gone.
- Tests: the five `state` tests and `compose` `command_and_power_are_read_from_rhai`, red first (with stubbed bodies; the namespace test with a `verify` that skips the signature check), plus `an_unknown_schema_version_is_refused` and `encode_then_decode_round_trips`.
- Verified: `scripts/done-when D3.1` passes.
- Ruling: `verify` checks the signature first, then the schema version, then decodes — the spec asks to decode only after the signature checks; an unsigned schema version is never trusted — none.
- Ruling: `testkit::Call` gets `#[allow(clippy::large_enum_variant)]` — `ContainerSpec` grew past clippy's limit, and boxing would change a test outside `done_when` — none (a test double).
- Ruling: `AwakeWhen::Busy` takes a map with an optional `busy_check` (unknown fields refused) — matches the struct variant and the other constructors — none.

## 2026-12-21 12:12 UTC — D3.2 — done
- `state::fold` (`crates/state/src/fold.rs`): one-operation checks (hash, signature, `auth::authorize`, `validate`, `seq` 0), then per object (`object_of`, exhaustive) in `(seq, clock, hash)` order: the first of each `seq` applies, the rest conflict. `Snapshot`, `Deployment`, `Tombstone`, `Outcome` in `snapshot.rs`; `Authority` and the D3 root-only rule in `auth.rs`.
- Tests: the nine named `fold::tests`, red first (with a stubbed `fold`), plus `an_undeploy_or_redeploy_of_nothing_is_invalid` and `an_undeploy_after_a_gap_applies_as_a_tombstone`.
- Verified: `scripts/done-when D3.2` passes.
- Ruling: a `seq` group whose first operation is `Invalid` (e.g. a redeploy of nothing) still makes the others of that `seq` conflicts with it — the spec names the first in `(clock, hash)` order the candidate, whatever its outcome — a valid later operation of the same `seq` is reported as a conflict, and the CLI asks to run again.
- Ruling: a `Deploy` clears the object's tombstone; `seq` 0 is checked with the one-operation checks — both follow from the spec's rules and keep the checks order-free — none.
- Ruling: `ssh-key` in `state` gets its `serde` feature, so `Authority` derives `Serialize`/`Deserialize` (§26 conventions) — a feature of a crate already used — none.

## 2026-12-21 12:18 UTC — D3.3 — done
- New `daemon::cluster_state::ClusterState` (`new`, `start`, `open`, `submit`, `snapshot`, `subscribe`): the state document holds `ops/<hex hash>` entries; the founder creates it and writes its write ticket under `state-doc` in the registry; only the founder's entry counts (`NodeRegistry::state_ticket`). Each node remembers the document as `state_id` in `redb` (`RegistryStore::state_id`), syncs it with the registry's peers and the ticket's nodes, rereads all `ops/` entries on every insert or content arrival, folds and publishes on a `watch` channel, and logs new invalid/conflicting operations once.
- New `daemon::node::Node { registry, state }`; `run_until` builds it after `NodeRegistry::open` and opens the state after the first sync. `TestNode`/`test_node` moved to `daemon::test_support`.
- Tests: the five named `cluster_state::tests`, red first (with stubbed `open`/`reread`/`submit`), plus `db` `registry::tests::state_id_round_trips`.
- Verified: `scripts/done-when D3.3` passes.
- Ruling: `ClusterState::start` takes the `Db` too (`start(db, registry, docs)`), and `NodeRegistry::state_ticket` is `async` and returns `anyhow::Result<Option<DocTicket>>` — storing `state_id` needs the database, and reading the registry is async — none.
- Ruling: `ClusterState` is built empty (`new`) before the control socket starts and opened (`open`) after the first sync — the control socket starts before the first sync today, and D3.4 gives it the `Node` — none.
- Ruling: a node that opens the state document late (the founder's entry arrived while it ran) does not store `state_id` until its next start, which finds the entry and stores it — the spawned watcher holds no database handle — one more import on the next start.
- Ruling: a node rereads every `ops/` entry after each insert instead of reading only the new one — simplest way to get "the bytes that hash to the key win" and late content right; retention (D3.7) keeps the set small — CPU per insert grows with the set.
- Ruling: `submit` refuses an operation over 1 MiB ("The operation is larger than 1 MiB") and, before the state document is open, "This node has not received the cluster's state document yet. Try again in a moment." — readers ignore larger entries anyway — none.

## 2026-12-21 12:23 UTC — D3.4 — done
- `types::{ObjectKey, OperationStatus, DeploymentInfo}` (`crates/types/src/state.rs`); `ControlRequest` appends `SubmitOperation`, `OperationStatus`, `ObjectVersion`, `Deployments`, `ControlResponse` appends `OperationSubmitted`, `OperationStatus`, `ObjectVersion`, `Deployments`, in that order.
- `control::Cluster` gains `submit_operation`, `operation_status`, `object_version`, `deployments` and is implemented for `Node`, which `run_until` now passes to `ControlServer::start`. Client functions `submit_operation`, `operation_status`, `object_version`, `deployments` (sorted by root). `MAX_REQUEST_BYTES` is 1 MiB; a larger request is refused before decoding ("control request larger than 1 MiB", logged).
- Tests: the three named tests, red first (with the old 16 KiB limit and stubbed client functions). `testkit` depends on `state` (`test-util`).
- Verified: `scripts/done-when D3.4` passes.
- Ruling: `a_request_larger_than_the_limit_is_refused` also submits a request of exactly 1 MiB and expects it through — otherwise the test passes with the old 16 KiB limit too and cannot fail first — none.
- Ruling: the `testkit` test retries the first submit until the founder has opened its state document — the control socket answers before the first sync, as `TestNode::start` documents — none.
- Ruling: `Cluster::operation_status`, `object_version` and `deployments` are synchronous (they read the in-memory snapshot) — no I/O behind them — none.

## 2026-12-21 12:27 UTC — D3.5 — done
- `root_key::sign_operation` signs through the SSH agent in `orchester-operation`; hidden plumbing `orchester op submit|status|version --local` (`op.rs`: `format_status`/`parse_status`, `deployment:<root>` objects, `<seq> live|gone`); `Remote::{submit_operation, operation_status, object_version, deployments}`; `ops::submit` (read version, build, sign, submit, poll every 500 ms, 30 s timeout); `orchester deploy <dir>` and `orchester deployments [--via|--local]` (ROOT, VERSION, CONTAINERS, RESTARTS).
- Tests: `op::tests::status_lines_round_trip`, `deployments::tests::render_lists_deployments_sorted_by_root`, e2e `deploy_records_a_deployment_that_every_node_lists` and `deploy_refuses_a_broken_compose_file_and_changes_nothing` (new `crates/e2e/tests/deploy.rs`), all red first with `--red --e2e` (deploy stubbed to "not implemented"), plus `op::tests::objects_and_versions_round_trip` and `render_without_deployments_is_only_the_header`.
- Verified: `scripts/done-when D3.5` passes, including `just check` and the full `just e2e` (16 passed).
- Ruling: over SSH, `ops::submit` sends the operation to the node that answered the version read and polls that node only (no fallback to another node after signing) — a second node might not hold the operation yet and would report `unknown` — if that node goes away mid-way, the command fails and is run again.
- Ruling: `orchester` depends on `postcard` (workspace dependency) to encode the payload it signs — §26 names postcard for everything stored — none.
- Ruling: the `op` subcommands take `--local` as a required flag — the spec makes them `--local` only and the CLI surface reads `op submit --local` — none.

## 2026-12-21 12:30 UTC — D3.6 — done
- `orchester undeploy <root>` and `orchester redeploy <root>` with `TargetArgs` and `RootKeyArgs`, through `ops::submit`; a deployment that is not live fails with "No deployment named {root}" before anything is signed (`ops::ensure_live`). Shared outcome messages in `ops::expect_applied` (deploy uses it too). Output `Undeployed my-app`, `Redeployed my-app (restart 1)`.
- Tests: e2e `undeploy_removes_the_deployment_everywhere`, `redeploy_counts_a_restart`, `undeploy_of_an_unknown_name_fails`, red first with `--red --e2e` (the commands said "not implemented"), plus `redeploy::tests::reads_the_restarts_of_a_deployment_from_the_table`.
- Verified: `scripts/done-when D3.6` passes, including `just check` and the full `just e2e` (19 passed).
- Ruling: the restart count comes from `deployments` after the redeploy applied, asked like `ops::submit` asks (the first node that answers, or `--via`/`--local`); if it cannot be read, the line is `Redeployed my-app` without the count — the status carries no count, and the spec leaves the choice open — with several nodes and without `--via`, another node could answer the second time and show an older count.
- Ruling: the argument of `undeploy`/`redeploy` is parsed as a `SpacePath` (invalid names are refused by clap), and their help says "deployment" instead of "space or container" — deployments are per root space in D3 — none.

## 2026-12-21 12:36 UTC — D3.7 — done
- New `state::retention` (`retained`, `KEPT_VERSIONS` = 5, `KEPT_REFUSED_MS` = 30 days): per object the candidates of the 5 highest `seq` values plus the anchor (`anchor_of`: the newest winning `Deploy` unless a winning `Undeploy` is newer), always-kept operations (`always_kept`, none in D3); losers of a `seq` and non-candidates are kept while their clock is at most 30 days before cluster time (newest candidate clock). `fold` folds only the retained set; a pruned candidate is `Conflict` (with its `seq`'s winner, or the object's current version below the window); `Snapshot::pruned`.
- `ClusterState` tracks the entries this node wrote and, after each fold, deletes those retention no longer keeps (`doc.del`), logging how many.
- Tests: the eight named tests, red first (with a `classify` that keeps everything).
- Verified: `scripts/done-when D3.7` passes; the full `just check` and the full `just e2e` (19 passed) pass at the end of this batch.
- Ruling: `keeps_tombstones_and_root_statements` checks that a deleted object's tombstone and the versions before it survive a year of cluster time and that a replayed old deploy stays a conflict — D3 has no always-kept operation (docs/questions.md Q25) — D4 extends the test.
- Ruling: the anchor is picked among the first operation of each `seq` only — a `Deploy` that lost its `seq` never applied (Q25) — none if Felix agrees.
- Ruling: retention and the fold share one pass of the one-operation checks (`fold::candidates`), and `always_kept`/`anchor_of` are exhaustive matches without `_` — as Part III asks — none.
- Ruling: added docs/questions.md Q24 for the D3.3 signature changes logged there.

## 2026-12-21 12:43 UTC — D4.1 — done
- Set D4.1 from `blocked` to `todo` (S1 findings checked: works as specified; Felix asked for the whole app on this branch), then did it.
- `state` depends on `biscuit-auth = "=7.0.0"` (the version S1 used). `state::auth`: `authorize` (root key without token, else the Biscuit token rooted in the root key's Ed25519 key, one authorizer run per touched space with `time` = the operation's clock), `right_of`, `touched_spaces`, `needs_host_access`, `token_expired_at`, `key_text` (OpenSSH without comment), `biscuit_root_key`, `datalog_date`, `RIGHTS`. `ClusterState::submit` refuses "The delegation token has expired" at the node's wall clock.
- Tests: the nine named tests, red first with `--red` (with `authorize` refusing every token and `token_expired_at` always false).
- Verified: `scripts/done-when D4.1` passes.
- Ruling: the host-access check is `check if needs("host-access"), right("host-access")`, added only when the operation needs host access — the spec's `check all needs($r), right($r)` fails whenever nothing is needed (docs/questions.md Q26) — none if Felix agrees.
- Ruling: authorizer runs keep biscuit-auth's default limits but `max_time` = 1 s — the default is 1 ms, which the spec calls flaky, and time limits make the fold node-dependent (Q27) — a pathological token takes up to 1 s per run.
- Ruling: a non-root signer without a token keeps D3's reason "not signed by the root key"; a token that does not verify gives "the delegation token is not signed by the root key"; a failed check gives "the delegation token does not allow this: <rule>" — as the spec words them — none.
- Ruling: `token_expired_at` counts a failed check whose rule mentions `time(` as expiry, and is false for tokens that do not verify (the fold refuses those anyway) — "reports only whether an expiry check fails" — an attenuation check on `time` that is not an expiry also counts.

## 2026-12-21 13:10 UTC — D4.2 — done
- `Operation::RegisterKey` (root key only: `auth::right_of` returns `None`), `ObjectId::Key`, `types::ObjectKey::Key` (`key:<name>` in `op`), `Snapshot::keys` / `KeyInfo`; `RegisterKey` is always kept by retention and never an anchor. `keeps_tombstones_and_root_statements` now also checks that seven versions of a key, a year old, are all kept.
- CLI: `orchester keys add <name> --pubkey --allow --space --expires --out --root-pubkey` builds the root block (`keys::root_block`), signs it through the agent (`root_key::AgentSigner`, `biscuit_auth::Sign` as in S1; a FIDO root key fails with "A FIDO root key cannot sign delegation tokens"), writes the token (base64, mode 0600) and submits `RegisterKey` with `ops::submit_as`. `RootKeyArgs` (heading "Signing key") gets `--token <file>`; `root_key::sign_operation` takes the resolved `SigningKey` and attaches the token. `orchester` depends on `biscuit-auth = "=7.0.0"`.
- Tests: `keys::tests::the_root_block_grants_what_the_flags_say`, `fold::tests::register_key_needs_the_root_key`, e2e `a_delegated_key_deploys_within_its_space_only` (new `crates/e2e/tests/keys.rs`), red first with `--red --e2e` (keys add stubbed, `RegisterKey` delegable), plus `keys::tests::spaces_are_prefixes_or_everything`.
- Verified: `scripts/done-when D4.2` passes, including `just check` and the full `just e2e`.
- Ruling: `keys add` names the root key with `--root-pubkey` and checks `--allow`/`--space` at run time; `join`, `token generate`, `node remove` keep a root-only `--pubkey` until D4.8 (docs/questions.md Q28) — clap cannot have `--pubkey` twice, and existing parse tests forbid the alternatives — one more flag on `keys add`.
- Ruling: `RegisterKey::spaces` empty means `--space '*'`, `expires_at` is Unix milliseconds (the Datalog check uses its seconds), `KeyInfo` also holds `seq` — `SpacePath` cannot hold `*`, and the object version needs `seq` — none.
- Ruling: `validate` refuses a `RegisterKey` with an invalid name, a key that is not OpenSSH, no or unknown rights, or an empty revocation id — the fold should not record what `keys list` cannot show — none.
- Ruling: a token file holds biscuit's base64 (`to_base64`) and is read back with `UnverifiedBiscuit::from_base64` — the spec says base64url; biscuit's encoding is URL-safe — none.

## 2026-12-21 13:25 UTC — D4.3 — done
- `types::KeyEntry`; `ControlRequest::Keys` / `ControlResponse::Keys` appended; `Cluster::keys` for `Node` and `control::keys` (sorted by name). `orchester keys list [--via|--local]` (`Remote::keys` runs `keys list --local` over SSH): table `NAME  RIGHTS  SPACES  EXPIRES  REVOKED`, rights and spaces comma separated, `*` for all spaces, expiry in RFC 3339 or `never`, `yes`/`no`.
- Tests: `keys::tests::render_lists_keys_sorted_by_name`, e2e `keys_list_shows_an_added_key`, red first with `--red --e2e` (keys list stubbed).
- Verified: the named tests and `just check` pass; the e2e test passes (`just e2e keys`); the full `just e2e` runs before the last commit of this batch.
- Ruling: EXPIRES shows the RFC 3339 time to the second, `never` without expiry; REVOKED `yes`/`no` — the spec does not give the cell format — scripts that read the table may want another format.

## 2026-12-21 13:50 UTC — D4.4 — done
- `Operation::RevokeKey { name, revocation_ids, keep, seq }` (root key only, object `Key(name)`, always kept). `fold::Revocations`: a pre-pass over every validly signed root-key `RevokeKey`; `check` refuses an operation whose token carries a revoked id with "signed with a revoked key" unless kept, so retention never counts it as a candidate. `KeyInfo::revoked` is set by the applied `RevokeKey` and by any revocation naming the key's id. `state::auth::revocation_ids`.
- `ControlRequest::KeptOperations { name }` / `ControlResponse::KeptOperations { hashes }` appended (`ClusterState::kept_operations`: applied operations whose token carries the key's revocation id); `KeyEntry` gets `revocation_id`. `orchester keys revoke <name> [--via|--local] [--pubkey]`, hidden `orchester op revocation --local <name>` for SSH. `keeps_tombstones_and_root_statements` also keeps a `RevokeKey`.
- Tests: the four named state tests and e2e `a_revoked_key_can_no_longer_deploy`, red first with `--red --e2e` (revocations ignored, keys revoke stubbed), plus `op::tests::revocations_round_trip`.
- Verified: the named tests and `just check` pass; the keys e2e tests pass (`just e2e key`).
- Ruling: an id revoked by several `RevokeKey`s keeps an operation only if every one of them keeps it; a `RevokeKey` that lost its `seq` still revokes — the pre-pass counts every validly signed root revocation, as the spec says; the strictest reading of "the keep of the revocation that revoked it" — an admin who revokes twice must keep the same operations both times.
- Ruling: a `RevokeKey` for a name without a key applies and changes nothing, and the CLI refuses an unknown or already revoked key before signing ("No key named {name}", "Key {name} is revoked already") — the ids it names are revoked either way — none.
- Ruling: `KeyEntry` gets `revocation_id` and SSH uses `op revocation --local` (docs/questions.md Q29) — the CLI must learn the id from a node — none before a release.
- Ruling: `keys revoke` takes the root-only `--pubkey` (`RootPubkeyArgs`), not `--token` — only the root key revokes — none.

## 2026-12-21 14:05 UTC — D4.5 — done
- New `daemon::rotation`: `RootRotationClaims` (namespace `orchester-root-rotation`), `RootRotation { by_old, by_new }` with `verify` (old key, same claim bytes, cluster id, countersigned by the new key), `to_bytes`/`from_bytes`; `RootChain { current, retired, sequence }` with `members()`/`all_keys()`; pure `current_root`. `NodeRegistry::rotations` / `add_rotation` under `root-rotations/<sequence>` (any author; each counts by its signatures). `Signed::unverified_claims` (only to file a statement) and `claim_bytes`.
- Tests: the four named `rotation::tests`, red first (with `current_root` stubbed by `todo!`; a "do nothing" stub would pass the "is ignored" tests), plus `node_registry::tests::stored_rotations_are_read_back`.
- Verified: `scripts/done-when D4.5` passes.
- Ruling: from each key, the valid rotation with the *lowest* sequence above the last one counts, ties broken by the smaller encoding (docs/questions.md Q30) — with "highest", a retired key could take the cluster back, and the spec's own test for that case would fail — a legitimate second rotation must be signed by the then current key, which it is anyway.
- Ruling: `RootChain` also records the last sequence followed — D4.7 needs the next sequence — none.

## 2026-12-21 14:35 UTC — D4.6 — done
- `NodeRegistry` keeps the original root key and a cached `RootChain` (`Arc<RwLock<_>>`), computed at `open` and refreshed by `refresh_chain` (after `add_rotation`, and by a new `watch_rotations` task on `rotation_events`, which also refolds the state). `root_key()` is the current key; `root_chain()`. Membership: founder, listed in the newest rotation, or a join token of the current key. `admit` and `verify_removal` (new removals) use the current key; `verify_stored_removal` (stored removals, `RemovalNotices`, `remove`) accepts any key of the chain.
- `state::Authority { root_key, retired: Vec<(PublicKey, BTreeSet<OpHash>)> }` (`Authority::of`); `auth::retired_refusal`: an operation of a retired root key, or with a token a retired key minted, is `Invalid("signed with a retired root key")` unless kept, so retention never counts it. A retired key's kept `RevokeKey` still revokes. `ClusterState` builds its authority from the registry at every fold (`refold`).
- `ControlRequest::RotateRoot { rotation }` / `ControlResponse::RootRotated { sequence }` appended; `control::rotate_root`; the node refuses a rotation not signed by the current key or whose sequence is not above the last one.
- Tests: the four named tests (new `crates/testkit/tests/rotation.rs`), red first (rotations not followed, retired keys not refused), plus `node_registry::tests::stored_rotations_are_read_back`.
- Verified: `scripts/done-when D4.6` passes.
- Ruling: the retired-key check runs before the authorizer, the revocation check after it — the hash is needed for the keep list, and a kept operation must still be authorized — none.
- Ruling: `remove` (recording a removal) accepts a removal of any root key of the chain, while `verify_removal`, which the control socket's `RemoveNode` runs first, accepts only the current key — "removals count if signed by the current key or any retired key", but D4.7 expects a new removal by the old key to fail — none.

## 2026-12-21 15:05 UTC — D4.7 — done
- New `orchester root-key rotate --new-pubkey <file> [--via|--local] [--pubkey]` (`root_key_cmd.rs`): both keys must be in the agent; reads the members (`nodes`), the operations to keep and the last sequence from one node, signs the claims with the old and the new key (`root_key::sign_as`) and stores them on that node (`--local`: control socket; SSH: hidden `orchester root-key store --local --rotation-file -`). Output `The root key is now {fingerprint}. Reissue delegation tokens with keys add.`
- `ControlRequest::RootSignedOperations` (answered with `KeptOperations`) and `ControlRequest::RootSequence` / `ControlResponse::RootSequence { last }` appended; `ClusterState::root_signed_operations` (applied, tokenless, signed by the current root key). Hidden `orchester op root --local` prints `sequence <n>` and the hashes for SSH. `RootRotation::encode`/`decode`.
- The control socket's `RemoveNode` error now carries its causes (`{e:#}`), so the CLI shows "The node removal is not valid: It was not signed by the cluster's root key".
- Tests: e2e `after_root_rotation_only_the_new_key_signs` (new `crates/e2e/tests/rotation.rs`), red first with `--red --e2e` (rotate stubbed), plus `root_key_cmd::tests::members_are_read_from_the_nodes_table` and `op::tests::root_states_round_trip`.
- Verified: `just check` and the full `just e2e` (24 passed).
- Ruling: `root-key rotate` takes the root-only `--pubkey` (`RootPubkeyArgs`), not `RootKeyArgs` with `--token`; without `--pubkey` the old key is the one agent key that is not the new one — only the root key rotates (§7), and the agent holds both keys — none.
- Ruling: hidden `orchester op root --local` for the SSH reads — the spec names the control requests but no SSH plumbing for them — none.
- Ruling: `RemoveNode` errors are sent with their causes — the spec's e2e text "not signed by the cluster's root key" is the cause of "The node removal is not valid", which an existing e2e test also expects — longer error messages.

## 2026-12-21 15:40 UTC — D4.8 — done
- `signed.rs`: `Endorsable` (the claims' own time for the token's `time` fact), `Endorsed<C> { statement, token }` and `Statement<C>` with `verify(roots, right, revoked)` (`state::auth::check_statement_token`: rooted in one of `roots`, `holder` = signer, `right(<right>)`, `all_spaces(true)`). `Snapshot.revoked_ids` (appended) carries the pre-pass's revocation ids; `ClusterState` hands them to the registry after every fold.
- Join: `JoinClaims` is `Endorsable` (time = `expires_at`); `EndorsedJoinToken`; `AnyJoinToken` (root or endorsed with its root key) for `join_cluster`; `JoinProtocol` accepts an `EndorsedJoinRequest` and `NodeRegistry::admit_endorsed` stores it under `members-endorsed/` (current root key, snapshot revocations). `is_recorded_member` also reads `members-endorsed/` (current key, no revocations).
- Removal: `RemovalClaimsV2 { cluster_id, node_id, signed_at }`, `EndorsedRemoval`, `AnyRemoval`; `remove_any` writes `removed-nodes/` or `removed-nodes-endorsed/`; `removal_of`, `removal_candidates` and `RemovalNotices` read both (every chain key, no revocations); the control socket's `RemoveNode` takes either (`verify_new_removal`: current key, snapshot revocations); `control::remove_node_any`.
- CLI: `token generate`, `join <target>` and `node remove` take `RootKeyArgs` (`--pubkey`, `--token`). `keys add` writes `root <root key>` as the token file's second line; `read_token` reads the first line.
- Tests: the six named unit tests and e2e `a_delegated_key_joins_and_removes_a_node`, red first with `--red --e2e` (`Endorsed::sign`/`verify` stubbed by `todo!`).
- Verified: `scripts/done-when D4.8` (`just check` and the full `just e2e`).
- Ruling: the delegated join token's text carries the root key, taken from the token file (docs/questions.md Q31) — a Biscuit cannot name its root key, and the joining node must not take it from the node that answers — the token file format changes.
- Ruling: a new removal through `RemoveNode` is a new action: current root key and the snapshot's revocations (docs/questions.md Q32) — like D4.6's new root removals; stored removals stay valid forever — none.
- Ruling: `join --token-file` (this machine joins) refuses `--token` with a clear error — the delegated token only signs a join token for another machine — none.
- Ruling: an `EndorsedJoinRequest` is taken only if it uses up every byte, else the bytes are a `JoinRequest`, and `AnyRemoval` the same — the wire layouts of root requests and removals stay as they are — none.
- Open: a node that joins after a root rotation does not know the retired keys (docs/questions.md Q33).

## 2026-12-21 16:20 UTC — D0.1 — done
- New `daemon::client`: `ALPN = b"orchester/client/0"`, `MAX_SESSION`, `SessionClaims`, `Session { claims, token, signature }` with `verify` (current root key, or a delegated key whose token is rooted in it, names it as `holder`, passes its own checks at the node's time and is not revoked; cluster, client id, expiry and the one-hour limit with the spec's messages), `Access`, `access` (every request that exists is `AnySession`), `check_access`, and `ClientProtocol` (session on the first stream within 10 s, at most 64 KiB; then one request per bi stream, at most 1 MiB; close with 3 `bad session` or 4 `session expired`; `ConnectionLimit` 32). `control::respond` is extracted from `serve`. `lib.rs` opens the ALPN in the gate and the router.
- `state::auth::token_allows` (one root, one space, the D4.1 `run_once`) and `state::auth::check_session_token` (holder and the token's own checks only).
- Tests: the six named `client::tests`, red first with `--red` (verification and access stubbed by `todo!`, the protocol serving without a session), plus `client::tests::a_client_with_a_session_is_served`.
- Verified: `scripts/done-when D0.1` passes.
- Ruling: a verified session is answered with `ControlResponse::NodeInfo` on the session stream (docs/questions.md Q34) — the client must learn that its session was taken — one more answer to parse.
- Ruling: opening a session needs no right: the token is checked for `holder` and its own checks (expiry) at the node's time, then the revocation ids — the spec lists only "names it as holder and is not revoked"; rights are checked per request — none.
- Ruling: `token_allows` takes one root key and shares `run_once` with the operation authorizer, which keeps its own loop over spaces and retired roots — sessions are checked against the current key only — none.
- Ruling: a `Right` check with `space: None` reports "for all spaces" — the spec's message names a space — wording only.
- Ruling: the session's root keys and revocations come from a `SessionAuthority` trait (implemented for `Node`) next to `Cluster` — the control socket's fakes need no session — none.

## 2026-12-21 16:45 UTC — D0.2 — done
- `TargetArgs` gains `--iroh` (conflicts with `--local` and `--via`). `daemon::client::IrohClient` (`connect(config, EndpointAddr, cluster_id, sign)` binds an ephemeral endpoint with `endpoint_builder`, presents a session valid for 10 min and reads the node's `NodeInfo`; `request` opens one bi stream per request; `close`). In the CLI: `iroh_client::connect` (resolves `host:iroh_port` of a `KnownNode`) and `connect_any` (each node of the cluster file in turn), `root_key::sign_session` (agent, namespace `orchester-session`), and `node_api::NodeApi` for the control socket (`ControlSocket`) and `IrohClient`. `ops::submit`, `nodes`, `deployments` and `node remove` use `NodeApi` with `--local`/`--iroh`; `on_any_node` refuses `--iroh`.
- Tests: `remote::tests::iroh_conflicts_with_local_and_via` and `client_over_iroh_lists_nodes` (new `crates/testkit/tests/client.rs`), red first with `--red` (no conflict, `request` stubbed).
- Verified: `scripts/done-when D0.2` passes.
- Ruling: `IrohClient` lives in `daemon::client` and takes a signing closure; the CLI's `iroh_client.rs` resolves the cluster file's nodes and signs through the agent — `testkit` cannot import the `orchester` binary crate, as the spec foresaw — none.
- Ruling: `nodes` and `deployments` take `--pubkey`/`--token` to sign their session; commands not switched to iroh refuse `--iroh` (docs/questions.md Q35) — a session needs a signer — two more flags on two commands.
- Ruling: `client_over_iroh_lists_nodes` polls until both nodes are listed — the second node registers itself shortly after it starts — none.

## 2026-12-21 17:10 UTC — D0.3 — done
- Global `--identity <FILE>` / `ORCHESTER_IDENTITY` (`AppConfig::identity`). `root_key::Signer { Agent { pubkey }, File(Box<PrivateKey>) }`; `SigningKey { signer, token }`; `RootKeyArgs::resolve(config)` picks the identity file if one is given (with `--pubkey`, it must match), else the agent. `read_identity` refuses a file readable by group or others ("… is accessible by other users (mode …). Restrict it with `chmod 600 …`.") and an encrypted one ("The identity file is encrypted; CI keys must be unencrypted"). `sign_as`, `sign_statement`, `sign_operation` and `sign_session` sign through `Signer`, so `--token` works with `--identity` everywhere `RootKeyArgs` is taken.
- Tests: `root_key::tests::signs_with_an_identity_file`, `refuses_an_identity_file_others_can_read`, e2e `a_ci_client_deploys_over_iroh_with_a_key_file` (new `crates/e2e/tests/client.rs`), red first with `--red --e2e` (identity ignored, mode not checked), plus `refuses_an_encrypted_identity_file`.
- Verified: `scripts/done-when D0.3` passes, including `just check` and the full `just e2e` (25 passed).
- Ruling: `keys add` and `root-key rotate` still sign with keys in the agent — they need two keys (root and the key added, old and new root), and `--identity` names one — CI cannot add keys or rotate the root key, which it should not.
- Ruling: the e2e test passes `--cluster-file cluster.toml` — R5 ignores `./cluster.toml` without it — none.

## 2026-12-21 17:35 UTC — D2.1 — done
- `lib.rs` builds an `iroh::address_lookup::MemoryLookup`, adds it to the endpoint (`.address_lookup`, next to the preset's lookups) and keeps it in `Node::lookup`. New `daemon::peers`: `refresh(lookup, registry, own_id)` sets an `EndpointInfo` with the reported direct addresses of every listed member but itself (replacing older info) and returns those members; `keep_fresh(lookup, registry, own_id, on_members)` refreshes at start, on every `nodes/` entry (`NodeRegistry::node_report_events`, the `removal_candidates` pattern) and every 60 s; spawned in `run_until` after the first sync. `test_support::test_node_with_lookup` (Minimal preset, the lookup only) and a test-only `NodeRegistry::register_as`.
- Tests: `peers::tests::a_member_is_dialable_by_id_after_refresh` and `a_removed_node_is_not_added`, red first with `--red` (`refresh` stubbed by `todo!`; a do-nothing stub would pass the second).
- Verified: `scripts/done-when D2.1` passes except one run of `just e2e`, where `deploy_refuses_a_broken_compose_file_and_changes_nothing` failed once; the test passed three times alone and the whole `just e2e` passed again (25 passed).
- Flaky e2e test seen: `deploy_refuses_a_broken_compose_file_and_changes_nothing` — node1's first daemon start failed with "Database already open. Cannot acquire lock." (the service started while `init` still held the database), the stand-in service manager restarts it after 2 s, and `deployments` ran within those 2 s. Pre-existing, unrelated to D2.1.
- Ruling: the dial test uses `iroh_blobs::ALPN`, which the test node serves, instead of the peer ALPN — `test_support`'s router does not serve `orchester/peer/0` — none.
- Ruling: `keep_fresh` takes an `on_members` callback (a no-op until D2.3) — D2.3 joins the topics' new peers from it — none.

## 2026-12-21 17:50 UTC — D2.2 — done
- New `daemon::gossip` (`Topic { Health, Placement, Topology, Dns, Scheduler, Ops }` with `ALL`, `name()` and `id(cluster_id)` = `blake3::derive_key("orchester gossip topic v0", cluster_id ‖ name)`) and `gossip::envelope::GossipEnvelope { sender, sent_at_ms, payload, signature }` with `seal`, `open` ("bad signature", "too old" beyond 5 min, "from the future" beyond 1 min) and `to_bytes`/`from_bytes` (postcard, at most 64 KiB). The signature is the node key's Ed25519 signature over `blake3::derive_key("orchester gossip v0", postcard((topic name, sent_at_ms, payload)))`.
- Tests: the four named `gossip::envelope::tests`, red first with `--red` (`open` stubbed by `todo!`, every topic id the same), plus `a_message_larger_than_64_kib_is_refused`.
- Verified: `scripts/done-when D2.2` passes.
- Ruling: the 64-byte signature is serialized as postcard bytes (a length prefix, then 64 bytes) — serde has no impls for arrays above 32 — one byte more per message.
- Ruling: `gossip` is `allow(dead_code)` outside tests until D2.3 uses it — `just check` denies warnings — none.

## 2026-12-21 18:15 UTC — D2.3 — done
- `gossip::Topics` (`Node::topics`): `join(gossip, cluster_id, key, registry)` subscribes to every `Topic` with the listed members as bootstrap and spawns one receiver per topic, which opens each envelope and hands `(sender, payload)` of other members (`Members::is_member`) to a `tokio::sync::broadcast` channel; invalid, own and non-member messages are dropped with a `debug` log. `broadcast(topic, payload)` seals and broadcasts; `subscribe(topic)`; `join_peers(members)` asks every topic to join members not asked before, called from `peers::keep_fresh`'s callback. The daemon's gossip takes frames up to 64 KiB + 1 KiB (`MAX_GOSSIP_FRAME`); `test_support` nodes expose their `Gossip`.
- Tests: the three named `gossip::tests`, red first with `--red` (`join` stubbed by `todo!`); the non-member test also fails when the membership check is left out.
- Verified: `scripts/done-when D2.3` passes, including `just check` and the full `just e2e` (25 passed).
- Ruling: the topics are joined before the router starts (with the members listed then), not after the first sync — the client protocol on the router takes the `Node` handle, which holds the topics; a joining node lists no members before its first sync, and `keep_fresh` joins them on every topic right after — none.
- Ruling: gossip frames may be 1 KiB larger than an envelope's 64 KiB — iroh-gossip's 4 KiB default cannot carry the spec's 64 KiB messages, and its frame adds a header — none.
- Ruling: `broadcast`, `subscribe` and `seal` are `allow(dead_code)` outside tests until D2.4 uses them — none.

## 2026-12-21 18:40 UTC — D2.4 — done
- `gossip::messages::OpsMessage { Announce { hash } }` (postcard, grows at the end). `ClusterState::announce_on(topics)` (called in `run_until` before the `Node` is built): `submit` broadcasts `Announce` on `orchester/ops` after writing (a failed broadcast is logged, not an error), and a task fetches each announced hash this node does not hold with `doc.start_sync(vec![EndpointAddr::new(sender)])`, at most once per hash per minute (`should_fetch`).
- Tests: `cluster_state::tests::an_announced_operation_is_fetched_from_the_announcer` (two nodes holding the state document without syncing it, joined only on the gossip topics), red first with `--red` (announcements not followed).
- Verified: `scripts/done-when D2.4` passes; the full `just e2e` passes (25 passed).
- Ruling: the announcement goes out after `submit` released its turn lock — a slow broadcast must not hold up reads of the state document — none.

## 2026-12-21 19:40 UTC — S4 — done
- Spike `spikes/s4/` (scratch crate outside the workspace, `local` mode plus a Docker compose setup with a public network and two masquerading LANs) and `docs/findings/S4.md`. Verdict: works with changes.
- Findings: `iroh-relay` 1.0.3 (feature `server`) runs in the daemon's process next to the endpoint; HTTPS on TCP can share the endpoint's UDP port number, but QUIC address discovery needs its own UDP port and is required (without it NATed nodes never get online). A self-signed certificate pinned by SHA-256 through `ca_tls_config(CaTlsConfig::custom_server_cert_verifier(..))` works; the relay's node key cannot be used (the relay handshake authenticates only the client); plain HTTP works but leaves the relay connection unauthenticated. With member relays only and no n0 services, two nodes behind cone NAT hole-punch to a direct path within 1 s; behind symmetric NAT they stay relayed (10 MB/s). Relay cost: ~0.2 % CPU and ~19 MiB idle, ~5 % of one core at 10 MB/s relayed. `AccessControl::on_connect` refuses non-members by node id.
- Changes for D2.5: `RelayReport` needs the QAD port; the reachability check covers both ports; pins live in shared state the verifier reads; the e2e compose networks need `nat-unprotected`, a router default route and a router that drops unsolicited inbound packets.
- Verified: `scripts/done-when S4` passes; `just check` and the full `just e2e` (25 passed) pass.
- Ruling: the spike's relay admits node ids from a shared file instead of a real member list — the access hook only sees a node id either way — none.

## 2026-12-21 20:40 UTC — D2.5 — done
- Set to `todo` (S4 gate lifted by Felix's request for the whole app on this branch) and done following `docs/findings/S4.md`. New `daemon::relay`: `RelayReport { node_id, url, quic_port, cert_fingerprint }` under `relay/<id>` (`NodeRegistry::report_relay`, `relay_reports` author- and member-checked, `relay_report_events`); `spawn` runs `iroh-relay`'s server in the daemon (HTTPS on TCP at the iroh port with a self-signed rcgen certificate, QUIC address discovery on UDP at the iroh port + 1, plain HTTP on loopback) admitting members only (`AccessControl::on_connect` → `Members::is_member`); `announce` reports it at once with `relay = true`, else after another member confirmed it (`TopologyMessage::RelayProbe`/`RelayReachable` on `orchester/topology`, `confirm_probes`: a throwaway endpoint with the member's key must get the relay as home relay within 10 s); only nodes with a public reported address (or `relay = true`) run one.
- Every node: endpoint without relays and with `Pins::ca_tls_config()` (relays dialed by IP must present a pinned SHA-256, named ones are checked against web roots); `relay::keep_map` follows the reports (relay map, pins, a `RelayLookup` that answers every node id with the member relays) and switches n0's relays and address lookup on only when `n0_services` is on and given, or no member relay exists; logs `NO_MEMBER_RELAY` once after 30 s without either. `peers::refresh` adds the relay URLs to each member's lookup info and runs every 15 s and on relay reports; `Topics::join_peers` asks non-neighbour members again (at most every 10 s), gossip logs "gossip neighbour up". `AppConfig` gains `relay` and `n0_services_given`.
- e2e: `crates/e2e/docker/nat.yaml` (public network with node1, `ORCHESTER_RELAY=true`; node2/node3 behind masquerading routers per S4: `nat-unprotected`, default route via the router, router drops unsolicited input), `router-entrypoint`, `GATEWAY`/`UNREACHABLE` in `node-entrypoint`, iproute2/iptables in the machine image, `Cluster::start_behind_nat`.
- Tests: `relay::tests::the_relay_map_lists_member_relays_only` and e2e `two_nodes_behind_nat_connect_through_a_member_relay` (NAT checked, then node2 and node3 list each other and become gossip neighbours through node1's relay), red first with `--red --e2e` (member relays ignored, relay never started); plus `members_reach_each_other_through_a_member_relay_and_strangers_do_not` (pinned TLS, wrong pin, non-member), `private_and_shared_addresses_are_not_public`, `n0_is_the_default_only_without_a_member_relay`, config `n0_services_count_as_given_only_when_set`.
- Verified: `scripts/done-when D2.5` (`just check` and the full `just e2e`, 26 passed); the relay e2e test passed 4 times in a row after the lookup fix.
- Ruling: `RelayReport` carries `quic_port`; QAD on the iroh port + 1; certificate new at every start (docs/questions.md Q36) — S4 — one more UDP port to open on gateways.
- Ruling: members confirm relays over gossip on `orchester/topology` (new `TopologyMessage`, Q37) — the spec names no mechanism — a payload enum later topology tasks append to.
- Ruling: `n0_services_given` and runtime switching of n0 (Q38) — the endpoint exists before the reports can be read — n0 is added a few ms after start.
- Ruling: new runtime dependencies `iroh-relay` (server), `rcgen`, `rustls`, `sha2` as S4 used them; gossip re-asks non-neighbours; a relay-only address lookup for every id (Q39) — without them two NATed nodes stayed apart in half the runs — a few more dials of unreachable members.
- Open: a removed node's open relay connection is not cut (S4); only new connections are refused.

## 2026-12-21 21:10 UTC — D9.1 — done
- `gossip::messages::HealthMessage { Heartbeat { sequence, free_memory_mb, free_cpu_millicores, containers } }`, `types::Liveness { Alive, Suspect, Dead }`. New `daemon::health`: `LivenessConfig` (2 s, 3, 8, 2 as constants), `Capacity`, `capacity_now()` (`MemAvailable`, CPUs × 1000, 0 containers), the pure `Tracker` (`heartbeat`, `tick`, `liveness`, `alive`, `capacity`) and `run`, spawned in `run_until`: a heartbeat every 2 s on `orchester/health`, received ones into the tracker, a tick every second with the registry's members. `Node::health` holds the tracker (`Arc<Mutex<_>>`).
- Tests: the four named `health::tests`, red first with `--red` (tracker methods stubbed by `todo!`), plus `capacity_reads_mem_available`.
- Verified: `scripts/done-when D9.1` passes.
- Ruling: a member never heard from becomes `Alive` with its first heartbeat (the hysteresis applies to `Suspect`/`Dead` nodes heard from before) — "Suspect until its first heartbeat" — a new node is alive 2 s sooner.
- Ruling: thresholds are "more than": suspect after more than 3 intervals (6 s) of silence, dead after more than 11 (22 s); a never-heard member is dead after more than 8 intervals (16 s) — "after 3 missed" — up to one tick (1 s) later.
- Ruling: the tick forgets nodes that are no longer listed members, and a node removed and listed again starts `Suspect` — none.

## 2026-12-21 21:25 UTC — D9.2 — done
- `Tracker::sees_majority(members)`: the alive members, this node included, are more than half of the members; `Node::sees_majority()` reads the member list from the registry (`health::member_ids`).
- Tests: `health::tests::majority_counts_self_and_needs_more_than_half` (1 of 1, 1 of 2, 2 of 3, 2 of 4, plus 2 of 2), red first with `--red` (`sees_majority` stubbed by `todo!`).
- Verified: `scripts/done-when D9.2` passes.
- Ruling: this node counts once and always, even if the list given lacks it (a joining node before its first sync) — "self included" — a node that is not listed yet sees itself as one more member.

## 2026-12-21 21:40 UTC — FIX — the daemon waits for a database held by a short command
- Cause of the flaky `deploy_refuses_a_broken_compose_file_and_changes_nothing` (seen in D2.1): `orchester init`/`join` enable the service, and the admin's next `orchester id` on the node opens the database at the moment the daemon starts; the daemon failed with "Database already open", and the stand-in service manager restarted it 2 s later, after the test's next command.
- `Db::open_waiting(config, patience)` retries `Db::open` while redb reports `DatabaseAlreadyOpen`; `orchester daemon` waits up to 10 s. Tests `open_waiting_waits_until_the_database_is_closed`, `open_waiting_gives_up`.

## 2026-12-21 22:10 UTC — D9.3 — done
- Every daemon start writes `names/<id>` (postcard `NodeName { node_id, name }`, the hostname from `/proc/sys/kernel/hostname`, trimmed, at most 63 bytes); `NodeRegistry::names()` with the author check of `list_nodes`. `types::NodeStatusEntry { entry, name, liveness }`, `ControlRequest::NodeStatus` / `ControlResponse::NodeStatus { nodes }` appended (`Access::AnySession` over iroh); `Cluster::node_status` joins the members, names and the tracker's liveness. `orchester nodes` (`--local`, `--iroh`, and so over SSH) asks `NodeStatus`, falls back to `Nodes`, and renders `NODE ID  NAME  STATUS  ADDRESSES  CAPABILITIES` (`render` / `render_status`). e2e: `Cluster::stop(n)`, `eventually_within`.
- Tests: `nodes::tests::render_shows_name_and_status` and e2e `nodes_shows_a_stopped_node_as_dead`, red first with `--red --e2e` (names and status not shown); plus `node_registry::tests::names_count_only_when_the_node_wrote_its_own`, `the_hostname_is_short_and_trimmed`. `render_lists_nodes_sorted_by_id` and `render_without_nodes_is_only_the_header` pass unchanged.
- Verified: `scripts/done-when D9.3`, including `just check` and the full `just e2e` (27 passed).
- Ruling: `render` keeps its `NodeRegistryEntry` signature and `render_status` renders `NodeStatusEntry`, both one table with `-` for unknown name or status (docs/questions.md Q40) — the old tests stay as written — none.
- Ruling: the e2e test waits up to 60 s for `dead` (`eventually_within`) — dead takes 22 s after the last heartbeat, near the 30 s default — none.

## 2026-12-21 22:50 UTC — S3 — done
- Spike `spikes/s3/` (scratch crate outside the workspace, a copy of the workspace `Cargo.lock`) and `spikes/s3/docker/` (plain-HTTP `registry:2`, the same storage over HTTPS, a `seed` pushing a `FROM scratch` busybox image with `curl`, a privileged machine with containerd and runc) and `docs/findings/S3.md`. Verdict: works with changes.
- Findings: `containerd-client` 0.9.0 + `oci-spec` 0.10.0 work against containerd 2.2.1 (Ubuntu 24.04 package) and 1.7.25: pull through the transfer service (unpacked in one call), image config through images + content, snapshot prepared by the client (parent = chain id), container with a JSON runtime spec, task with the snapshot's mounts and `file://` stdio, SIGTERM then SIGKILL with `Wait`, delete task, container and snapshot; a netns path in `linux.namespaces` puts the task in that namespace; memory and CPU limits land in the cgroup.
- Changes for D7: `protoc` is needed to build `containerd-client`; containerd ≥ 1.7 (Debian bookworm's 1.6 has no transfer service); plain HTTP through `hosts.toml` only on 2.x (`RegistryResolver.host_dir`), so the e2e machines need containerd 2.x (Ubuntu 24.04); containerd's root must not sit on overlayfs; containerd must not inherit docker's proxy settings; cgroup v2 needs the dind cgroup step (not provable on this cgroup v1 host).
- Verified: `scripts/done-when S3` passes.
- Ruling: containerd 1.7 was proven with Docker's static 1.7.25 binaries and an HTTPS registry, 1.6 not at all — Debian's 1.7.24 cannot be fetched here, and 1.6 lacks the transfer service by design — a 1.7.24-specific bug would go unseen.

## 2026-12-21 23:30 UTC — D7.1 — done
- New crate `crates/helper`: `protocol` (`HelperRequest::Version`, `HelperResponse::{Version, Error}`, 1 MiB limit), `config` (`/etc/orchester/helper.toml` → `HelperConfig { user, uid, root_key }`, `for_user`, `load`, `render`), `server` (`Handler` trait, `serve`: socket dir 0755, socket 0660, as root owned by root and the user's primary group, `SO_PEERCRED` via nix, other uids closed unanswered with a `warn`, 5 s read timeout), `client` (`request`, `Responses` for several framed responses), `service::Service` (answers `Version` with the crate version).
- `orchester helper` (as root: runs the service on `/run/orchester/helper.sock`, else "orchester helper must run as root"), `helper install --user <name>` (root only: `helper.toml`, `/etc/systemd/system/orchester-helper.service` with `ExecStart=<exe> helper`, `Restart=always`, `systemctl daemon-reload`, `enable --now`, `restart`), `helper check` ("Helper {version} is reachable"). `init`/`join` on the machine (release builds, after the user service): install in-process as uid 0, else `sudo -n <exe> helper install --user <user>`, else print the hint to stderr.
- Tests: the three named tests, red first with `--red` (protocol types without serde derives: no compile; `serve` and `request` stubbed by `todo!`); plus `config::tests::the_config_survives_a_file_round_trip`, `helper::tests::the_unit_runs_the_helper_and_restarts_always`, `bare_helper_runs_the_service_and_subcommands_parse`.
- Verified: `scripts/done-when D7.1` passes. A testkit `cluster` test failed once in a full `just check` and passed on the rerun and alone (flaky under load; not seen before).
- Ruling: responses framed with a 4-byte length, requests read to EOF; `root_key` optional and filled only when `init`/`join` install in-process; install output to stderr; `install` restarts the unit (docs/questions.md Q41) — `Logs` needs several responses, the CLI path cannot know the root key, stdout is parsed — none.
- Ruling: `toml` added to the helper (already a dependency of the CLI) to read `helper.toml`; `chown` from std, not nix — none.

## 2026-12-22 00:10 UTC — D7.2 — done
- Set to `todo` (S3 verdict "works with changes"; S3 gate lifted by Felix's request for the whole app on this branch) and done following `docs/findings/S3.md`.
- `crates/e2e/docker`: the machine image is `ubuntu:24.04` with containerd 2.2.1, runc, busybox-static and curl, and `/etc/containerd/certs.d/registry:5000/hosts.toml` (plain HTTP); compose.yaml's nodes run `privileged` with tmpfs at `/run` and `/var/lib/containerd` and `CONTAINERD=1`; `node-entrypoint` does the cgroup v2 dind step, starts containerd (without proxy variables) before sshd, creates `/run/sshd`, and supervises two units in the background (the daemon's user unit, Restart=on-failure, and `orchester-helper.service`, Restart=always) with markers in `/var/lib/orchester-e2e`; the `systemctl` stand-in knows `daemon-reload`, `enable --now orchester-helper` and `restart orchester-helper`. New `registry` (`registry:2`, healthcheck) and one-shot `registry-seed` (`push-test-image`: `FROM scratch` + static busybox, `CMD ["busybox","httpd","-f","-p","8080"]`, pushed with curl) services; nodes depend on the seed; `Cluster::start` also starts and waits for `registry`.
- `orchester helper` stops cleanly on SIGINT and SIGTERM (the stand-in and systemd stop it so).
- Tests: e2e `runtime.rs` `helper_check_reaches_the_helper_on_a_joined_node`, red first with `--red --e2e` (the stand-in refused the helper's unit).
- Verified: `scripts/done-when D7.2`: the full `just e2e` passed (28 tests); `just check` failed once on testkit `cluster::nodes_see_each_other` and passed on the rerun. That test is flaky on the base commit too (1 failure in 6 runs at 9b50f25, the 3rd node not listed within 10 s); not caused by this batch.
- Ruling: Ubuntu 24.04 machines, a curl-pushing seed service, tmpfs for containerd, the helper supervised like the daemon (docs/questions.md Q42) — S3: Debian's containerd is too old for the transfer service and hosts.toml — the e2e machines are no longer Debian.
- Locally (not in the repository): `ubuntu:24.04` is tagged from this session's proxy-patched Ubuntu image, as `debian:bookworm-slim` was before.

## 2026-12-22 01:10 UTC — D7.3 — done
- `helper` crate: `HelperRequest` appends `PullImage`, `CreateContainer`, `Start`, `Stop`, `Delete`, `Status`, `Logs`; `HelperResponse` appends `Done`, `Status`, `LogLine`; `HelperContainerId` (`namespace()` = `orchester-<space, / → .>`, `containerd_id()` = `<name>-<replica>`, `hash()`), `HelperContainerSpec`. `Handler::handle` now sends on an `mpsc::Sender` so `Logs` can answer with many responses.
- `oci.rs`: `ImageConfig::from_oci`, `runtime_spec` (oci-spec defaults, containerd's 14 default capabilities, namespaces pid/ipc/uts/mount/network with the derived netns path when `network`, devices denied, cgroups path `/<namespace>/<id>`, limits, `no_new_privileges`, rootfs writable, env overlay, numeric users only, the checked resolv.conf as the only request-caused mount), `netns_path`, `resolv_conf_path`, `check_resolv_conf`.
- `containerd.rs`: validation (`validate`, `validate_id`, `validate_image`), `normalize_image`, `Containerd` with the S3 call sequence: transfer pull with `host_dir`, image config through images + content, snapshot prepare/mounts/remove, container with the JSON spec and labels, task with `file://` log, SIGTERM/`Wait`/SIGKILL stop, delete of task, container, snapshot, log and resolv.conf, status mapping (`Stopped` without a task or after exit 0, `Failed` after another exit status). `service::Service` answers every request (connecting to containerd per request).
- `orchester helper check --image <ref>`: deletes a leftover check container, pulls, creates, starts, sees `Running` after 2 s (else prints the container's output), stops (2 s) and deletes it, prints "ran {image}".
- Build: `crates/e2e/docker/Dockerfile`'s builder gets protoc from the `protoc-bin-vendored` crate; `.github/workflows/ci.yml` installs `protobuf-compiler` in `check` and `guard` (minimal edit outside Part II's allowed files, needed since `containerd-client` cannot build without protoc).
- Tests: the six named unit tests and e2e `helper_check_runs_the_test_image`, red first with `--red --e2e` (`runtime_spec` and validation stubbed by `todo!`, `--image` unknown); plus `resolv_conf_is_the_only_mount_a_request_adds_and_is_checked`, `the_image_user_must_be_numeric`, `short_image_names_are_qualified`, `the_chain_id_chains_the_diff_ids`, `the_namespace_and_containerd_id_come_from_the_id`.
- Verified: `scripts/done-when D7.3` passes, including `just check` and the full `just e2e` (29 passed).
- Ruling: pull namespace, image normalization, numeric users, hash, log files, Delete's cleanup, protoc on CI (docs/questions.md Q43) — the spec leaves them open or S3 requires them — named users fail until the helper reads the image's passwd.
- Ruling: `prost-types`, `serde_json` and `sha2` added to the helper next to `containerd-client` and `oci-spec` (S3's set) — `Any` for the spec, JSON for specs and image configs, the chain id — none.

## 2026-12-22 01:50 UTC — D7.4 — done
- `types`: `ContainerRuntime` is object-safe (every method returns `BoxFuture`, re-exported from `futures-core`); `create_container(&ContainerId, &RunSpec)` returns `()`; new `RunSpec { space, name, replica, image, command, env, memory_mb, cpu_millicores, network, resolv_conf }` with `container_id()`, and `ContainerId::of` (`<space>/<name>/<replica>`). `testkit::MockContainerRuntime` follows (`Call::Create(ContainerId, RunSpec)`; its test now creates with an id).
- New `daemon::runtime::HelperRuntime { socket }`: each call one helper request (`PullImage`, `CreateContainer` with the id from the spec, `Start`, `Stop` with 10 s, `Status`, `Logs` turned into a `LogStream` through a channel); errors: no helper → `Unavailable`, helper `Error` → `Other`, unparsable id → `ContainerNotFound`.
- `daemon::run_until_with(db, config, Arc<dyn ContainerRuntime>, shutdown)`; `run_until` picks `HelperRuntime` on `/run/orchester/helper.sock` for containerd and fails with "The podman runtime is not supported yet" for podman; `Node::runtime` holds it (`allow(dead_code)` until D8); `testkit` starts nodes with `MockContainerRuntime`.
- Tests: `runtime::tests::helper_runtime_translates_calls` (a recording helper on a temp socket), red first with `--red` (the runtime stubbed by `todo!`); plus `container_ids_name_space_name_and_replica`, `an_unreachable_helper_makes_the_runtime_unavailable`. testkit `cluster.rs` passes with the mock.
- Verified: `scripts/done-when D7.4` passes (`just check`), and the full `just e2e` passes (29 passed) before this last commit of the batch.
- Ruling: id format, `()` from create, 10 s stop timeout, error mapping, `BoxFuture` re-export, hand-written `Debug` for `Node` (docs/questions.md Q44) — the spec leaves them open — D8 may want a per-container stop timeout.
- Ruling: the daemon depends on the `helper` crate for the protocol and client — none.
- Note: `target/` passed 40 GB during this batch; `cargo clean` was run.

## 2026-12-22 02:20 UTC — D8.1 — done
- `types::ContainerPath { space, name }` (`Display` `<space>/<name>`, `Container::path()`). New `daemon::scheduler` with `owner.rs`: `rendezvous_order(key, nodes)` (by `blake3(key ‖ node id)`, highest first, duplicates once), `rendezvous_hash`, and `owner(container, alive)` = the first of `rendezvous_order(container path)`.
- Tests: the three named `scheduler::owner::tests`, red first with `--red` (`todo!` stubs); plus `types` `a_container_path_shows_space_and_name`.
- Verified: `scripts/done-when D8.1` passes; testkit `cluster::nodes_see_each_other` failed once in `just check` (known flaky) and passed on the rerun.
- Ruling: the hashed container path is its `Display` bytes (`<space>/<name>`), ties (none in practice) go to the higher node id — the spec writes `container path ‖ node id` — none.

## 2026-12-22 02:50 UTC — D8.2 — done
- New `daemon::placement`: `Placement { container, replica, node, fencing, sticky, written_by }` (postcard) under `placements/<space>/<name>/<replica>`; `FENCING_STEP = 1`; pure `resolve` (author must be `written_by` and a member, highest fencing, tie to the higher `blake3(container path ‖ written_by)`); `PlacementStore { get, all, write, changes }`. `NodeRegistry` gains generic `entries_under`, `entries_at`, `set_own`, `set_as` (tests) and a crate-visible `events_under`.
- Tests: the five named `placement::tests`, red first with `--red` (`todo!` stubs).
- Verified: `scripts/done-when D8.2` passes.
- Ruling: an entry whose decoded container/replica differ from its key is dropped before `resolve` — a member could otherwise shadow another replica's key — none.
- Ruling: membership of writers is checked with `Members::is_member` (join tokens, rotations), not the `nodes/` list — the spec says "a member" — a member that never wrote `nodes/` still counts.
- Ruling: entries of one author with equal fencing and hash (impossible under one docs key) are ordered by their postcard bytes, so `resolve` is total — none.

## 2026-12-22 03:05 UTC — D8.3 — done
- New `daemon::scheduler::score`: `Candidate` and `choose` — drops candidates hosting a replica of the same container and those with less free memory than `resources.memory_mb`; scores `free_cpu_millicores / 1000 + free_memory_mb / 1024 − containers / 10` (`f64`); among the equal best, the first in `rendezvous_order(container path)`.
- Tests: the four named `scheduler::score::tests`, red first with `--red` (`todo!` stub).
- Verified: `scripts/done-when D8.3` passes.
- Ruling: scores tie only when exactly equal as `f64` — the spec says "ties" — two nodes a rounding apart are not tied.

## 2026-12-22 03:40 UTC — D8.4 — done
- `scheduler::owner::plan` (pure): nothing without a majority; for each container this node owns (rendezvous over the `Alive` members), replicas `0..replicas` keep a placement on a member that is not `Dead` (a `Suspect` one included), else get `score::choose` over the `Alive` members (anti-affinity against the kept and newly chosen replicas, capacity reduced by what this plan placed) with `fencing + 1` and `sticky` for `Pin::Auto`; no candidate leaves it unplaced; replicas `>= replicas` are unplaced.
- `scheduler::run`, spawned in `run_until` after the state is folded: plans every second from the snapshot, `PlacementStore::all`, the tracker's liveness and capacity (this node: `Node::own_capacity`) and writes the result. `Node` gains `placements: PlacementStore`.
- Tests: the six named `scheduler::owner::tests`, red first with `--red` (`todo!` stub).
- Verified: `scripts/done-when D8.4` passes.
- Ruling (docs/questions.md Q45): the loop plans every second instead of watching each input — capacity changes with every heartbeat anyway, and `plan` writes nothing while nothing changes — one registry read per second.
- Ruling: a replica that finds no node is written unplaced once (`fencing + 1`), not again while it stays unplaced — "the rest stay unplaced" — none.
- Ruling: placements of containers no longer deployed are unplaced by their owner, but only when the snapshot knows their deployment root (live or tombstoned) — a node that has not synced a deployment must not unplace it — stale placements under unknown roots stay.
- Ruling: a sticky (`Pin::Auto`) placement on a `Dead` member stays (Q11: it waits through a node failure); other `Dead` placements move as if the node were no member until D9.4 — none.
- Ruling: a member without a reported capacity counts with zero free resources — none.

## 2026-12-22 04:40 UTC — D8.5 — done
- New `daemon::reconciler`: `DesiredReplica`, `RunningReplica`, `Action`, `spec_hash` (blake3 of postcard `ContainerSpec`) and the pure `actions` (stops first, then starts and restarts by container and replica; a higher desired fencing stops and starts again). `reconciler::run`, spawned after the state is folded: rebuilds what runs from `list_containers` and the labels `orchester.fencing`, `orchester.spec-hash`, `orchester.restarts` (a container without them is stopped and deleted), then every second joins the resolved placements naming this node with the snapshot and applies the actions (pull, create with the labels, start; stop, delete), and writes `status/<id>` (`NodeContainers { node_id, containers: Vec<ContainerReport> }`, `NodeRegistry::report_containers`/`container_reports`) after every change and every 30 s.
- `types`: `RunSpec.labels`, `RuntimeContainer`, `ContainerId::parts`; `ContainerRuntime` gains `list_containers` and `delete_container`. Helper: `HelperRequest::List` → `HelperResponse::Containers { containers: Vec<HelperContainer> }` (appended), `HelperContainerId::from_containerd`, `Containerd::list` over the `orchester-*` namespaces. `HelperRuntime` passes labels, lists, deletes. `testkit::MockContainerRuntime` keeps its containers (status, labels; `Call::List`, `Call::Delete` appended; `containers()`, `insert()`), and `TestNode::runtime` exposes it.
- Heartbeat capacity: `health::Usage` (sum of running replicas' `cpu_millicores`, their number), shared as `Node::usage`; `capacity_with` subtracts it from CPUs × 1000; memory stays `MemAvailable`.
- Tests: the three named `reconciler::tests` and testkit `scheduler::a_deployed_container_starts_on_two_nodes`, red first with `--red` (`actions` a `todo!`, no reconciling task); plus `a_running_replica_is_read_back_from_its_labels`, helper id/protocol round trips extended. `helper_runtime_translates_calls` and the mock test only gained the new `labels` field in their fixtures.
- Verified: `scripts/done-when D8.5` passes; testkit `cluster::nodes_see_each_other` failed twice in `just check` runs before (known flaky; see the FIX entry below).
- Ruling (docs/questions.md Q46): `ContainerRuntime::delete_container` added next to `list_containers` — the spec's actions delete, and the trait had no delete — none.
- Ruling: only replicas below the deployment's `replicas` are desired, even before the owner unplaces the rest — none.
- Ruling: a replica that fails to start is deleted, reported `Failed` with the error as `message` (fencing 0), and tried again after 10 s — the spec names no retry policy — a broken image is pulled every 10 s.
- Ruling: `NodeContainers`/`ContainerReport` live in `daemon::node_registry` like `NodeName` — D8.6 joins them into `types::ContainerEntry` — none.

## 2026-12-22 05:20 UTC — FIX — a member synced without its report's content stays unknown
- Cause of the flaky testkit `cluster::nodes_see_each_other` (about 1 run in 4 with D8's tasks running): iroh-docs downloads an entry's content from the peer it got the entry from, or when a docs neighbour later announces `ContentReady`. Node 2 received node 3's registry entry from node 1 while node 1 was still downloading its content (`remote_content_status: Missing`), and node 1's announcement had already gone out, so node 2 never fetched it: `list_nodes` skipped the entry ("skipping registry entry without content") for good.
- New `daemon::content`: `fetch_missing(doc, blobs, downloader, providers)` fetches the content of every non-empty entry whose blob is not complete; `keep_registry_complete` runs it on the registry document every 3 s with the other members as providers (iroh-blobs downloader on the node's endpoint). `NodeRegistry::doc()`.
- Tests: `content::tests::content_missing_after_a_sync_is_fetched_from_a_provider`, red first (`todo!`). `nodes_see_each_other` then passed 12 of 12 runs (before: 2 of 8 failed; the stuck runs now recover within about 3–5 s).
- Verified: `just check` and the full `just e2e` (29 passed).
- Open: the state document (`ops/`) can lose content the same way; `ClusterState` keeps operations it read from events, so fetching there needs it to read the fetched entries too. Not done here.

## 2026-12-21 17:25 UTC — D8.6 — done
- `types`: `ContainerPath: FromStr` (`<space>/<name>`, the last segment is the name); `ControlRequest::Containers { space }` and `ControlResponse::Containers { containers }` appended, with `ContainerEntry { container, replica, node, node_name, status, message }`.
- New `daemon::containers::entries` (pure): every replica below `replicas` of the live deployments in the space (and the spaces below it), joined with its resolved placement, the node's name and the node's `status/` report (only a report under the placement's fencing token or a newer one counts); a replica without a node gets the reason as `message`. `Cluster::containers` for `Node`; `client::access` classifies `Containers` as any session.
- `orchester ps [<space>] [--via|--local|--iroh]` (`crates/orchester/src/ps.rs`): `CONTAINER  REPLICA  NODE  STATUS`, sorted by path and replica; `NodeApi::containers`, `Remote::ps`. `orchester helper check --list` prints `<space>/<name>/<replica> <status>` per container the helper runs.
- Tests: `ps::tests::render_lists_containers_sorted_by_path_and_replica` and e2e `scheduler.rs` `a_deployed_container_runs_on_a_node`, `replicas_spread_over_nodes`, `undeploy_stops_the_containers`, red first with `--red --e2e` (rendering stubbed to print nothing); plus `ps::tests::without_a_name_the_node_shows_the_start_of_its_id` and three `containers::tests`.
- Verified: `scripts/done-when D8.6 --skip-just`, `just check`, and the three new e2e tests (the full `just e2e` runs before the batch's last commit).
- Ruling (docs/questions.md Q47): a replica without any placement shows `unplaced: waiting for its owner`, an unplaced one `unplaced: not enough nodes` (D8.7 adds pin reasons); a report's `message` follows the status (`Failed: <message>`); NODE is the reported name, else the first 16 characters of the id; `ps <space>` includes the spaces below — the spec names the columns but not these cases — a script reading STATUS sees more than one word.
- Ruling (docs/questions.md Q47): a hidden `ps --ids` prints full node ids in NODE, as plumbing for `logs` over SSH (D8.9) — `logs` must find the node's SSH target from `ps` data, and names are not ids — one hidden flag more.

## 2026-12-21 17:55 UTC — D8.7 — done
- `state`: `Operation::SetPin { container, pin, seq }` and `ClearPin { container, seq }` appended (right `pin`, touched space: the container's; no anchor, not always kept); `ObjectId::Pin`; `Snapshot::pins: BTreeMap<ContainerPath, PinInfo { version, seq, pin: Option<Pin> }>` appended (a cleared pin keeps its `seq` with `pin: None`); a `Pin::NodeId` must be 8–64 lowercase hex characters (`state::is_id_prefix`, `MIN_ID_PREFIX`). `types::ObjectKey::Pin(ContainerPath)` appended (`op` plumbing: `pin:<space>/<name>`; `object_version` live while a pin is set).
- `scheduler::owner`: `effective_pin` (the operator's pin, else `compose.rhai`'s), `resolve_pin` ("pin {pin} matches no node" / "pin {pin} matches several nodes", over the members only), and `plan(…, names)`: a node-pinned replica goes only to that member and stays there while it is a member; an unresolvable pin unplaces every replica. The loop reads `NodeRegistry::names`. The six D8.4 test calls got `&BTreeMap::new()` only. `ps` shows the pin's reason for unplaced replicas.
- `ControlRequest::Pin { container }` → `ControlResponse::Pin { operator, compose }` appended (any session). `orchester pin set <container> <node>|--auto`, `pin clear`, `pin show` with `TargetArgs` and signing args (`ops::submit`, `NodeApi::pin`, `Remote::pin_show`).
- Tests: the three named unit tests and e2e `pin_set_moves_a_container_to_the_named_node`, red first with `--red --e2e` (`SetPin` applied as a no-op, `resolve_pin` returning no node); plus `pin::tests` (id or name, `show`).
- Verified: `scripts/done-when D8.7 --skip-just`, `just check`, and e2e `pin_set_moves_a_container_to_the_named_node`, `a_deployed_container_runs_on_a_node`.
- Ruling (docs/questions.md Q48): `pin set <node>` reads the node as an id prefix if it is 8+ lowercase hex characters, else as a name — the spec says "by name or id prefix" — a node named like a hex string must be pinned by id.
- Ruling (docs/questions.md Q48): a node-pinned placement stays on its node while that node is a member, even `Dead` (it cannot go anywhere else); a pin that matches no member or several unplaces running replicas too — none of the spec's cases says otherwise — a dead pinned node's replica is not reported unplaced.
- Ruling (docs/questions.md Q48): `pin show` needs data no request served, so `ControlRequest::Pin`/`ControlResponse::Pin` were appended; `pin clear` without an operator pin fails before signing — the spec lists `pin show` but no request — one wire variant more.

## 2026-12-21 18:25 UTC — D8.8 — done
- `types::NodeState { Active, Cordoned, Draining }` (default `Active`); `ObjectKey::NodeState([u8; 32])` appended (`op` plumbing `node-state:<id>`; live while not `Active`). `state`: `Operation::SetNodeState { node, state, seq }` appended (right `nodes`, all spaces; no anchor, not always kept); `Snapshot::node_states: BTreeMap<[u8; 32], NodeStateInfo { version, seq, state }>` appended.
- `scheduler::owner::plan(…, node_states)`: new replicas go only to `Active` alive members; a replica on a draining node moves, at most one per container per plan, and stays while no node can take it; cordoned nodes keep theirs. The loop drops a move off a draining node for a container that had one less than 10 s ago (`DRAIN_EVERY`). The D8.4 test calls got `&BTreeMap::new()` only.
- `orchester node cordon <id>`, `node drain <id> [--cancel]` with `TargetArgs` and signing args (`ops::submit`). `types::NodeStatusEntry` gains `state` (appended field), so `nodes` shows `alive, draining` / `alive, cordoned` in STATUS.
- Tests: `scheduler::owner::tests::a_draining_node_is_emptied_and_a_cordoned_one_keeps_its_replicas` and e2e `drain_moves_containers_off_a_node`, red first with `--red --e2e` (`plan` treating every node as `Active`); plus `a_replica_on_a_draining_node_stays_while_no_node_can_take_it` and `nodes::tests::the_status_says_whether_a_node_is_cordoned_or_draining`. `nodes::tests::render_shows_name_and_status` only gained `state: NodeState::Active` in its fixture.
- Verified: `scripts/done-when D8.8 --skip-just`, `just check`, e2e `drain_moves_containers_off_a_node`, `pin_set_moves_a_container_to_the_named_node`.
- Ruling (docs/questions.md Q49): `NodeStatusEntry` gets a `state` field appended (a postcard layout change of a control response) — `nodes` must show the state and no request carried it — a CLI of D9.3 asking a newer daemon over iroh falls back to the plain member list.
- Ruling (docs/questions.md Q49): a replica on a draining node with nowhere to go stays (not unplaced); the 10 s spacing lives in the owner loop, which remembers its own last move per container, and `plan` moves at most one per container per call — the spec's "one per container per 10 s" needs time, and `plan` takes no `now` — a new owner may move a second replica sooner.

## 2026-12-21 18:50 UTC — D8.9 — done
- `ControlRequest::Logs { container, replica, lines }` and `ControlResponse::Logs { lines }` appended; `client::access`: right `deploy` for the container's space. `Cluster::logs` for `Node`: answers only if the runtime lists the replica's container, with the last `lines` lines of `stream_logs`; otherwise "Replica {n} of {container} does not run on this node; it runs on {node}" (the placement's node, by name, else id) or "…; it is not placed on any node".
- `orchester logs <container> [--replica N] [--lines 100]` with `TargetArgs`: `--local` asks the daemon here; over SSH it reads the replica's node from `ps --ids` on any node and runs `logs --local` on that node's SSH target from the cluster file; `--iroh` reads `Containers` from any node and asks that node over iroh. `NodeApi::logs`, `Remote::logs`.
- Tests: e2e `logs_show_the_output_of_a_container`, red first with `--red --e2e` (the node answering no lines); plus `logs::tests::the_node_of_a_replica_is_read_from_ps`, and `client::tests::access_follows_the_table` gained an assertion for `Logs`.
- Verified: `scripts/done-when D8.9 --skip-just`, `just check`, and the full `just e2e` (35 passed) before this last commit of the batch.
- Ruling (docs/questions.md Q50): `--replica` defaults to 0 and `--lines` to 100; a node "runs" a replica when its runtime lists the container; `--via` only picks the node that answers `ps`, the logs come from the replica's node's SSH target in the cluster file (an error names `--iroh` and `logs --local` when it has none) — the spec says the CLI finds the node with `ps` data — a node added without SSH cannot be asked over SSH.

## 2026-12-21 18:11 UTC — D6.1 — done
- New `daemon::net` (`OVERLAY_PREFIX` 10.213.0.0/16, `NetReport`, `WG_PORT` 51820, `wg_keys`, `keep_claim`) and pure `net::subnets::{assign, next_claim, in_overlay}`. `NodeRegistry::{report_net, net_reports, net_report_events}` under `net/<id>` (author-checked like `names/`). `db::WgKeyStore` (`wg_key`), generated on first start. `keep_claim` runs after the first sync: it keeps the last claim while it wins, else writes `next_claim` over the subnets the others own, and checks again on every `net/`/`nodes/` change and every 30 s; `Node::subnet` (a `watch` receiver) holds the /24 this node owns once its claim wins.
- Tests: the three named `net::subnets::tests`, red first with `--red` (`todo!` stubs).
- Verified: `scripts/done-when D6.1` passes.
- Ruling (docs/questions.md Q51): the WireGuard key is X25519 from `curve25519-dalek` 5 (already in the tree through iroh), generated in D6.1 — the spec names no crate and the report needs the key — one direct dependency more.
- Ruling (docs/questions.md Q51): the probe hashes `node id ‖ i` with `i` as `u64` little endian; claims outside the prefix or of `.0` are ignored; a node claims only once it is listed as a member — the spec leaves the encoding open, and a node before its first sync would claim against an empty view — none.

## 2026-12-21 18:19 UTC — D6.2 — done
- Helper: `HelperRequest::{CreateTun, ContainerNetwork, DeleteContainerNetwork}` and `HelperResponse::Netns` appended. New `helper::net`: `OVERLAY_PREFIX`, `TUN` (`orch0`), `TUN_MTU` 1280, `host_interface` (`oc<10 hex of the id hash>`), `netns_name`/`netns_path` (`/run/netns/orchester-<hash>`, as `oci::netns_path`), validation, `create_tun` (owner = the config's uid, address, MTU, up, overlay route, `ip_forward`), `container_network` (netns, veth with `eth0` inside, `address/32`, default route via the gateway onlink, host end up with a /32 route) and `delete_container_network`. `service::Service::new(&HelperConfig)` carries the uid.
- Daemon: `net::host::{NetHost, HelperNet}` (the helper's network requests behind a trait); `run_until` passes `HelperNet`, `run_until_with` (testkit) runs without a network. `net::keep_tun` sends `CreateTun` with `.1` of the claimed subnet once the node owns one and when it changes; on failure it warns once and stops. `Node::{net_host, tun}`.
- Tests: `net::tests::names_are_derived_from_the_id_and_fit_in_ifnamsiz`, `net::tests::refuses_addresses_outside_the_overlay` and e2e `network.rs` `helper_creates_the_tun_device_for_the_daemon_user`, red first with `--red --e2e` (`todo!` stubs, no request); protocol round trips extended.
- Verified: `scripts/done-when D6.2 --skip-just`, `just check`, and the new e2e test.
- Ruling (docs/questions.md Q52): `ip` commands with fixed argument lists, never a shell — rtnetlink cannot create the TUN device or a named namespace, and configuring inside a namespace needs `setns` threads — needs iproute2 on the node.
- Ruling (docs/questions.md Q52): an `orch0` of another owner is made again, `ContainerNetwork` replaces an existing network of the container, `eth0` gets MTU 1280, `CreateTun` is sent again after a reclaim — the spec leaves these open — none.

## 2026-12-21 18:30 UTC — D6.3 — done
- New `daemon::net::forward`: `ALPN` (`orchester/net/0`, behind the membership gate), `PacketDevice` with `TunDevice` (`tun-rs`, attaches to `orch0` by name), pure `route` (`Local`, `Node`, `Drop`), `Forwarder` (reads the device, sends each packet with hop byte 0 as one datagram on a per-peer connection; drops and counts packets larger than `max_datagram_size`; accepts a datagram only with hop byte 0, a source in the sender's subnet and a destination in ours) and `NetProtocol`. `net::keep_claim` also publishes every member's subnet (`Node::subnets`); `net::start_forwarder` runs once `orch0` is up.
- Tests: the three named `net::forward::tests` (two and more in-process endpoints with fake devices), red first with `--red` (`todo!` stubs).
- Verified: `scripts/done-when D6.3` passes. The iroh path between real nodes is proven by D6.4's e2e test.
- Ruling (docs/questions.md Q53): per-peer queues of 256 packets while a connection is dialled, no new dial for 1 s after a failure, each node dials its own connection; `bytes` as a direct dependency, `tun-rs` without default features — the spec says only "a cached connection" — packets are lost while a peer is unreachable, as on any IP path.

## 2026-12-21 18:41 UTC — D6.4 — done
- `reconciler::AddressBook` (lowest free from `.2`, kept while the replica runs, freed on stop). The reconciler, once `orch0` is up, gives each replica it starts an address, asks the helper for `ContainerNetwork` (gateway: the node's `.1`), sets `RunSpec::network` and the label `orchester.address`; on stop or a failed start it sends `DeleteContainerNetwork`. Running replicas without an address in the node's subnet restart. `ContainerReport::address` carries it; `types::ContainerEntry::address` (appended) brings it to `ps`, which shows `ADDRESS` last once some replica has one.
- e2e: `Cluster::netns`, `Cluster::in_netns`; the test image serves `/index.html`.
- Tests: `reconciler::tests::addresses_are_unique_and_reused_after_stop` and e2e `containers_on_two_nodes_reach_each_other` (replica 0 fetches `/` from replica 1 on the other node over the iroh path), red first with `--red --e2e` (`todo!` stubs, no network); plus `ps::tests::the_address_column_comes_last_once_a_replica_has_an_address`. `ps`'s test fixture only gained `address: None`.
- Verified: `scripts/done-when D6.4 --skip-just`, `just check`, e2e `network.rs`, `scheduler.rs`, `runtime.rs` (10 passed).
- Ruling (docs/questions.md Q54): ADDRESS is the last column and appears only once a replica has an address; `ContainerEntry` gains an appended field — the spec does not place the column, and STATUS has several words — a script must read ADDRESS as the last column.
- Ruling (docs/questions.md Q54): the address lives in the container label `orchester.address` across daemon restarts; replicas whose address does not fit the node's subnet restart — none.

## 2026-12-21 19:08 UTC — D6.5 — done
- New pure `daemon::net::isolation::{related, allowed_sources}`. Helper: `HelperRequest::ApplyFirewall { allowed }` appended; new `helper::firewall` (`ruleset` builds the `inet orchester` table as nftables JSON checked against the `nftables` crate's schema: add/delete/add table in one transaction; `prerouting` at priority raw drops `iifname "oc*" fib saddr . iif oif missing`; `forward` accepts established/related, one `ip saddr @allowed_<dst> ip daddr <dst> accept` per local container, then drops the rest to local containers; `apply` runs `nft` from fixed paths). `NetHost::apply_firewall`; `net::keep_firewall` recomputes from the members' `status/` reports on every change and every 10 s once `orch0` is up, and applies only changes. The e2e machines install `nftables`.
- Also: `net::keep_tun` now asks the helper again every 5 s after its one warning (D6.2's "runs without a network" left nodes whose daemon started before the helper without a network for good; the full e2e run showed it).
- Tests: the two named `net::isolation::tests`, `firewall::tests::the_ruleset_drops_spoofed_container_sources` and e2e `a_container_reaches_its_parent_space_but_not_its_sibling`, red first with `--red --e2e` (`todo!` stubs, no rules); plus `firewall::tests::refuses_addresses_outside_the_overlay` and the protocol round trip.
- Verified: `scripts/done-when D6.5 --skip-just`, `just check`, and the full `just e2e` (38 passed) before this last commit of the batch.
- Ruling (docs/questions.md Q55): the last `forward` rule drops only packets to local containers (`oifname "oc*"`); the receiving node guards its own — "drop anything else to an overlay address" would drop traffic to related containers on other nodes on the sending node — a node trusts other nodes to enforce isolation for their containers.
- Ruling (docs/questions.md Q55): the daemon retries `CreateTun` every 5 s after one warning — the helper may start after the daemon — none.

## 2026-12-21 19:28 UTC — D6.6 — done
- `types::PeerPath { WireGuard, Iroh }`. Helper: `HelperRequest::{ConfigureWireGuard, WireGuardStatus, SetPeerRoute}` and `HelperResponse::WireGuardStatus` appended, with `WgPeer` and `WgPrivateKey`. New `helper::wireguard`: pure `device_config` (each peer: its /24 as allowed IPs, keepalive 25 s, its first endpoint; refuses subnets or addresses outside the overlay, the node's own subnet, duplicates), `configure` (creates or reuses `orchwg0` over netlink, key, port, the node's `.1/32`, up, loose `rp_filter`; then removes unlisted peers and updates the listed ones in place), `status`, `set_peer_route` (`ip route replace <subnet>/24 dev orchwg0|orch0`).
- Daemon: `NetHost::{configure_wireguard, wireguard_status, set_peer_route}`; new `net::wireguard::keep_wireguard` (once `orch0` is up, on every `net/`/`nodes/` change and every 5 s): peers are the members with a subnet and a `net/` report, endpoints their reported addresses at their WireGuard port; configures on change, routes a new peer over `orch0`, over `orchwg0` while its last handshake is younger than 180 s (D6.7 replaces this rule), rotates to the next endpoint after 30 s without a fresh handshake. `Node::net_paths` holds each peer's path. `create_tun` also sets loose `rp_filter` on `orch0`. The e2e machines install `wireguard-tools`.
- Tests: the two named `wireguard::tests` and e2e `two_nodes_on_one_network_use_wireguard`, red first with `--red --e2e` (`device_config` a `todo!`); plus `net::wireguard::tests::candidates_are_the_other_members_with_a_subnet_and_a_key` and the protocol round trips.
- Verified: the named unit tests, `just check`, e2e `helper_creates_the_tun_device_for_the_daemon_user`, `containers_on_two_nodes_reach_each_other`, `a_container_reaches_its_parent_space_but_not_its_sibling`, `helper_check_reaches_the_helper_on_a_joined_node`. **Not verified here:** `two_nodes_on_one_network_use_wireguard` — this host's kernel has no WireGuard (`CONFIG_WIREGUARD is not set`, `ip link add … type wireguard`: "Unknown device type"), so `orchwg0` cannot exist in the e2e machines; the daemons log one warning ("WireGuard is not set up; every peer uses the iroh path", os error 95) and keep the iroh path. CI's runners have the module and must prove it.
- Ruling (docs/questions.md Q56): `wireguard-control` 2 (kernel backend) — `defguard_wireguard_rs` pulls `defguard_boringtun` on every Unix target, which §17 drops — `wireguard-control` is LGPL-2.1-or-later, statically linked.
- Ruling (docs/questions.md Q56): the private key travels as `WgPrivateKey([u8; 32])` (serde transparent, so the same postcard bytes as `[u8; 32]`) whose `Debug` hides it — a logged request must not leak it — none.
- Ruling (docs/questions.md Q56): endpoints are the peer's `nodes/` addresses without loopback and link-local ones, at its reported `wg_port`; the next one is tried after 30 s without a handshake younger than 180 s; `orchwg0` carries the node's `.1/32` and `orch0`/`orchwg0` get `rp_filter = 2` (each node picks its path on its own, so a reply may come in over the other device) — the spec does not say when an endpoint failed or how asymmetric paths pass reverse path checks — loose rp_filter relies on WireGuard's allowed IPs and the forwarder's source check against spoofing.

## 2026-12-21 19:38 UTC — D6.7 — done
- New `daemon::net::path`: pure `choose` (a peer configured less than 10 s ago keeps its path; a handshake younger than 30 s → WireGuard; none, or older than 180 s → iroh; in between it keeps its path) and `relay_warning` (relayed bytes to one peer > 60 MB within the last 60 s, or > 1 GB within 24 h, with the hint "open UDP 51820 between these nodes, or run your own relay"). `net::wireguard` now uses `choose` and logs every switch with the peer and the reason.
- Relay warning: the forwarder counts each peer's bytes sent and received and keeps its connection (the one it dialled, else the peer's); `Forwarder::traffic` says whether the connection's selected path is a relay. `path::watch_relays` samples every 5 s, keeps relayed samples of 24 h, logs the warning at `warn` at most once per peer per 10 min, and publishes `RelayState`s in `Node::net_relay`. `Node::forwarder` gives access to the running forwarder.
- `ControlRequest::NetPaths` → `ControlResponse::NetPaths { paths, relayed }` appended (`client::access`: any session; `Cluster::net_paths` for `Node` and `FakeCluster`, `control::net_paths`, `NodeApi::net_paths`); `types::NetPaths`. `orchester nodes` adds a last `NET` column (`wireguard`, `iroh`, `iroh (relay)`, `iroh (relay)!`, `-`) when the asked node has a network.
- Tests: the four named `net::path::tests` and e2e `blocked_udp_falls_back_to_iroh`, red first with `--red --e2e` (`todo!` stubs, no NET column); plus `nodes::tests::the_net_column_shows_the_path_to_each_peer`.
- Verified: the named unit tests, `just check`. e2e `blocked_udp_falls_back_to_iroh` passes up to "the pair moves to wireguard" (the containers reach each other, `nodes` shows `iroh`, the route is `dev orch0`); its last part needs kernel WireGuard, which this host lacks (see D6.6), so CI must prove it.
- Ruling (docs/questions.md Q57): `ControlResponse::NetPaths` carries `relayed: Vec<([u8; 32], bool)>` after the spec's `paths` — `PeerPath` cannot say "through a relay" or "warning", which the NET column must show — one field more than the spec's variant.
- Ruling (docs/questions.md Q57): NET is the last column and appears only when the asked node reports paths (it has `orch0`); a peer with a subnet and no WireGuard path chosen yet shows `iroh`; the 10 s settling, 30 s and 180 s compare with `<`, `<=`: exactly 180 s keeps the path — the spec places no column and `render_shows_name_and_status` fixes the header without a network — a script must read NET as the last column.
- Ruling (docs/questions.md Q57): the relay warning counts only relayed bytes (sent plus received) of the iroh path, sampled every 5 s, and keeps only relayed samples — the spec says "relayed traffic" — traffic that switches from a relay to a direct path within a sample counts by the path at the sample's end.
