# Review fixes (R1–R7) and spikes (S1, S2)

Small fixes from the December 2026 review (`orchester.md` §22, §23). Each
section is one task in `tasks/tasks.toml`.

---

## R1

**Accept FIDO (`sk-ssh-ed25519@openssh.com`) root keys.** (`orchester.md` §6)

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

Not in scope: requiring the "user present" flag. Note it in `PROGRESS.md` if you see an easy way. Also not in scope: documenting `ssh-add -c` and a dedicated root key; `orchester.md` §6 already says it.

---

## R2

**Nodes refuse join tokens valid for more than 7 days.** (`orchester.md` §4)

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

## R3

**A joining node trusts only the peer it joined through, and checks it.** (`orchester.md` §4, finding M3)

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

## R4

**Registry limits.** Blocked until spike S2 says what iroh-docs allows. A supervised design pass writes the steps here.

Goal (from `orchester.md` §8): a compromised member cannot fill other nodes' disks through the registry document — limit entry size and the number of entries per author, and ignore authors that are not member node ids except under `members/` and `removed-nodes/`.

---

## R5

**Use `./cluster.toml` only when passed with `--cluster-file`.** (`orchester.md` §5, finding L1)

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

## R6

**Limit open protocols and time out the control socket.** (finding L3)

Steps:

1. New `crates/daemon/src/limit.rs`: `pub(crate) struct ConnectionLimit(Arc<tokio::sync::Semaphore>)` with `new(max: usize)` and `try_enter(&self) -> Option<tokio::sync::OwnedSemaphorePermit>`.
2. `JoinProtocol` and `RemovalNotices` each get a `limit: ConnectionLimit` (32 each, `const MAX_OPEN_REQUESTS: usize = 32` in `lib.rs`). In `accept`, `let Some(_permit) = self.limit.try_enter() else { connection.close(2u32.into(), b"busy"); return Ok(()); };` before any work.
3. `crates/daemon/src/control.rs`, `serve`: wrap the request read in `tokio::time::timeout(Duration::from_secs(5), …)`; on timeout return an error "control request timed out" (logged by the caller as today).

Tests:

- `limit::tests::refuses_beyond_the_limit_and_frees_on_drop` — limit 2: two permits succeed, the third is `None`; dropping one lets the next succeed.
- `control::tests::a_silent_client_is_dropped` — connect to the socket, send nothing, keep the stream open; within 6 s the server closes it (a read returns 0 bytes). Use `tokio::time::pause()` if the server's timeout runs on the test runtime.

---

## R7

**Rename the `config` crate.** (`orchester.md` §23)

The crate shares its name with the `config` dependency, which breaks rustdoc's doctests (`doctest = false` is the workaround).

Steps:

1. `crates/config/Cargo.toml`: `name = "orchester-config"`; remove the `[lib]` `doctest = false` and its comment. Keep the directory `crates/config`.
2. Every dependent `Cargo.toml`: `orchester-config = { path = "../config" }` instead of `config = { path = … }`.
3. Every `use config::…` / `config::AppConfig` that means our crate becomes `orchester_config::…`. The `config` dependency inside `crates/config` keeps its name.
4. Do not edit `orchester.md`; its crate table in §26 names crates by directory, which does not change.

Done when the package is named `orchester-config`, `crates/config/Cargo.toml` has no `doctest` line, and `cargo test --workspace --doc` and `just check` pass (see `done_when`).

---

## S1

**Spike: can ssh-agent sign a Biscuit root block?** (`orchester.md` §7, before D4)

Questions to answer in `docs/specs/findings/S1.md`:

1. Which `biscuit-auth` API builds a token whose root block is signed by an external signer (a callback, `KeyPair` trait, or signing the serialized block yourself)? Name the version and functions.
2. What exact bytes does Biscuit sign for the root block, and does ssh-agent's Ed25519 `SIGN_REQUEST` return a plain 64-byte Ed25519 signature over exactly those bytes (no prefix or hashing)?
3. Does a token signed that way verify with `Biscuit::from(bytes, root_public_key)` where the root public key is taken from the SSH public key?
4. Does it work with `sk-ssh-ed25519` keys? (Expected: no, FIDO keys sign a different message. Say so if confirmed.)

`done_when` only checks that the findings file exists; the design pass for D4 reads it. Answer every question; write "unknown" with what you tried rather than guess.

Proof: a test in a scratch crate (not in the workspace members; e.g. `spikes/s1/`) that starts `ssh-agent` with a generated Ed25519 key, builds a token through the agent and verifies it. Paste the commands and output into the findings file. If the answer to 2 or 3 is no, say what the fallback (`orchester.md` §7) would need.

---

## S2

**Spike: can iroh-docs refuse remote entries during sync?** (before R4)

Questions to answer in `docs/specs/findings/S2.md`, for the `iroh-docs` version in `Cargo.lock`:

1. Is there a hook to validate or reject an entry before it is inserted from a remote peer (author, key, size)? Name it.
2. If not: can a node delete or prune entries written by other authors in its own replica without that deletion syncing back, and does the next sync re-insert them?
3. Is there a maximum entry or content size enforced by iroh-docs or iroh-blobs?
4. What does a sync with a peer that holds 100,000 junk entries cost in time and disk? Measure with two in-process nodes.

`done_when` only checks that the findings file exists; the design pass for R4 reads it. Answer every question; write "unknown" with what you tried rather than guess.

Proof: small tests in a scratch crate (`spikes/s2/`), commands and output in the findings file. Recommend one approach for R4.
