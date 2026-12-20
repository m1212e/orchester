# D4 — Delegated keys, revocation, root key rotation

`orchester.md` §6 (rotation), §7 (trust chain, Biscuit, capabilities).
Depends on D3, spike S1 (`docs/specs/findings/S1.md`), Q6, Q7, Q19.

After D4, the root key can delegate scoped rights to other SSH keys with
Biscuit tokens, revoke them, and be replaced by a new root key without
anyone rejoining.

## Shared rules for this phase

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

## D4.1

**Ops signed by delegated keys are authorized with Biscuit.**

Steps:

1. `cargo add -p state biscuit-auth` (the version S1 used).
2. `crates/state/src/auth.rs`: replace the D3 body of `authorize`: root key with empty token → allowed. Otherwise parse `token` with `Biscuit::from(token, root_biscuit_key)` (fails: "the delegation token is not signed by the root key"), map the operation to its right and touched spaces (`fn touched_spaces(&Operation) -> Vec<SpacePath>`: for `Deploy` the root and every distinct container space, because a deploy replaces the whole root; for `Undeploy`/`Redeploy` the root), and run the authorizer above for each space. Any failure: `Err("the delegation token does not allow this: <first failed check>")`.
3. Add `needs_host_access`.
4. Use `biscuit-auth`'s default `AuthorizerLimits` (do not shrink them; a 1 ms time limit makes tests flaky), and never use the node's time: the only `time` fact is the operation's clock.

Tests (write first, `auth::tests`; mint tokens in the test with a `biscuit_auth::KeyPair` built from the test root key's Ed25519 private bytes):

- `a_delegated_key_may_deploy_within_its_space` — token for key K, `right("deploy")`, `space_prefix("my-app")`; a `Deploy` of `my-app` (containers in `my-app` and `my-app/api`) signed by K is allowed.
- `a_prefix_does_not_match_a_longer_segment` — prefix `my-app`, deploy of `my-app2`: refused.
- `an_attenuated_token_is_narrower` — the holder appends `check if space($s), $s.starts_with("my-app/api")` to a token for `my-app`; a deploy of root `my-app` is refused, because a deploy replaces the whole root and so always touches the root space.
- `host_ports_need_the_host_access_right` — same token, a container with `host: Some(80)`: refused; with `right("host-access")` in the root block: allowed.
- `expiry_is_judged_by_the_operation_clock` — token expires at T; operation clocks T−1 s (allowed) and T+1 s (refused), whatever the test's wall clock.
- `an_operation_signed_by_another_key_than_the_holder_is_refused`.
- `a_token_from_another_root_key_is_refused`.
- `fold::tests::a_delegated_deploy_is_applied_and_a_foreign_one_is_invalid` — the fold applies the first and marks the second `Invalid`.

---

## D4.2

**`orchester keys add` mints a token and records the key.**

Steps:

1. `state::Operation` appends `RegisterKey { name: String, key: String /* OpenSSH public key */, rights: Vec<String>, spaces: Vec<SpacePath>, expires_at: Option<u64>, revocation_id: Vec<u8> /* root block */, seq: u64 }`. Root key only. `types::ObjectKey` appends `Key(String)`. The fold keeps `Snapshot::keys: BTreeMap<String, KeyInfo>` (append the field; `KeyInfo { version, key, rights, spaces, expires_at, revocation_id, revoked: bool }`). Key names are 1–63 characters `a-z0-9-` (reuse `is_valid_segment`). The object is `Key(name)`: registering a name again is the next version of that object (`seq` = current + 1, newest wins); a `RegisterKey` with a used `seq` is a `Conflict` like any other.
2. `crates/orchester/src/keys.rs` `Add`: `name`, `--pubkey <file>` (default: the agent's single key that is not the root key; refuse ambiguity with "Pass --pubkey: the agent holds several keys"), `--allow <right,…>` (required; values from Q7, `host-access` allowed), `--space <prefix>` (repeatable, required), `--expires <humantime>` (optional), `--out <file>` (default `./<name>.biscuit`, mode 0600), plus `TargetArgs` and `RootKeyArgs`. Build the root block, sign it through the SSH agent exactly as `docs/specs/findings/S1.md` shows, write the token (base64url) to `--out`, then submit `RegisterKey` with `ops::submit`. Output: `Added key {name}; its token is in {path}`.
3. Fix the help text of `--pubkey` ("[default: the key in the SSH agent that is not the root key]").
4. `orchester deploy` and friends take `--token <file>` (in `RootKeyArgs`, renamed in help to "Signing key") — when given, they sign with the delegated key (`--pubkey` picks it from the agent) and attach the token. Put this in `root_key::sign_operation`.

Tests (write first):

- `keys::tests::the_root_block_grants_what_the_flags_say` — the Datalog source built by `fn root_block(key, rights, spaces, expires)` contains exactly the facts and the check above.
- `fold::tests::register_key_needs_the_root_key` — `RegisterKey` signed by a delegated key is `Invalid`.
- e2e `crates/e2e/tests/keys.rs`: `a_delegated_key_deploys_within_its_space_only` — admin adds a second key to the agent (`add_other_key` pattern), `keys add ci --pubkey … --allow deploy --space my-app`, deploys `my-app` with `--pubkey <ci.pub> --token ci.biscuit` (succeeds), deploys `other` with the same token (fails with "does not allow").

---

## D4.3

**`orchester keys list`.**

Steps:

1. Append `ControlRequest::Keys` and `ControlResponse::Keys { keys: Vec<types::KeyEntry> }` (`KeyEntry { name, key, rights, spaces, expires_at, revoked }` in `types::state`).
2. `keys list [--via|--local]`: table `NAME  RIGHTS  SPACES  EXPIRES  REVOKED`, sorted by name.

Tests (write first):

- `keys::tests::render_lists_keys_sorted_by_name`.
- e2e `keys_list_shows_an_added_key` (in `keys.rs`).

---

## D4.4

**`orchester keys revoke` with a keep list.** (Q6)

Steps:

1. Append `Operation::RevokeKey { name: String, revocation_ids: Vec<Vec<u8>>, keep: BTreeSet<OpHash>, seq: u64 }` (root key only; `seq` is the key's current sequence + 1).
2. `state::fold`: before the main pass, collect the revocation ids of every validly signed, root-key `RevokeKey` (a pre-pass that only checks signature and signer, so the order of operations does not matter). In the main pass, an operation whose token contains a revoked revocation id is `Invalid("signed with a revoked key")` unless its hash is in the `keep` of the revocation that revoked it. `KeyInfo::revoked` becomes true.
3. `keys revoke <name>`: read the snapshot's operations signed with that key's token that are currently `Applied` (new `ControlRequest::KeptOperations { name }` → `ControlResponse::KeptOperations { hashes: Vec<[u8; 32]> }`, appended), sign `RevokeKey` with them as `keep`, submit. Output `Revoked key {name}; {n} operation(s) it signed stay valid`.

Tests (write first, `fold::tests`):

- `a_revoked_key_cannot_sign_new_operations` — deploy by key K, revoke K (keep = that deploy), a later deploy by K: `Invalid("signed with a revoked key")`; the first deploy is still `Applied`.
- `a_backdated_operation_of_a_revoked_key_is_invalid` — after the revocation, K signs an operation with a clock before the revocation: `Invalid`.
- `revocation_does_not_depend_on_order` — the same set folded with the revocation's clock before and after K's operations gives the same snapshot.
- e2e `a_revoked_key_can_no_longer_deploy` (in `keys.rs`).

---

## D4.5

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

## D4.6

**Nodes follow the current root key.**

Steps:

1. `NodeRegistry` stops holding a fixed `root_key`: it computes the `RootChain` from the key in `redb` and the stored rotations, and caches it (`Arc<RwLock<RootChain>>`), refreshed when a `root-rotations/` entry arrives (same live-event pattern as removals).
2. Membership after a rotation: a node is a member if it is the founder and not removed, **or** is listed in the newest rotation's `members`, **or** holds a join token signed by the current key. Join tokens signed by a retired key no longer count. Removals count if signed by the current key or any retired key (a removal is forever).
3. `admit` accepts only tokens from the current key. `RemovalNotices` verifies with the current key or a retired one.
4. `ClusterState` folds with `Authority { root_key: current, retired: Vec<(PublicKey, BTreeSet<OpHash>)> }` (extend `Authority`): an operation signed by a retired key, or with a Biscuit token rooted in a retired key, is `Invalid("signed with a retired root key")` unless its hash is in that key's keep list.
5. `redb` keeps the original root key (no layout change).

Tests (write first):

- `node_registry::tests::after_a_rotation_listed_nodes_stay_members_and_old_tokens_do_not_count` — founder, member M (old-key token), stranger S with an old-key token issued but not listed: after a rotation listing founder and M, M is a member, S is not.
- `node_registry::tests::admit_refuses_a_token_of_the_retired_key`.
- `fold::tests::operations_of_a_retired_root_key_count_only_if_kept`.
- `rotate_root_key_keeps_the_cluster_running` in a new `crates/testkit/tests/rotation.rs` — 2-node `TestCluster`, a deploy, rotate (sign both halves with test keys, store through the registry), the deploy stays applied, a new deploy signed by the old key is `Invalid`, one signed by the new key is `Applied`. (Needs a control request to store a rotation: append `ControlRequest::RotateRoot { rotation: Vec<u8> }` / `ControlResponse::RootRotated { sequence: u64 }`.)

---

## D4.7

**`orchester root-key rotate`.**

Steps:

1. New `crates/orchester/src/root_key_cmd.rs` (`orchester root-key rotate --new-pubkey <file>` with `TargetArgs` and `RootKeyArgs`). Both keys must be in the agent. Read the members (`nodes`), the operations to keep (append `ControlRequest::RootSignedOperations` → `ControlResponse::KeptOperations`, reusing the D4.4 response), the next sequence (append `ControlRequest::RootSequence` → `ControlResponse::RootSequence { last: u64 }`), build the claims, sign them with the old key and the new key, and send them (`--local` via the control socket; over SSH via hidden `orchester root-key store --local --rotation-file -`).
2. Output: `The root key is now {fingerprint}. Reissue delegation tokens with keys add.` The cluster file records no root key, so nothing else changes on the admin's machine.

Tests (write first):

- e2e `crates/e2e/tests/rotation.rs`: `after_root_rotation_only_the_new_key_signs` — 2 nodes; rotate to a second key; `node remove` signed by the old key fails with "not signed by the cluster's root key", a deploy with the new key (`--pubkey new.pub`) succeeds, and `nodes` still lists both nodes.

---

## D4.8

**Delegated join tokens and node removals.** (Q7)

Join tokens and removals are root-signed `Signed<C>` statements in the
registry. With the `join` and `remove-node` rights a delegated key signs
them too.

Steps:

1. `crates/daemon/src/signed.rs`: `pub struct Endorsed<C> { pub statement: Signed<C> /* sshsig by the delegated key, same namespace */, pub token: Vec<u8> }` and `pub enum Statement<C> { Root(Signed<C>), Endorsed(Endorsed<C>) }` with `verify(&self, chain: &RootChain, right: &str, now_clock: Option<Hlc>) -> anyhow::Result<C>`: a `Root` statement as today; an `Endorsed` one checks the `sshsig` with the key inside it, then the Biscuit token (rooted in the current root key, not revoked, holder = signer, `right(<right>)`, `all_spaces(true)`; expiry against the claims' own time field: `expires_at` for join tokens, the removal's new `signed_at` field — add `RemovalClaimsV2 { cluster_id, node_id, signed_at }` for endorsed removals only, so stored root removals keep their layout).
2. Endorsed statements get their own registry key prefixes, so a value is never decoded as two things: `members-endorsed/<node id>` and `removed-nodes-endorsed/<node id>` hold postcard `Endorsed<C>`; `members/` and `removed-nodes/` keep holding only root-signed `Signed<C>`, exactly as today. (Postcard cannot tell the two apart by content: an `Endorsed<C>` starts with a `Signed<C>` and `postcard::from_bytes` ignores trailing bytes.) The same author rules apply as for the plain prefixes. `find_valid` and the removal readers read both prefixes and accept a valid statement from either. `JoinProtocol` accepts an endorsed token and stores it under `members-endorsed/`. (R4, when its design pass happens, treats the two new prefixes like `members/` and `removed-nodes/`.)
3. CLI: `token generate`, `join` and `node remove` take `--pubkey`/`--token` (D4.2) to sign as a delegated key.

Tests (write first):

- `signed::tests::an_endorsed_statement_verifies_with_its_token`.
- `signed::tests::an_endorsed_statement_without_the_right_is_refused`.
- `node_registry::tests::an_endorsed_value_under_the_plain_prefix_is_ignored` — an `Endorsed<JoinClaims>` written under `members/<id>` does not make the node a member (it is read only as `Signed<C>` there, and fails).
- `node_registry::tests::a_node_admitted_with_a_delegated_token_is_a_member`.
- e2e `crates/e2e/tests/keys.rs` `a_delegated_key_joins_and_removes_a_node` — `keys add ops --allow join,remove-node --space '*'`; `join node2 --pubkey ops.pub --token ops.biscuit` and later `node remove <node2> --pubkey … --token …` both work.
