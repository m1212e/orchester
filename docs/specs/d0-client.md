# D0 — Management without SSH

`orchester.md` §5 ("Without SSH"). Depends on D3, D4.1, Q8, Q19.

After D0 a CI runner holding a delegated key file (and its token) and the
cluster file can deploy over iroh without SSH access to any node.

---

## D0.1

**Sessions and the `orchester/client/0` protocol on the node.**

Steps:

1. New `crates/daemon/src/client.rs`:
   ```rust
   pub const ALPN: &[u8] = b"orchester/client/0";
   pub const MAX_SESSION: Duration = Duration::from_secs(60 * 60);
   pub struct SessionClaims { pub cluster_id: ClusterId, pub client_id: [u8; 32], pub expires_at: u64 }
   pub struct Session { pub claims: Vec<u8> /* postcard SessionClaims */, pub token: Vec<u8>, pub signature: String /* PEM sshsig, namespace "orchester-session" */ }
   ```
   `Session::verify(&self, chain: &RootChain, cluster_id, remote: iroh::PublicKey, now: u64) -> anyhow::Result<ssh_key::PublicKey>`: the `sshsig` verifies with the key inside it; that key is the current root key, or the token (Biscuit, rooted in the current root key) names it as `holder` and is not revoked; `cluster_id` matches; `client_id == remote`; `now <= expires_at <= now + MAX_SESSION + 5 min skew`. Errors: "The session is not signed by the root key or a delegated key", "The session is for another cluster", "The session is for another client", "The session has expired", "The session is valid for longer than an hour".
2. Refactor `control.rs`: extract `pub(crate) async fn respond(request: ControlRequest, info: &NodeInfo, cluster: &impl Cluster) -> ControlResponse` from `serve`; `serve` reads, calls `respond`, writes.
3. `ClientProtocol` (`ProtocolHandler`): accept the connection, read the first bi stream (max 64 KiB, 10 s timeout) as a postcard `Session`, verify it (on failure write `ControlResponse::Error { message }` and close with code 3 `b"bad session"`). Then serve each further bi stream as one `ControlRequest` (max 1 MiB) and one `ControlResponse` via `respond`, until the session expires or the client closes. Before `respond`, check the request against `access` (table "Control requests over iroh" in `roadmap.md`; add `fn access` with an arm for every variant that exists when this task runs) and answer the table's `Error` instead when the session does not allow it. For `Right` checks, factor the D4.1 authorizer into `state::auth::token_allows(token: &[u8], root: &PublicKey, signer: &PublicKey, right: &str, space: Option<&SpacePath>, time: Hlc) -> Result<(), String>` and call it from both places. Guard with a `ConnectionLimit` of 32 (from R6; if R6 is not done, this task depends on it).
4. `lib.rs`: add `client::ALPN` to the gate's open ALPNs and to the router.

Tests (write first):

- `client::tests::a_session_of_the_root_key_verifies`.
- `client::tests::a_session_of_a_delegated_key_verifies_with_its_token`.
- `client::tests::a_session_for_another_client_id_is_refused`.
- `client::tests::an_expired_or_too_long_session_is_refused`.
- `client::tests::access_follows_the_table` — `access` of `Deployments` and of `SubmitOperation` is `AnySession`; a delegated session whose token lacks a right is refused with the "needs the right" error by a `Right` check (test the check function directly with a made-up `Access::Right { right: "deploy", space: Some(my-app) }`, because no request needs a right yet when D0.1 runs).
- `client::tests::a_stranger_without_a_session_gets_nothing` — in-process node; a client connects on the ALPN and sends a garbage first stream; the connection closes and no request is answered.

---

## D0.2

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

## D0.3

**Signing with a key file: `--identity`.**

Steps:

1. Global flag `--identity <FILE>` / `ORCHESTER_IDENTITY` in `ConfigArgs` (`crates/orchester/src/main.rs`) and `AppConfig::identity: Option<String>` (`crates/config`). Help: "Sign with this OpenSSH private key file instead of the SSH agent (for CI)".
2. `root_key.rs`: every signing path (`sign`, `sign_operation`, sessions) uses a `Signer` enum: `Agent { pubkey }` or `File(ssh_key::PrivateKey)`. A file with a passphrase fails with "The identity file is encrypted; CI keys must be unencrypted" (no prompt). Refuse files readable by group or others, like `Db::open` does for the data directory.
3. `--token <file>` (D4.2) works with `--identity`.

Tests (write first):

- `root_key::tests::signs_with_an_identity_file` — a temp key file; the signature verifies with its public key.
- `root_key::tests::refuses_an_identity_file_others_can_read`.
- e2e `crates/e2e/tests/client.rs`: `a_ci_client_deploys_over_iroh_with_a_key_file` — admin creates a delegated key file and token (`keys add`), copies the cluster file, the key and the token into a directory, then runs `deploy /tmp/my-app --iroh --identity ci_key --token ci.biscuit` with `ORCHESTER_SSH=/bin/false` (no SSH possible) and `SSH_AUTH_SOCK` unset: succeeds; `deployments --via node1` lists it.
