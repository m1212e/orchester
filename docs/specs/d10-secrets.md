# D10 — Secrets

`orchester.md` §12. Depends on D3, D4.1, Q17, Q19.

After D10, `orchester secrets set my-app/db_password` encrypts a value on
the admin's machine to the cluster secrets key; every node can decrypt it;
the admin's machine never holds the key. D13 puts the values into
containers.

## Shared definitions

- **Secret path** (new `crates/types/src/secret_path.rs`): `types::SecretPath { scope: Option<SpacePath>, name: String }`, written `[<space path>/]<name>`; `name` is 1–63 characters `[A-Za-z0-9_]`, so the last segment tells name from space (`my-app/db_password`: scope `my-app`, name `db_password`; `db_password`: cluster-wide). `FromStr`/`Display`/serde like `SpacePath`.
- **Cluster secrets key**: an age X25519 identity, one per generation. Wrapped to node ids with age's `ssh-ed25519` recipient (`age::ssh::Recipient` from the node id as an OpenSSH Ed25519 public key; nodes decrypt with `age::ssh::Identity` from the node key).

---

## D10.1

**Secret operations and the fold.**

Steps:

1. `cargo add -p state age` (feature `ssh`). Add `SecretPath` to `types`.
2. Append to `Operation`: `SetSecretsKey { generation: u32, recipient: String /* age1… */, wrapped: Vec<([u8; 32], Vec<u8>)>, supersedes: Option<OpHash> }` (root only), `SetSecret { path: SecretPath, generation: u32, ciphertext: Vec<u8>, supersedes: Option<OpHash> }` (right `secrets`, touched space = the scope, or root-only for cluster-wide secrets), `DeleteSecret { path, supersedes: OpHash }` (same rights). `ObjectKey` appends `SecretsKey` and `Secret(SecretPath)`.
3. `Snapshot` appends `secrets_keys: BTreeMap<u32, SecretsKeyInfo>` (every generation stays, `SecretsKeyInfo { version, recipient, wrapped }`) and `secrets: BTreeMap<SecretPath, SecretInfo { version, generation, ciphertext }>`. A `SetSecretsKey` must have `generation` = last + 1 (or 1). A `SetSecret` naming an unknown generation is `Invalid("unknown secrets key generation {n}")`. Values are at most 64 KiB.

Tests (write first, `fold::tests`):

- `secrets_key_generations_must_count_up`.
- `a_secret_of_an_unknown_generation_is_invalid`.
- `a_cluster_wide_secret_needs_the_root_key` — a delegated key with `secrets` on `my-app` may set `my-app/x`, not `x`.
- `types` `secret_path::tests::parses_scope_and_name` and `secret_path::tests::rejects_invalid_names`.

---

## D10.2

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

## D10.3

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

## D10.4

**Rotate the secrets key on removal.** (§12, Q17)

Steps:

1. `node remove <id> --rotate-secrets-key`: after the removal, sign `SetSecretsKey` with the next generation wrapped to the remaining members, then print the secrets still encrypted to older generations: "These secrets are still readable by the removed node until you set them again: …". Without the flag, if the cluster has a secrets key, print "The removed node keeps the secrets it could read. Pass --rotate-secrets-key to stop it reading new ones."
2. New secrets use the newest generation (D10.3 already does).

Tests (write first):

- e2e (`secrets.rs`) `removing_a_node_with_rotation_starts_a_new_generation` — `secrets list` shows generation 1 for the old secret; after `node remove … --rotate-secrets-key` and setting a new secret, it shows generation 2 for the new one, and the remove output lists the old secret.
