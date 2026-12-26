# Questions for Felix

When a spec in `orchester.md` is wrong, unclear or contradicts the code, an
agent does not change it. It adds a question here, sets the task to
"blocked" with `blocked_by = "docs/questions.md Q<n>"`, and ends the session.
Felix answers below the question and updates `orchester.md`; then the task
goes back to "todo".

Q1–Q20 (the D0–D14 design pass, all answered on 2026-12-20) are recorded in
`orchester.md` Part V. New questions start at Q21.

Format:

```
## Q<n> — <task id> — <one-line question>
- Context: what the spec says, what the code does, what is unclear.
- Options the agent sees, with the one it would pick and why.
- Answer: (Felix)
```

---

## Q21 — R1 — The e2e test `init_refuses_a_root_key_that_is_not_ed25519` asserts the old error text
- Context: R1 step 1 gives the new error text "Only Ed25519 keys (ssh-ed25519 or sk-ssh-ed25519) can be the root key, …". `crates/e2e/tests/cluster.rs` asserts the old substring "Only Ed25519 keys can be the root key", so `just e2e` fails with the spec's text unless that test changes, and Part II makes changing a test outside `done_when` a question.
- Options: (a) keep the spec's text and update the e2e assertion to the new substring (equally strict); (b) word the error so both substrings match, deviating from the spec's exact text. I'd pick (a): the spec's quoted text is exact, and the assertion stays as strict as before.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a), the e2e assertion now expects "Only Ed25519 keys (ssh-ed25519 or sk-ssh-ed25519) can be the root key".
- Answer: (Felix)

## Q22 — R3 — `first_sync_succeeds_through_a_joined_member` passes before the change
- Context: R3 lists `node_registry::tests::first_sync_succeeds_through_a_joined_member` in `done_when`, but it guards behaviour that already works (a first sync through an admitted member succeeded before R3 too), so `scripts/done-when R3 --red` reports it as "passes already". Part II says such a test belongs in `keeps_passing`.
- Options: (a) keep the test as written and treat it as a regression test; (b) make it fail first by asserting something new. I'd pick (a): the test asserts exactly what the spec says, and nothing new about the success path changes.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a); the test exists and passes, `tasks.toml` is unchanged (agents may not move it to `keeps_passing`).
- Answer: (Felix)

## Q23 — R5 — `cargo test -p config …` in `done_when` is ambiguous
- Context: R5's `done_when` and `keeps_passing` run `cargo test -p config tests::…`, but cargo refuses: "specification `config` is ambiguous" (our crate `config@0.1.0` and the crates.io `config@0.15.24`). After R7 renames the crate to `orchester-config`, `-p config` names only the crates.io package, which is not a workspace member, so these entries can never pass as written.
- Options: (a) verify with `cargo test -p config@0.1.0 …` before R7 and `-p orchester-config …` after, and leave `tasks.toml` alone (agents may not edit it); (b) block R5. I'd pick (a): the tests exist and pass; only the package spec in the command is wrong. Felix should change the two entries to `cargo test -p orchester-config tests::…`.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a). `scripts/done-when R5` still reports the two `-p config` entries as not done.
- Answer: (Felix)

## Q24 — D3.3 — `ClusterState::start` and `NodeRegistry::state_ticket` signatures
- Context: D3.3 gives `ClusterState::start(registry, docs)` and a synchronous `fn state_ticket(&self) -> Option<DocTicket>`. Storing `state_id` in `redb` needs the `Db`, and reading the `state-doc` entry from iroh-docs is async. The control socket also starts before the first sync, while the spec starts `ClusterState` after it.
- Options: (a) `start(db, registry, docs)`, `async fn state_ticket(&self) -> anyhow::Result<Option<DocTicket>>`, and a `ClusterState::new` (empty) built before the control socket plus `open(db, docs)` after the first sync; a node that receives the founder's entry while running opens the document without storing `state_id` (the next start stores it); (b) restructure `run_until` so the database is shared. I'd pick (a): smallest change, same behaviour.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q25 — D3.7 — What "root statements" and the anchor mean in retention
- Context: D3.7 names a test `keeps_tombstones_and_root_statements`, but D3 has no operation that is "always kept" (`RegisterKey`, `RevokeKey` come in D4), and every D3 operation is root-signed. `anchor_of` is "its `Deploy` with the highest `seq` unless an `Undeploy` has a higher one"; a `Deploy` that lost its `seq` to another operation never applied, so it cannot be what a live deployment runs.
- Options: (a) the test checks that a deleted object's tombstone and the versions before it are kept a year of cluster time later (valid root-signed operations never expire) and that a replayed old deploy cannot bring it back; the anchor is chosen among the first operations of each `seq` only; (b) leave "root statements" to D4. I'd pick (a), and let D4 extend the test with `RegisterKey`/`RevokeKey`.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q26 — D4.1 — `check all needs($r), right($r)` does not express "every need is granted"
- Context: D4's authorizer has `check all needs($r), right($r);`. In biscuit-auth 7.0.0 a `check all` with no matching facts fails, so every operation without a need (any plain deploy) was refused; and with a need that is not granted, `needs($r), right($r)` has no match either.
- Options: (a) add `needs("host-access")` and `check if needs("host-access"), right("host-access");` only when the operation needs host access (one such check per need); (b) keep the spec's Datalog, which refuses every delegated operation. I'd pick (a): same meaning as intended, and it is what the named tests ask.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q27 — D4.1 — biscuit-auth's default time limit is 1 ms
- Context: D4.1 step 4 says to use biscuit-auth's default `AuthorizerLimits` and not shrink them, "a 1 ms time limit makes tests flaky". The default in 7.0.0 is exactly 1 ms (`RunLimits::max_time`), and a time limit makes the fold depend on how busy a node is, so two nodes could disagree on an operation.
- Options: (a) keep the default fact, iteration and step limits (deterministic) and raise `max_time` to 1 s, as a guard that should never fire; (b) the plain defaults. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q28 — D4.2 — `keys add` flags: `--pubkey` twice, required flags, and the root key
- Context: D4.2 gives `keys add` its own `--pubkey` (the key to add) plus `RootKeyArgs`, whose flag is also `--pubkey` (clap refuses two). The default of `--pubkey` is "the agent's single key that is not the root key", but the CLI does not know the root key (the cluster file records none). `--allow` and `--space` are "required", but `main.rs`'s `parses_the_commands_that_are_not_implemented_yet` (outside `done_when`) parses `keys add ci`. Adding `--token` to `RootKeyArgs` would also give `join` a `--token` flag, which `join_takes_no_token_on_the_command_line` forbids.
- Options: (a) `keys add` takes `--root-pubkey <file>` for the root key (default: the one agent key that is not `--pubkey`); `--allow`/`--space` are checked when the command runs ("Pass --allow: …"); `join`, `token generate` and `node remove` keep a root-only `--pubkey` (`RootPubkeyArgs`) until D4.8 gives them delegated signing; (b) change the tests. I'd pick (a): no test changes and the flags of the spec otherwise.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q29 — D4.4 — Where `keys revoke` gets the key's revocation id
- Context: `RevokeKey` carries `revocation_ids`, which the CLI must read from a node, but D4.3's `KeyEntry { name, key, rights, spaces, expires_at, revoked }` has no revocation id, and over SSH only the `keys list` table and the D4.4 `KeptOperations` hashes are specified.
- Options: (a) append `revocation_id: Vec<u8>` to `KeyEntry` (nothing is released yet), and add a hidden plumbing command `orchester op revocation --local <name>` printing `revocation <hex> <live|revoked>` and then the kept hashes; (b) let the fold take the ids from the key object instead of the operation. I'd pick (a): the operation stays self-contained, as the pre-pass needs.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q30 — D4.5 — `current_root` takes the rotation with the *highest* sequence
- Context: D4.5 step 2 follows, from the current key, "the valid rotation with the highest `sequence` greater than the last one used". Then the test `a_rotation_from_a_retired_key_is_ignored` (original → K2, then the original signs a rotation to K3) passes only if that later rotation has a lower or equal sequence, and whoever still holds a retired key can always win by signing a rotation with a higher sequence.
- Options: (a) take the valid rotation with the *lowest* sequence above the last one (the first rotation away from a key wins; a tie is broken by the smaller encoding, so all nodes agree); (b) the highest, as written. I'd pick (a): a retired key can no longer take the cluster back with a later rotation.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q31 — D4.8 — How a node joining with a delegated key's token learns the root key
- Context: a root join token names the root key as its signer, and the joining node takes the root key from it (it stores it before its first sync). A delegated key's join token cannot: a Biscuit does not name the key it is rooted in, and the D4.2 token file holds only the token. D4.8 does not say where the joining node gets the root key from.
- Options: (a) `keys add` writes the token file as `<token base64>` then a line `root <root public key>`; `token generate`/`join --token` read that line and send the joining node `d.<base64url of postcard { root_key: OpenSSH text, token: Endorsed<JoinClaims> }>` (base64url never contains `.`, so it is never read as a root token); the joining node checks the Biscuit against that key before it trusts any node with it, as it trusts a root token's signer; on the wire an `EndorsedJoinRequest { token }` is taken only if it uses up every byte, else a `JoinRequest`; (b) take the root key from the node that answers. I'd pick (a): "the new node takes the root key from its token, not from the node that answers" still holds.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q32 — D4.8 — Which keys a *new* delegated removal is checked with
- Context: D4.8 lists removals (`removed-nodes*/`, `RemovalNotices`) as checked with every key of the root chain and no revocations, since a removal is forever, and "new actions" (admit, sleep) with the current root key and the snapshot's revocation ids. The control socket's `RemoveNode`, which starts a removal, is not listed; D4.6/D4.7 already check a new root removal with the current key only.
- Options: (a) a new removal (`RemoveNode`) is a new action: current root key, and an endorsed one is refused once its key is revoked; once stored it is read with the whole chain and no revocations; (b) all chain keys and no revocations for new removals too, so a revoked key could still remove nodes. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q33 — D4.6/D4.8 — A node that joins after a root rotation cannot check what the retired key signed
- Context: a node that joins after a rotation takes the *current* root key from its join token and stores it as the cluster's root key in `redb`; it never learns the original key, so it cannot follow the `root-rotations/` chain from it. Its root chain then holds no retired keys, so removals and kept operations signed by a retired key do not verify there, and its fold can differ from the other nodes'. Fixing it needs the joining node to learn the original root key (e.g. a new field in `JoinResponse` checked against the rotation chain), which changes the join protocol.
- Options: (a) `JoinResponse::Accepted` gets the original root key, and the joining node accepts it only if the rotation chain from it ends at the key of its token; (b) the join token names the original key. Not decided: nothing on this branch changes it, so a node joined after a rotation does not count removals and operations of retired keys yet.
- Answer: (Felix)

## Q34 — D0.1 — What the node answers on the session stream
- Context: D0.1 step 3 says the node reads the first bi stream as a `Session` and on failure writes `ControlResponse::Error` and closes with code 3; it does not say what it writes when the session verifies, but the client must learn whether its session was taken before it sends requests.
- Options: (a) on success the node answers the session stream with `ControlResponse::NodeInfo` (its id, iroh port, cluster id), so the client also learns which node it reached; (b) an empty answer. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q35 — D0.2 — Which key signs the session of a read-only command over `--iroh`
- Context: D0.2 lets `nodes`, `deployments` and `node remove` run with `--iroh`. `node remove` and the commands that change the cluster already pick a key with `--pubkey`/`--token` (`RootKeyArgs`), but `nodes` and `deployments` take no key, and a session must be signed by the root key or a delegated key with its token. Commands that take `--via`/`--local` but are not switched to iroh by D0.2 (`keys list|revoke`, `root-key rotate`) need an answer too.
- Options: (a) `nodes` and `deployments` also take `RootKeyArgs` (`--pubkey`, `--token`), used only to sign the session with `--iroh`; the other commands refuse `--iroh` with "This command does not work over --iroh yet. Use --via or --local."; (b) sign with the only key in the agent and no token. I'd pick (a): a CI runner holds a delegated key and its token, not the root key.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q36 — D2.5 — The relay report and the relay's ports
- Context: D2.5 gives `RelayReport { node_id, url, cert_fingerprint }`; S4 found that QUIC address discovery (QAD) needs its own UDP port, which clients learn from the relay map, and that the relay also binds a plain HTTP listener.
- Options: (a) `RelayReport { node_id: [u8; 32], url: String, quic_port: u16, cert_fingerprint: [u8; 32] }` under `relay/<id>` (postcard, author- and member-checked like `nodes/`); HTTPS on TCP at the iroh port, QAD on UDP at the iroh port + 1, plain HTTP on loopback (ephemeral); the URL is `https://<first public reported address>:<port>/` (with `relay = true` and no public address, the first IPv4 address that is not loopback or link-local); the self-signed certificate (rcgen, for that address) is new at every start and the report is rewritten; (b) a configurable QAD port. I'd pick (a): one fixed port pair to open on a gateway.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q37 — D2.5 — How another member confirms that a relay is reachable
- Context: step 1 switches the relay on only when "another member confirmed it can connect to the relay port", but no message or check is specified, and S4 says the check must cover both ports.
- Options: (a) a node with a public reported address starts its relay and broadcasts `TopologyMessage::RelayProbe { url, quic_port, cert_fingerprint }` on `orchester/topology` every 30 s (new payload enum, `RelayReachable` second, later topology messages append); a member that gets it (at most once a minute per node) binds a throwaway endpoint with its own node key, the probed relay as its only relay and that certificate pinned, and if it gets the relay as its home relay within 10 s (which needs HTTPS and QAD) broadcasts `TopologyMessage::RelayReachable { node, url }`; the node then writes its `relay/<id>` report and keeps it; `relay = true` reports at once; (b) a dedicated ALPN. I'd pick (a): no new protocol, and the check is exactly what a client needs.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q38 — D2.5 — Telling a given `--n0-services` from the default, and switching n0 at runtime
- Context: "with at least one member relay `--n0-services` defaults to false; the flag stays and wins when given". `AppConfig::n0_services` is a plain `bool` (default true) that tests read, and the endpoint is built before the registry (and so the relay reports) can be read.
- Options: (a) `AppConfig` gains `n0_services_given` (`serde(skip)`, set by `load` when the file or environment sets `n0_services`, and by the CLI flag) and `relay: bool`; the daemon's endpoint starts with no relays and only the members' address lookup, and `relay::keep_map` adds n0's relays and address lookup when `n0_services && (given || no member relay)`, and removes them again when a member relay appears; `n0_services = false` (as in `testkit`) never uses n0. The relay certificate verifier pins relays dialed by IP address and checks relays dialed by name (n0's) against the embedded web roots. (b) decide once at start. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q39 — D2.5 — Dependencies, reaching NATed members, and what is left out
- Context: D2.5 follows S4, which names crates the spec and §26 do not; and two NATed nodes could stay unconnected when one learned of the other (from gossip) before its node report arrived.
- Options: (a) add `iroh-relay` 1.0.3 (feature `server`), `rcgen` 0.14 (ring), `rustls` 0.23 (ring) and `sha2` 0.10 to the daemon (S4's set); an address lookup answers every node id with the member relay URLs (besides each member's direct addresses in the `MemoryLookup`); `Topics::join_peers` asks members that are not a topic's gossip neighbour again (at most every 10 s) and `peers::keep_fresh` runs every 15 s and on relay reports (D2.3 asked each member once, D2.1 refreshed every 60 s). Left out: cutting a removed node's open relay connection (S4: `on_disconnect` only notifies; new connections are refused); (b) something else. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q40 — D9.3 — `render` keeps its signature; names are not member-filtered
- Context: D9.3 says `orchester nodes` renders the new columns and `render_lists_nodes_sorted_by_id` and `render_without_nodes_is_only_the_header` must keep passing as written; both call `render` with `NodeRegistryEntry`s (the second with `&[]`, which a generic `render` could not infer).
- Options: (a) `render(&[NodeRegistryEntry])` and `render_status(&[NodeStatusEntry])` share one table with `NAME` and `STATUS` (`-` where unknown); `nodes` asks `NodeStatus` and falls back to `Nodes` (and `render`) when a node does not answer it; `NodeRegistry::names()` returns every author-checked `names/<id>` and `NodeStatus` joins it with the listed members; (b) change the old tests to `NodeStatusEntry`. I'd pick (a): no test changes, and the CLI still talks to an older daemon.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q41 — D7.1 — Helper framing, the root key in `helper.toml`, and where install output goes
- Context: D7.1 says one request and one response per connection "like the control socket" (read to EOF), but D7.3's `Logs` answers with many responses; `helper.toml` holds `root_key`, but `orchester helper install --user <name>` has no way to learn it (the cluster's database belongs to the daemon's user), and nothing reads it; `init`/`join` print what the admin's machine parses on stdout.
- Options: (a) the request is read to EOF as on the control socket, each response is framed (4-byte big-endian length, then postcard), so `Logs` needs no second format; `root_key` is `#[serde(default)]`, filled in (OpenSSH format) when `init`/`join` install the helper in-process as root, empty from the CLI and the `sudo -n` path; the "Run `sudo orchester helper install …`" hint and systemctl's output go to stderr; `helper install` also runs `systemctl restart orchester-helper`, so a reinstall (the v1 upgrade path) runs the new binary; (b) unframed single responses and a second protocol for logs; a `--root-key` flag. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q42 — D7.2 — Ubuntu 24.04 machines, how the test image gets into the registry, and the systemd stand-in
- Context: D7.2 asks for containerd and runc from "Debian packages" and a registry trusted over plain HTTP through `hosts.toml`. S3 found that Debian bookworm's containerd 1.6 has no transfer service and that containerd 1.7 (Debian trixie) ignores `hosts.toml` in the transfer service; it also found that containerd's root cannot sit on overlayfs and that docker hands its proxy settings to containers. The spec's "one-shot build stage that pushes a test image" needs something that can push without docker in the cluster.
- Options: (a) the `machine` image is `ubuntu:24.04` (Debian-format packages: containerd 2.2.1, runc 1.3.4, busybox-static, curl); compose.yaml's nodes are `privileged`, with tmpfs at `/run` and `/var/lib/containerd`, `CONTAINERD=1` (node-entrypoint then does the cgroup v2 step of docker's dind entrypoint and starts containerd without proxy variables before sshd); a `registry` (`registry:2`) and a one-shot `registry-seed` service (the machine image running `push-test-image`, which builds the `FROM scratch` busybox image and pushes it with `curl` over the registry API); nodes depend on the seed having completed and `Cluster::start` starts and waits for `registry`; the systemctl stand-in knows `daemon-reload`, `enable --now orchester-helper` and `restart orchester-helper`, and node-entrypoint supervises the helper unit next to the daemon unit (Restart=always), markers in `/var/lib/orchester-e2e`; nat.yaml's nodes stay unprivileged without containerd; (b) Debian trixie with an HTTPS registry and a CA installed on the nodes. I'd pick (a): it keeps the spec's `hosts.toml` setup and runs containerd 2.x, which production hosts get from current distributions.
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q43 — D7.3 — Where `PullImage` pulls to, image users, the netns hash, and protoc in CI
- Context: `PullImage { image }` carries no space, but containerd keeps images and snapshots per namespace, and containers live in their space's namespace. The spec does not say how to run an image whose `USER` is a name, which hash names the netns, what a `Logs` stream reads, or where `protoc` (needed by `containerd-client`'s build script, S3) comes from on CI.
- Options: (a) `PullImage` pulls into the namespace `orchester` (no space maps onto it); `CreateContainer` pulls into the space's namespace when the image is not there (containerd shares the blobs); image references are normalized (`busybox` → `docker.io/library/busybox:latest`); only numeric `USER`s (`uid[:gid]`, or `root`) run, others are refused with a clear error; the id hash is the first 16 hex digits of SHA-256 of `<space>/<name>/<replica>` (`/run/netns/orchester-<hash>`, `/run/orchester/resolv/<hash>.conf`); output goes to `/var/log/orchester/containers/<namespace>/<name>-<replica>.log` (directory 0700) through `file://` stdio, `Logs` sends what the file holds, lines cut at 64 KiB; `Delete` also removes the snapshot, the log and the resolv.conf; the spec keeps oci-spec's default mounts (including a read-only `/sys/fs/cgroup`) and denies all devices but runc's defaults; CI's `check` and `guard` jobs install `protobuf-compiler` (a minimal `.github/workflows/ci.yml` edit) and the e2e builder image takes protoc from the `protoc-bin-vendored` crate; (b) a space in `PullImage`, reading `/etc/passwd` from the image, a different hash. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q44 — D7.4 — `ContainerId`'s format, what `create_container` returns, and the stop timeout
- Context: D7.4 changes `create_container` to take `(&ContainerId, &RunSpec)` but does not say what it returns, how a `ContainerId` (a string) maps onto the helper's `HelperContainerId`, or how long `stop_container` waits before SIGKILL (the trait has no timeout).
- Options: (a) `ContainerId` reads `<space>/<name>/<replica>` (`ContainerId::of`, `RunSpec::container_id`); `create_container` returns `()` and refuses an id that is not its spec's; `HelperRuntime` parses the id for every other call (an id that does not parse is `ContainerNotFound`); `stop_container` waits 10 s; a missing helper is `RuntimeError::Unavailable`, the helper's `Error` is `RuntimeError::Other`; `types` re-exports `futures_core::future::BoxFuture`; `Node` gets a hand-written `Debug` that leaves the runtime out; (b) other formats or a timeout parameter. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q45 — D8.4 — Containers no longer deployed, sticky placements on dead nodes, and how often owners plan
- Context: D8.4 says what `plan` writes for deployed containers but not what happens to the placements of a container that was undeployed or dropped from its deployment, whether a sticky (`Pin::Auto`) placement on a `Dead` node moves before D9.4, or how "runs when … change (debounced to once per second)" is detected.
- Options: (a) the owner unplaces (`fencing + 1`) placements of containers that are no longer deployed, but only if the snapshot holds their deployment root, live or tombstoned (a node that has not synced a deployment never unplaces it); a sticky placement on a `Dead` member stays (Q11), other `Dead` placements move until D9.4 takes over; a replica with no eligible node is written unplaced once, not again while it stays unplaced; members without a reported capacity count with zero free resources; the loop plans every second (capacity changes with each heartbeat anyway, and `plan` writes nothing while nothing changes); (b) leave stale placements, move sticky ones too, or watch each input. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q46 — D8.5 — Deleting containers, the start retry, and where node reports live
- Context: D8.5's actions "stop, delete", but `ContainerRuntime` had no delete; the spec names no retry policy for a replica that fails to start, and does not say whether replicas at or above `replicas` count as desired before the owner unplaces them.
- Options: (a) `ContainerRuntime::delete_container` (missing containers are no error) next to `list_containers`; a failed start deletes what was made, reports the replica `Failed` with the error as `message` (fencing 0) and tries again after 10 s; only replicas below the deployment's `replicas` are desired; `NodeContainers`/`ContainerReport` live in `daemon::node_registry` (`report_containers`, `container_reports`, author- and member-checked like `names/`); the reconciler rounds every second and also the owner's; (b) stop without deleting, retry each second, follow placements only. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q47 — D8.6 — What `ps` shows for unplaced replicas and messages, and a hidden `--ids`
- Context: D8.6 names `ps`'s columns, `pending` and `unplaced: <reason>`, but not what a replica that has no placement record yet shows, whether a report's message is shown, what NODE shows for a node without a name, whether `ps <space>` includes the spaces below, or how `logs` (D8.9) learns a replica's node id from `ps` data over SSH, where only text comes back.
- Options: (a) a replica without any placement shows `unplaced: waiting for its owner`, an unplaced one `unplaced: not enough nodes` (pins add their own reasons in D8.7); STATUS is the runtime status followed by `: <message>` when the report has one; NODE is the reported name, else the first 16 characters of the node id; `ps <space>` lists that space and the spaces below; only a report under the placement's fencing token or a newer one counts; a hidden `ps --ids` prints the full node id in NODE for `logs` over SSH; `helper check --list` prints `<space>/<name>/<replica> <status>` lines; (b) a structured hidden plumbing command for `logs`, or only the status word. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q48 — D8.7 — Reading `pin set`'s node, pinned replicas on dead nodes, and the request behind `pin show`
- Context: `pin set <container> <node>` takes "a name or an id prefix" in one argument; the spec does not say what happens to a node-pinned replica whose node is `Dead`, nor which request `pin show` reads (D8.7 appends no control request).
- Options: (a) the argument is a `Pin::NodeId` if it is 8–64 lowercase hex characters, else a `Pin::Node` (the fold also refuses shorter id prefixes); a node-pinned placement stays on its node while that node is a member, whatever its liveness, and a pin that matches no member or several unplaces running replicas too; `ControlRequest::Pin { container }` → `ControlResponse::Pin { operator, compose }` (any session) is appended for `pin show`, which prints `<container> is pinned to <node> (pin set|compose.rhai)` or `is not pinned`; `pin clear` without an operator pin fails before signing; (b) `--id`/`--name` flags, moving pinned replicas off dead nodes as unplaced, or `pin show` from `deployments` only (without the operator pin). I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q49 — D8.8 — The node state in `nodes`, and draining without room
- Context: D8.8 wants `nodes` to show `alive, draining`, but `NodeStatusEntry` (the `NodeStatus` response) has no state, and the spec appends no request; it also does not say what happens to a replica on a draining node when no other node can take it, or where the "one per container per 10 s" clock lives, since `plan` is pure and takes no time.
- Options: (a) append `state: NodeState` to `NodeStatusEntry` (a postcard layout change of a control response; nothing is released yet, and the CLI falls back to the plain member list when it cannot decode the answer); a replica on a draining node stays while no active node can take it; `plan` moves at most one replica per container off draining nodes per call, and the owner loop skips such a move for a container it moved less than 10 s ago (an owner change restarts that clock); `node drain --cancel` sets `Active`; (b) a separate `NodeStates` request, unplacing replicas with nowhere to go, or a `now` and last-move map as `plan` parameters. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q50 — D8.9 — Defaults of `logs`, and which node it asks
- Context: D8.9 gives `logs <container> [--replica N] [--lines 100]` but no default replica, does not say how a node knows it "runs" a replica, what the error says when the replica is unplaced, or what `--via` means when the logs must come from the replica's own node.
- Options: (a) `--replica` defaults to 0; a node runs a replica when its runtime lists the container `<space>/<name>/<replica>`; an unplaced replica's error ends "it is not placed on any node"; `--via` (or the cluster file's nodes) answers `ps --ids`, and the logs come from the replica's node through its SSH target in the cluster file; over `--iroh` the CLI asks any node for `Containers`, then dials the replica's node from the cluster file; (b) `--replica` required, or a node forwarding the request to the replica's node itself. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q51 — D6.1 — Generating the WireGuard key, the probe encoding, and when a node claims
- Context: D6.1's `NetReport` carries `wg_public`, and Part IV says each node generates an X25519 key pair on first start, but names no crate for it; `next_claim` hashes `node id ‖ i` without saying how `i` is encoded; and the spec does not say whether a node that is not yet listed in `nodes/` (a joining node before its first sync) claims.
- Options: (a) `curve25519-dalek` 5 (already in the dependency tree through iroh) computes the public key (`MontgomeryPoint::mul_base_clamped`) from 32 random bytes stored as `wg_key` in `redb`, generated in D6.1 so the first report carries the real key; `i` is a `u64`, little endian; a node claims only once the registry lists it as a member, and checks again on every `net/` or `nodes/` change and every 30 s; claims outside `10.213.0.0/16` or of `.0` are ignored; (b) `x25519-dalek` or the WireGuard crate of D6.6, or a zero key until D6.6. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q52 — D6.2 — `ip` or rtnetlink, and the details of the devices
- Context: D6.2 asks to rule between `rtnetlink` and `ip` commands. rtnetlink cannot create a TUN device (an ioctl on `/dev/net/tun`) or a named network namespace on its own, and configuring `eth0` inside a namespace needs a netlink socket opened in it (a thread that `setns`es). The spec also does not say what happens to an existing `orch0` of another owner, to an existing network of a container, which MTU `eth0` gets, or whether `CreateTun` is sent again when the node's subnet changes.
- Options: (a) `ip` commands with fixed argument lists (`tokio::process::Command`, `ip` looked up only in `/usr/sbin`, `/sbin`, `/usr/bin`, `/bin`, never a shell); an `orch0` of another owner is deleted and made again; its addresses are replaced (a new claim); `ContainerNetwork` removes a container's old namespace and veth first; `eth0` gets MTU 1280 like `orch0`; the daemon sends `CreateTun` once it owns a subnet and again when it changes; daemons started with `run_until_with` (testkit) run without a network; (b) rtnetlink plus custom ioctls and `setns` threads. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q53 — D6.3 — Connections and queues of the iroh path
- Context: D6.3 says packets go "on a cached connection" to the peer but not what happens to packets while that connection is being made or after it failed, whether both nodes share one connection, or which crate provides the `Bytes` that `send_datagram` takes.
- Options: (a) each node dials its own connection to a peer when the first packet for it comes (packets wait in a queue of 256 per peer, more are dropped and counted); a failed dial (10 s timeout) is not tried again for 1 s, and packets meanwhile are dropped; incoming connections only receive; `bytes` 1 (already in the tree through iroh) is a direct dependency; `tun-rs` without its default `address-management` feature (the helper configures the device); non-IPv4 packets are dropped until D6.9; the protocol closes connections until the node's forwarder runs; (b) one shared connection per pair, or blocking on the dial. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q54 — D6.4 — Where `ps` shows ADDRESS, and how a replica keeps its address
- Context: D6.4 adds an `ADDRESS` column to `ps` but not where; STATUS can hold several words, the e2e helpers read STATUS as the fourth column, and `ps`'s unit test fixes the header. The spec also does not say how a replica's address survives a daemon restart, what happens to replicas started before `orch0` was up or after the node lost its subnet (D6.1), or where `ps` gets the address from (`ContainerEntry` has none).
- Options: (a) ADDRESS is the last column, after STATUS, and appears only once some replica has an address (so tables without a network are unchanged); `types::ContainerEntry` gains `address: Option<Ipv4Addr>` (appended field, a postcard layout change of a control response, like Q49); the address is kept as the container label `orchester.address` and read back when the daemon restarts; a running replica without an address in the node's current subnet is stopped and started again once the network is up; a replica finds no address when `.2`–`.254` are taken and fails to start; the e2e test image serves an `index.html` so `wget http://<address>:8080/` succeeds; (b) ADDRESS before STATUS, with the existing tests changed. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q55 — D6.5 — What the forward chain drops, and a helper that starts after the daemon
- Context: D6.5 says the `forward` chain drops "anything else to an overlay address". Read literally, a container's packets to a related container on another node (which are forwarded from `oc*` to `orch0`) would be dropped on the sending node, because only local containers get accept rules. Separately, D6.2 says a daemon without a reachable helper "logs one warning and runs without a network"; in the e2e runs the daemon often starts before the helper, and then never got a network.
- Options: (a) the last `forward` rule drops packets to overlay addresses that leave through a container's veth (`ip daddr 10.213.0.0/16 oifname "oc*" drop`), so each node guards its own containers and traffic to other nodes is checked there; the daemon logs one warning when the helper does not answer and asks again every 5 s, running without a network meanwhile; the table is built as nftables JSON and checked against the `nftables` crate's schema; `nft` is looked up in fixed paths only, and the e2e machines install `nftables`; the daemon recomputes the rules on every `status/` change and every 10 s and sends them only when they changed; (b) drop every forwarded packet to the overlay that no rule accepts (breaks cross-node traffic), and give up on the network after the first failure. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q56 — D6.6 — WireGuard crate, endpoint rotation, and reverse path checks
- Context: D6.6 lets the agent rule between `wireguard-control` and `defguard_wireguard_rs`; it says the daemon "rotates through its other addresses on failure" without saying what a failure is; and with each node choosing its path per peer on its own (D6.7), a reply can arrive on `orchwg0` while the sender's subnet is routed over `orch0` (or the other way round), which strict reverse path filtering drops. The private key also travels in a request whose type derives `Debug`.
- Options: (a) `wireguard-control` 2 with the kernel backend (`defguard_wireguard_rs` pulls `defguard_boringtun` on every Unix target, which §17 drops; `wireguard-control` is LGPL-2.1-or-later); the key as `WgPrivateKey([u8; 32])`, serialized exactly like `[u8; 32]`, with a `Debug` that hides it; a peer's endpoints are its `nodes/` addresses (no loopback or link-local) at its `wg_port`, and the next is tried after 30 s without a handshake younger than 180 s; `orchwg0` gets the node's `.1/32`, and `orchwg0` and `orch0` get `rp_filter = 2` (loose), anti-spoofing coming from WireGuard's allowed IPs and the forwarder's source check; without the kernel module the daemon warns once and keeps every peer on the iroh path; (b) `defguard_wireguard_rs`, strict reverse path checks with symmetric path choice. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Note: this session's host has no WireGuard in its kernel, so `two_nodes_on_one_network_use_wireguard` could only be seen failing (gracefully) here; CI has to prove it.
- Answer: (Felix)

## Q57 — D6.7 — What `NetPaths` carries, and where `nodes` shows NET
- Context: D6.7 asks for `ControlResponse::NetPaths { paths: Vec<([u8; 32], PeerPath)> }`, but `PeerPath` is `WireGuard` or `Iroh` and the `NET` column must also show `iroh (relay)` and the warning's trailing `!`. It does not say where the column goes; `nodes::tests::render_shows_name_and_status` fixes the header of a node without network information.
- Options: (a) `NetPaths { paths, relayed: Vec<([u8; 32], bool /* warning */)> }`: the spec's field plus the peers whose iroh connection's selected path is a relay; NET is the last column, shown only when the asked node reports paths (it has `orch0`), so tables without a network are unchanged; the forwarder counts each peer's bytes sent and received and samples them every 5 s, keeping relayed samples of 24 h; (b) append `IrohRelay`/`IrohRelayWarning` to `PeerPath` (which `SetPeerRoute` also takes), or a separate request. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q58 — D6.9 — Hosts without IPv6, the firewall's IPv6 sets, and `ps --wide`
- Context: D6.9 makes every route, rule and address dual stack, but some hosts boot with `ipv6.disable=1` (this session's host does: no `/proc/sys/net/ipv6`); `ApplyFirewall` carries only IPv4 sets and the helper does not know the cluster's prefix, yet step 4 says one ruleset covers both families; `ps --wide` needs each replica's IPv6 address, which the CLI cannot mirror without the cluster id; and the spec says containers get "both default routes" without saying how the container resolves its IPv6 gateway (Linux answers neighbour solicitations only for addresses on the receiving interface).
- Options: (a) on a host without IPv6 the helper sets up only the IPv4 half of each Dual request and succeeds; `ApplyFirewallDual { allowed, allowed_v6 }` is appended after the four Dual variants, with `ipv6_addr` sets and a last rule dropping `ip6 daddr fd00::/8` to `oc*`; `ContainerEntry::address_v6` (appended) is filled by the answering node; `Ipv6Net` from `ipnet` (already in the tree); the veth's host end carries the gateway's `/128` (like `.1` answers ARP) and IPv6 is turned on per interface; Dual values must mirror their IPv4 ones; (b) fail Dual requests without IPv6, have the helper remember the prefix from `CreateTunDual`, and route the container via a link-local gateway. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Note: `containers_reach_each_other_over_ipv6` could not pass on this session's host (no IPv6 in its kernel); CI has to prove it.
- Answer: (Felix)

## Q59 — D6.8 — What "reaches" means, and how long a reachable set counts
- Context: D6.8 has nodes gossip their reachable set every 10 s and pick a forwarding member among "those that report reaching B", but does not say how a node measures that it reaches a member, what a node does before its own set is known, whether the chosen member must also be reachable from A, or how long a gossiped set counts.
- Options: (a) every 10 s a node probes each member on `orchester/net/0` (an open connection it dialled, or one made within 5 s) and gossips the members it reached; a node whose own set is not known yet sends directly; the next hop must be in A's own set as well as report reaching B; sets of non-members and sets not heard for 35 s are dropped; the forwarder sends only on connections it dialled; (b) reachability from gossip neighbours or heartbeats, which go over several hops. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q60 — D9.4 — The sticky wait already existed, and what `ps` shows for it
- Context: D9.4's named test `a_sticky_replica_waits_for_its_node` passes before the task: D8.4's owner already keeps a sticky placement on a `Dead` node. The spec also says the reason is reported in `ps` (`waiting for node <name>`) without saying what happens to the status the dead node last reported.
- Options: (a) keep the test as written (it fails with the sticky rule removed) and add the `ps` message as the task's new behaviour, with its own unit test; the message replaces the dead node's last message, the status stays as last reported; a node without a name is shown by id; (b) block the task as "passes before the change". I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q61 — D9.5 — What "lists it stopped" means, and the e2e nodes' containerd state
- Context: D9.5 says the returning node's runtime "lists it stopped", but the reconciler (D8.5) stops and deletes a replica that moved away, so `helper check --list` lists nothing for it. The e2e nodes kept `/var/lib/containerd` on a tmpfs, so a machine that stops and starts again has lost its containers and the returning node has nothing to stop.
- Options: (a) assert that the runtime lists no running replica (absent or stopped), and make `/var/lib/containerd` an anonymous volume on the e2e nodes so the old container survives the stop; (b) keep the tmpfs and the literal check, which can never pass. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q62 — D10.1 — Retaining secrets keys, tombstones, the size limit, and age 0.13's deprecation of X25519
- Context: Part III keeps "the newest `SetSecretsKey` of each generation still in use", but retention works per object and cannot see which generations secrets use. The spec's `SecretInfo` has no `seq`, and nothing records a deleted secret's `seq`. "Values are at most 64 KiB" cannot be checked on a ciphertext exactly. age 0.13 (the current release) deprecates `age::x25519` in favour of `age::pq` (hybrid ML-KEM, `age1pq1…`).
- Options: (a) always keep every `SetSecretsKey`; add `seq` to both infos and a `deleted_secrets` tombstone map; refuse ciphertexts over 64 KiB + 1 KiB in the fold and values over 64 KiB in the CLI; keep X25519 with `#[allow(deprecated)]`; (b) compute "in use" across objects in retention, and switch to `age::pq` now. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q63 — D10.2 — One registry key per node and generation for wraps
- Context: Part III and D10.2 put a member's wrap for node `<id>` under `secrets-key/<id>`. iroh-docs keeps one entry per author and key, so a member that wraps generation 2 for a node replaces its wrap of generation 1. A node that joined between two generations, and is not in either operation's `wrapped`, would lose generation 1 after a restart (the identities are in memory only).
- Options: (a) `secrets-key/<id>/<generation>`, with the payload's `node_id` and `generation` checked against the key, and only members' entries counting; (b) the bare key, holding every generation in one `Vec<WrappedKey>` per author. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q64 — D10.3 — What `secrets list <scope>` lists, and the CLI plumbing
- Context: D10.3 gives `secrets list [<scope>]` but not whether the scope's ancestors, descendants or the cluster-wide secrets count. Over SSH the CLI needs the newest generation and recipient, for which there is no command yet.
- Options: (a) the scope and the spaces below it; cluster-wide secrets only without a scope; a hidden `op secrets-key --local` printing `<generation> <recipient>` (or `0 -`) like `op version`; the members come from `nodes`; the prompt asks once and an empty value is allowed; (b) list what a container in the scope could see (ancestors and cluster-wide too). I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q65 — D10.4 — Rotation without a secrets key, and where the hint is printed
- Context: D10.4 does not say what `--rotate-secrets-key` does when the cluster has no secrets key, nor what happens when no node can be asked for the hint after a removal that already succeeded. `node remove` also runs as `--local --removal-file -` on a node for the admin's machine.
- Options: (a) without a key the flag prints "The cluster has no secrets key yet; there is nothing to rotate." and succeeds; the hint without the flag is best effort; the SSH plumbing never rotates or hints, the admin's machine does it once after the removal; the new generation is wrapped to the members a node lists, without the removed id; (b) fail the command in those cases. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q66 — D13.1 — Placeholder syntax at the edges, and a secret the node cannot decrypt yet
- Context: D13.1 defines `${secret:<name>}` and the escape `$${`, but not what `${HOME}`, a lone `$`, an unclosed `${secret:x` or an invalid name are, nor what a node that holds the secret's ciphertext but not yet its key generation reports. `NotVisible { name }`'s text names the space, which the variant does not carry. A failed start was reported with fencing token 0, which `ps` drops (D8.6 counts only reports at the placement's token or newer), so no failure ever showed.
- Options: (a) only `${secret:` starts a placeholder; other `$` text stays as typed; `${secret:` without a closing `}` or with an invalid secret path is `Malformed { at }` (byte offset of its `$`); `NotVisible` also carries `space`; a secret the node cannot decrypt reports "this node cannot decrypt secret {name} yet" and is retried every 10 s like any failed start; a failed start is reported under its placement's fencing token; (b) treat every `${…}` as a placeholder and fail on anything but `secret:`. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q67 — D11.2 — How the helper passes the socket, and where the resolver learns a container's space
- Context: D11.2 appends `BindPort { address, port, protocol: Protocol }` without defining `Protocol`, and the helper's `Handler` answers through a channel of `HelperResponse` values, which cannot carry a file descriptor. "Ports named in a placement the daemon holds (D15)" has no placements with ports yet. The source map comes "from the local `status/` data", which the daemon does not hold in memory; the same replicas and addresses reach every node as DNS announcements (D11.1). TTL, the answer for other record types and for an unknown source are not given. hickory-server's `RequestHandler` is an `async_trait`.
- Options: (a) `helper::protocol::Protocol { Udp, Tcp }` (a TCP socket comes listening); the helper's connection code answers `BindPort` itself and sends `Socket` with the descriptor in the same `sendmsg`; only port 53 on an IPv4 address of `orch0` is allowed until D15; the source map comes from the zone's records (the announcements, this node's own included); an unknown source gets NXDOMAIN for names under `internal.`; TTL 5 s; another record type of a known name gets NOERROR without records; the handler implements `async_trait`'s expansion by hand instead of adding the `async-trait` crate; without readable host resolvers, forwarded names get SERVFAIL; (b) read `status/` reports per query, a longer TTL. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q68 — D12.1 — Edges of the upgrade fold rules
- Context: D12.1 says an `Upgrade` at or below the current version is invalid unless it is a rollback, and what a rollback may name. It does not say whether an upgrade may have no binaries, whether a rollback may name the current or a newer version, what a rollback with no upgrade before it means, nor how "an earlier valid `Upgrade` in the fold" survives retention, which keeps only the 5 newest operations of an object.
- Options: (a) a non-rollback upgrade needs at least one binary and at most one per target; a rollback needs a current upgrade and a version strictly older than it; "earlier upgrades" are the valid ones among the retained operations (`UpgradeInfo::published`); (b) keep every `Upgrade` forever (always kept by retention) so any published version can be rolled back to. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q69 — D12.2 — What `--rollback` rolls back to, and the shape of `--binary`
- Context: D12.2 says `--rollback` signs "an upgrade to the previous version … (the hashes are those of that earlier upgrade)", but the spec's `UpgradeEntry { version, targets, rollback }` carries neither earlier versions nor hashes, and for the first upgrade the previous version is only known to the nodes (`orchester.prev`). `main::tests::parses_the_commands_that_are_not_implemented_yet` parses `cluster upgrade --version 1.2.0` without `--binary`. The tag that keeps a binary in the blob store has no rule for when it goes.
- Options: (a) `UpgradeEntry` gains `earlier` (the retained upgrades before the target, with binaries); `--rollback` picks the newest earlier one older than the target, else this CLI's own version with empty binaries if older, else fails; `--binary` is optional at parse time and required at run time; SSH reads the entry through hidden `op upgrade --local`; tags stay until a later task; (b) add a version argument to `--rollback` and nodes report the version of their `orchester.prev`. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q70 — D12.3 — The target in `may_start`, the version of `orchester.prev`, and retries
- Context: D12.3's `may_start(order, reports, liveness, own)` has no argument naming the target version the nodes before must report. A rollback with empty binaries (Q69) must restore `orchester.prev`, but nothing says how a node knows which version that file is. Nothing says whether a node retries an upgrade that failed (download, self-check).
- Options: (a) `may_start` takes the target as a fifth argument; the version of `orchester.prev` is written to `orchester.prev.version` when the swap happens and a rollback restores the file only when it matches; a node tries each published upgrade once and waits for a new one after `Failed`; (b) run `orchester.prev self-check` to read its version, and retry failed upgrades on a timer. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q71 — D12.4 — Who reports a failed start, what ends the 60 s window, and the status table
- Context: D12.4 step 2 has the new binary report `Failed { reason }` "if it got far enough to write" when its start fails, but a start that failed before the registry opened cannot write, and once `orchester.prev` is back the old binary would try the same upgrade again. "Finish its first sync with a member" has no signal in the code. Step 3 names no columns' format, and `VersionEntry` has no fields in the spec.
- Options: (a) the marker `<data dir>/upgrade-attempt` holds the version, the restart time (unix seconds) and, after a failed start, the reason; the restored old binary reports `Failed { "{v} failed to start: {reason}" }` and does not try that version again until another upgrade is published; the window ends when the new binary has reported `Running` and sees another member's `version/` report (or is the only member), and only an error of `run_until` within 60 s of the restart rolls back (a crash or a hang does not); `VersionEntry { node_id, version, target, state }` with `UpgradeState` moved to `types`, the table shows the full node id and the state in lower case (`failed: <reason>`); SSH reads it through hidden `op upgrade-status --local`; (b) the new binary reports before it exits, and a timer rolls back a start that has not confirmed within 60 s. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q72 — D14.1 — Listing interfaces, the fake's wake, and a machine without logind
- Context: D14.1's `MagicPacketWaker` picks "the interface whose subnet contains one of the target's subnets", which needs the machine's interface addresses; the spec names `zbus` but no crate for that. The e2e fake writes `woken` markers, but a waker on another machine cannot write into the sleeping machine's directory. The spec does not say what the daemon holds as `PowerControl` when logind is not reachable (e2e, CI).
- Options: (a) `nix` (already in the workspace for the helper) with its `net` feature for `getifaddrs`; loopback, link-local and overlay (`10.213.0.0/16`) addresses are not LAN subnets; the packet goes to the interface's directed broadcast address, from a socket bound to its address, and the interface must contain the target's subnet (equal or narrower); `MarkerPower` writes `suspended`/`hibernated`, then listens on UDP port 9 and on a magic packet for its own MAC writes `woken`, removes the sleep marker and signals the resume, so e2e wakes go through the real `MagicPacketWaker`; without logind the node holds a `NoPower` that refuses every call (it never suspends); `zbus` 6 with only its `tokio` and `proxy` features; (b) read `/proc/net/fib_trie` by hand, and a shared volume for the e2e markers. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q73 — D14.2 — What "neither suspect nor dead" means for an asleep node
- Context: D14.2 step 3 says an `Asleep` node is neither suspect nor dead until a wake failed, but `Liveness` has only `Alive`, `Suspect` and `Dead`, and the scheduler, the majority and DNS read it. It also does not say how a node learns that a member is asleep, nor how silence counts after a failed wake or after the resume.
- Options: (a) the tracker reads every `power/` report (on each registry event) and keeps an asleep member `Alive` (it counts for the majority and keeps its placements); once a wake was sent and 60 s passed without `Awake`, it is `Suspect` and dead `dead_after` intervals later, unless heartbeats return; an `Awake` report after sleeping counts as heard at that moment; the scheduler learns asleep nodes from `Tracker::is_asleep`; (b) append `Liveness::Asleep` and teach every reader about it. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q74 — D14.3 — What counts as a section, how a section names a node, and `cluster show`
- Context: D14.3 says "every top-level `node(..)` value is a section", but Rhai's scope only holds named variables; a `node(..)` call that is not assigned would be lost. It does not say how `NodeSelector::Id` matches (full id or prefix), what happens with two sections for one node, or what `cluster show` prints before any config was applied.
- Options: (a) every `node(..)` the file calls is a section, in call order; `Name` matches the name the node reports (its hostname until it reported one), `Id` an id prefix of at least 8 hex characters, as `Pin::NodeId` does; the first matching section counts; the fold refuses two sections with the same selector and an empty one; `power:` takes `power(..)` or a plain map; `cluster show` prints `No cluster config applied` before the first, and over SSH runs `cluster show --local` on the node; (b) only named variables, full ids only. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q75 — D14.4 — Busy containers without a check, sessions, wake hooks and the keeper
- Context: D14.4 says a busy-only container without a `busy_check` holds the node "while the container's CPU is above 5 % or it has open connections on its ports", but neither the daemon nor the helper can read a container's CPU or sockets, and the spec appends only `HelperRequest::Exec`. It does not say how the node learns other programs' inhibitors and logged-in sessions (`PowerControl` has no call for it), how a node with a wake hook but alone on one of its subnets is kept (it would be that subnet's keeper), nor what own work is.
- Options: (a) a busy-only container whose busy state cannot be told (no check, or the check did not run) holds the node; `Exec` runs the check through containerd's exec with the container's own process settings, killed after 10 s, answered by an appended `HelperResponse::Exited { code }`; `ContainerRuntime::exec` and `PowerControl::held_by_others` are new trait methods with defaults (`Unavailable`, `false`); logind's `ListInhibitors` (another program's `sleep`/`idle` lock, `block` or `delay`) and `ListSessions` (a session of class `user`) hold the node; with a wake hook, a subnet no other member is on needs no keeper; own work is an image pull of the reconciler or the node's upgrade `Downloading`/`Restarting`; the keeper of a subnet that is awake but not `Alive` keeps everyone on it awake, also when it is dead, until it is removed or reports asleep; (b) add helper requests for a container's CPU and sockets. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q76 — D14.5 — The POWER column, asleep nodes in placement, wake hooks and sleep requests
- Context: D14.5 adds a `POWER` column to `orchester nodes` without a request that carries the power reports (`NodeStatusEntry` has a fixed postcard layout). It does not say how owners avoid asleep nodes (they are `Alive` for the tracker, Q73), on which members a wake hook runs, what `SleepSent` means when the target is another node, what a sleep request does to a node without a power policy, nor how the e2e test sleeps "node2" when node2 may be the island's keeper (which never sleeps).
- Options: (a) append `ControlRequest::PowerStates` → `ControlResponse::PowerStates { reports }` (any session); `nodes` shows `POWER` after `STATUS` when a node knows power reports; for planning an asleep member counts as `Suspect` (keeps its placements, takes nothing new, owns nothing); an owner wakes the asleep node a pin names, or, for a replica with nowhere to go, the first asleep active member in the container's rendezvous order; a DNS lookup of a name wakes the first node of its replicas when all of them sleep; a node sends at most one wake per target every 30 s; a member with a wake hook runs it for every wake, one without sends the magic packet only to targets on its subnet; `WakeNode` for a non-member fails; `SleepSent` means passed on (the target checks and decides in the background); a sleep request skips the idle timeout but not the rest of `decide`, so a node without a power policy or the keeper stays awake; check wakes go out every minute to members asleep over 24 h that are still `Alive`; `node sleep`/`node wake` take a node id like `node drain`; the e2e test sleeps node2, or node3 when node2 is the keeper; (b) a `power` field on `NodeStatusEntry` and name arguments. I'd pick (a).
- Decided provisionally on branch claude/project-thread-vi7c3u: (a).
- Answer: (Felix)

## Q83 — D6.5 — What `egress` in the compose file means
- Context: `egress` lets a container reach everything outside, certain domains, only the overlay, or nothing. The values were asked for; the default and the details were not.
- Options: (a) `container(#{ egress: … })` takes `Egress::All` (the default, as with other container engines), `Egress::Domains(["example.com", "*.example.com"])` (which includes the overlay; `*.` covers the names below, not the domain itself), `Egress::Overlay` and `Egress::None` (no outgoing connection at all, other containers included). Answers to connections others opened always pass. The space isolation stays in force on top. A container with anything but `All` reaches of its node only the DNS port, and nothing of the other nodes' own addresses; (b) `Overlay` as the default, so every deployment names what it needs. I'd pick (a).
- Decided provisionally on branch claude/project-thread-86pqxn: (a).
- Answer: (Felix)

## Q84 — D6.5 — How domains are enforced
- Context: The firewall knows addresses, not names.
- Options: (a) the node's resolver answers a container only for names it may reach (`NXDOMAIN` else) and opens the addresses of its answers for that container, for an hour after the last answer. Limits: a domain that shares its address with others (a CDN) opens those too; a program that brings its own addresses, or a resolver of its own, reaches nothing; (b) a proxy that checks the server name of every TLS connection. I'd pick (a), and (b) later if the CDN limit matters. A host firewall of its own that drops forwarded packets in another nftables table (firewalld) still has to allow the overlay's interfaces; Docker's and the iptables `FORWARD DROP` policy are handled.
- Decided provisionally on branch claude/project-thread-86pqxn: (a).
- Answer: (Felix)

## Q85 — D8.5 — A container that exits
- Context: Nothing said what happens when a container's process ends; it stayed down.
- Options: (a) it is started again whatever its exit status, in place (its files and log stay), after 0, 2, 4, … at most 300 s; ten minutes of running start the count again. A node that comes back starts what it ran before only after it saw a majority of the members for 5 s (or after 30 s without one), as they may have moved it meanwhile; (b) a `restart` field with never / on failure / always. I'd pick (a) now; (b) fits jobs and can come with them.
- Decided provisionally on branch claude/project-thread-86pqxn: (a).
- Answer: (Felix)

## Q86 — D4.6 — Deployments of delegated keys after a root rotation
- Context: A root rotation kept only what the root key itself had signed, so what delegated keys had deployed vanished with it.
- Options: (a) the rotation's keep list names the current operations of every key, so the deployments stay; the delegated keys themselves have to be granted again; (b) what a delegated key deployed ends with the rotation. I'd pick (a).
- Decided provisionally on branch claude/project-thread-86pqxn: (a).
- Answer: (Felix)

## Q87 — D4.6 — Two rotations signed by the same retired key
- Context: Whoever holds a retired root key can sign another rotation, and nodes ordered them by sequence alone, so a node could be moved to another chain after the fact.
- Options: (a) a node stores the rotations it followed and only goes on from there; a node that joins later follows what its peers followed as far as it can tell; (b) as before. I'd pick (a).
- Decided provisionally on branch claude/project-thread-86pqxn: (a).
- Answer: (Felix)

## Q88 — D12.3 — What an upgrade checks and where the helper runs from
- Context: A node installed whatever binary was published under a version, and the root helper ran the binary the daemon's user can replace.
- Options: (a) `self-check` has to print the published version and the node's target, else the upgrade fails; the helper runs from its own copy, `/usr/local/libexec/orchester-helper`, that only root can write. So an upgrade does not reach the helper: `sudo orchester helper install` on the node does, and is needed for this change and whenever the helper protocol grows; (b) the helper follows the daemon's binary as before. I'd pick (a).
- Decided provisionally on branch claude/project-thread-86pqxn: (a).
- Answer: (Felix)

## Q89 — D3.2 — Limits and stored formats
- Context: `ContainerSpec` gained `egress`, and a few inputs had no limit.
- Options: (a) the stored format of a deployment changes: deployments made with an earlier build of this branch's base cannot be read any more and have to be deployed again (nothing on main stores any yet); at most 1000 replicas and 256 domains per container; node names, host names and capabilities hold only letters, digits, `.`, `_` and `-` (63 bytes); a response to a client is at most 64 MiB. (b) an appended `Deploy` variant that keeps the old ones readable. I'd pick (a) while this is a prototype.
- Decided provisionally on branch claude/project-thread-86pqxn: (a).
- Answer: (Felix)

## Q90 — D6.3 — Fragments on the iroh path
- Context: `orch0` has an MTU of 1280, but a QUIC datagram often holds less, so full-size packets were dropped.
- Options: (a) such a packet travels in fragments (hop byte with bit 0x80, id, index, count), put together per connection within 5 s; nodes of older versions drop them, as they dropped the packet before. The node's own iroh packets never go into `orch0`: iroh finds the overlay's addresses by itself and would carry a connection inside itself; (b) a smaller MTU for the overlay, below IPv6's minimum of 1280. I'd pick (a).
- Decided provisionally on branch claude/project-thread-86pqxn: (a).
- Answer: (Felix)

## Q91 — D7.3 — Hardening and housekeeping of containers
- Context: Containers ran without a seccomp profile, their logs grew without limit, and a tag kept naming the image first pulled into a space.
- Options: (a) Docker's default seccomp profile for every container; a log over 10 MiB keeps its last 10 MiB in `<log>.1` and starts empty (output written in that moment is lost); a container is created from the image its tag names now; the helper answers within 60 s, or 30 min for a pull; (b) make them configurable per container. I'd pick (a).
- Decided provisionally on branch claude/project-thread-86pqxn: (a).
- Answer: (Felix)

## Q92 — D14.4 — What keeps a node awake, and its last report
- Context: Any delay lock counted as an inhibitor (NetworkManager always holds one, so such a machine never slept), and `docker0` counted as a shared network.
- Options: (a) only `block` locks hold a node; only interfaces that lead outside count (a network card, a bridge, bond or VLAN on one, or the default route's); before it sleeps a node waits 2 s so its `Asleep` report reaches the others; (b) wait until a member confirmed the report. I'd pick (a).
- Decided provisionally on branch claude/project-thread-86pqxn: (a).
- Answer: (Felix)

## Q93 — D19.11 — Unpacking a released image
- Context: The image is about 2.1 GB, and GitHub takes release files up to 2 GiB. So D19.11 publishes it compressed with zstd, as its spec says. `orchester image write` has to unpack it, and no spec names a crate for that. D19.5 reads the uncompressed image only.
- Options: (a) add the crate `zstd` (the C library, linked in) with D19.11; (b) `ruzstd`, all Rust, slower; (c) make the image smaller than 2 GiB, by leaving out the room behind the first slot, and publish it uncompressed. I'd pick (a).
- Decided provisionally with the release workflows of D19.11: (a). The manifest describes the unpacked image, and unpacking stops at the size it names.
- Answer: (Felix)

## Q94 — D8 — Where the data of a volume lies, and what happens to it
- Context: `volumes` were read and ignored. The design wants static volumes that stay on a node and dynamic ones that are replicated (D18, not specified yet).
- Options: (a) a static volume's data lies in `/var/lib/orchester-volumes` on the node its replica first ran on, one per replica, seeded with what the image has at that place, like Docker's named volumes. Such a replica is sticky: it waits for its node, a drain or a pin does not move it, and deployed again it starts where its data is. An undeploy keeps the data; `orchester volumes remove` deletes it. `host_path` needs the `host-access` right and root's `orchester helper allow-host-path <dir>` on the node. A dynamic volume is refused until D18 is there; (b) delete the data with the deployment. I'd pick (a).
- Decided provisionally: (a).
- Answer: (Felix)

## Q95 — D3.2 — How a container's spec is stored
- Context: Specs are kept in signed operations in postcard, which cannot grow a struct, and the release will add fields (`files`, health checks, …).
- Options: (a) a spec is stored as one JSON text inside the operation, and default values are left out: fields can be added later without a migration, and a spec that does not use them keeps its hash, so an upgrade restarts nothing. Deployments made before this have to be deployed once more, as with Q89; (b) a new `Deploy` variant for each change. I'd pick (a), before anything productive stores a deployment.
- Decided provisionally: (a).
- Answer: (Felix)

## Q96 — D8 — What `host` and `expose` do
- Context: Both fields of `port(…)` were read and ignored, and the design names them without saying what they do.
- Options: (a) `host: 8000` opens port 8000 on the nodes that run a replica, and two containers with the same one run on different nodes. `expose: true` opens the port on every node of the cluster; a node without a replica passes connections on over the overlay, and the container then sees that node as the client. Nobody else can have an exposed port, so a node refuses such a deployment. A port another program on the node serves stays with that program, and `ps` says so. `protocol: Protocol::Udp` for UDP; (b) `expose` only as a note for a firewall. I'd pick (a).
- Decided provisionally: (a).
- Answer: (Felix)

## Q97 — D8 — How a deployment replaces replicas
- Context: Every node replaced its replicas as soon as it saw a new version, so a deployment took all of them down at once, and a version that does not work took the service down. Health checks were read and ignored.
- Options: (a) `health_check` (HTTP, TCP or a command) on the container, a proxy's check as the default. One that fails gets no connections and starts again (`restart: false` leaves it). A replica that works is replaced only when those before it run the new version and all others are ready, `parallel_updates` (1) at a time; one without a health check is ready after 10 s. A version that does not work stops at the first replica. Before a replica ends, its name and ports stop leading to it for 7 s; it then has `stop_seconds` (10) after SIGTERM; (b) leave this to the user. I'd pick (a).
- Also: `restart: Restart::OnFailure` or `Never` for jobs. A job that was interrupted runs again, one that ended does not, except on another node after its own is lost. `share_node: true` lets replicas share a node when no other has room; without it the rule stays that they never do. Changing `replicas`, `pin`, `proxy`, `health_check` and the like restarts nothing.
- Decided provisionally: (a).
- Answer: (Felix)

## Q98 — D7 — Images from private registries
- Context: Nodes could pull only images that everyone can.
- Options: (a) `orchester registry login <registry> [--space <space>]` stores the credentials as a secret of the space (or the cluster), encrypted like the others, under a reserved name that no container can read. A node uses those of the nearest space of the container, and hands them to containerd for this registry's host only, so a mirror does not learn them; (b) credentials in the `config.toml` of every node. I'd pick (a).
- Open: Registries whose passwords expire after hours (AWS ECR) need a `registry login` from a scheduled job.
- Decided provisionally: (a).
- Answer: (Felix)

## Q99 — D15 — How a proxy learns what it serves
- Context: §11 wants Caddy configured over its admin API and Traefik over its HTTP provider. Caddy's admin API asks for no password, so opening it beyond the container would let every container that reaches the proxy take it over.
- Options: (a) The node writes the configuration into a directory that the proxy sees at `/etc/orchester`, read-only, and runs `caddy reload` in the container; Traefik watches the directory. Without a Caddyfile (or, for Traefik, a `command`) of the user, the proxy starts with that configuration; a Caddyfile of the user can `import /etc/orchester/Caddyfile`; (b) as §11 says. I'd pick (a).
- Routes: A container with `proxy` is served by the nearest proxy in its space or above, under `subdomain` of the proxy's `BASE_DOMAIN` or a whole `domain`, optionally only below a `path`. The proxy gets the addresses of the replicas that are ready. A deployment that wants a name another container has is refused.
- Settings in the proxy's `env`: `BASE_DOMAIN`, `HTTPS` (`auto` for Let's Encrypt, `internal`, `off`), `ACME_EMAIL`. Certificates live in `/data`, which should be a volume.
- Limits: Several replicas of a proxy do not share certificates, so use one with `expose: true`, which every node leads to. A request that reaches the proxy through another node shows that node's address as the client. Traefik has no `Random` and needs 3.4 for `LeastConnections`.
- Decided provisionally: (a).
- Answer: (Felix)

## Q100 — D18 — How a volume is replicated
- Context: §9 and Q2 want `VolumeMode::Dynamic` volumes in the first version, "as own design pass". The release waits for them.
- Options: (a) block replication of our own (`crates/volume`): each replica's volume is an ext4 disk whose blocks are on `replicas` nodes (3 by default). The node that runs the container writes, and `fsync` returns once all copies that are in sync have the data. A copy that does not answer for 10 to 20 s is left out, which a majority of all nodes has to agree to; it catches up later. The container starts only on a node with a copy in sync, and that takes a majority, too, so a node that is cut off can write nothing that counts; (b) DRBD: needs a kernel module on every node; (c) replicate files instead of blocks (Syncthing, GlusterFS): no order of writes, so databases break. I'd pick (a).
- How: The disk is a file in a FUSE file system of a process of its own, which outlives the daemon and the helper (`orchester volume-server`), with a loop device on it. It runs as the daemon's user. The nodes agree with one-round Paxos (CASPaxos) over iroh, one register per volume; a change of the members goes through a joint majority of the old and the new ones.
- Limits: With two nodes, one that is gone stops the volume, as there is no majority: use one node or at least three (a small one that runs no containers is enough). One container writes at a time: each replica has its own volume. A volume can grow, not shrink.
- A volume that was static keeps its data: it is copied once into the replicated one, and the original stays until `orchester volumes remove`. The way back is refused.
- Decided provisionally: (a).
- Answer: (Felix)

## Q101 — D18 — What a node needs for replicated volumes
- Context: The helper needs FUSE, loop devices and `mkfs.ext4`/`resize2fs` (e2fsprogs) of the node. All common distributions have them, small container images do not.
- Options: (a) use what the node has, and say what is missing in `ps` when a container needs it; (b) our own FUSE-only file system without a loop device: slower, and not what databases are tested on. I'd pick (a).
- Decided provisionally: (a).
- Answer: (Felix)

## Q102 — D17 — Shells and followed logs
- Context: `logs` showed the last lines once, and there was no way into a container.
- Options: (a) sessions that stay open: `logs -f` and `exec` go through the node that is asked to the node that runs the replica. Over SSH that is a stream of its own (`orchester session`); over iroh an ALPN of its own, where `exec` needs the `deploy` right for the space of the container, as whoever may deploy there can run anything in it anyway; (b) SSH to the node and `ctr`. I'd pick (a).
- Decided provisionally: (a).
- Answer: (Felix)

## Q103 — D3 — When a deployment is done
- Context: `deploy` ended once the operation was signed; whether anything ran was a matter of asking `ps`.
- Options: (a) `deploy` waits until every replica runs the new version and is ready, shows how far each is, and fails if one cannot work (`--timeout`, 10 minutes). `--detach` or `ORCHESTER_DETACH` ends at once, as before; (b) the other way around, with `--wait`. I'd pick (a), as a pipeline that ignores a broken deployment is the worse default.
- Decided provisionally: (a).
- Answer: (Felix)

## Q104 — D13, D18 — Backups
- Context: Nothing could be saved outside of the cluster.
- Options: (a) `cluster backup` writes the live deployments, pins and secrets to one file, encrypted with a passphrase or to a key (age); `cluster restore` signs them again, in this or another cluster, so the root key stays what authorises them. A daemon gives out the clear secrets only through its control socket, that is over SSH. `volumes backup` and `restore` stream a tar archive of a volume. The container is paused meanwhile, so the files fit together; `--live` does not pause it; (b) snapshots of the disks: only for replicated volumes. I'd pick (a).
- Decided provisionally: (a).
- Answer: (Felix)

## Q105 — D9 — Metrics
- Options: (a) the daemon serves Prometheus metrics over HTTP where `metrics_listen` says, and nowhere by default, as they have no password; (b) push to a server. I'd pick (a).
- Decided provisionally: (a).
- Answer: (Felix)

## Q106 — D2 — How a member is reached
- Context: After a power cut nodes came back with each other's addresses. iroh asks all known addresses at once and fails for good if another node answers first, so members stayed apart.
- Options: (a) the daemon asks each reported address who is there (`orchester/who/1`, which anyone may do and which answers with the handshake alone), and gives iroh only addresses where the member has just answered; (b) wait for a fix in iroh. I'd pick (a).
- Also: iroh-gossip may ignore a node that restarts within seconds, as it still counts as a neighbour; the others then took it for dead for good. A node without a gossip link to a member now has that member end the old one first (`orchester/gossip-apart/1`, members only). Can go once iroh-gossip handles it.
- Decided provisionally: (a).
- Answer: (Felix)

## Q107 — D12 — How orchester gets onto a server
- Context: `init` and `join` needed a binary, containerd and nftables on the machine, and `sudo orchester helper install` afterwards.
- Options: (a) `scripts/install.sh` installs the command, and with `--node` what a node needs. `init <server>` and `join <server>` run it over SSH if orchester is missing there (`--no-install` does not). As root it makes a user `orchester`, which the daemon runs as in a system service, so nothing that the network reaches is root; for another user it stays that user's service; (b) packages (deb, rpm). I'd pick (a) for now.
- Limits: x86_64 and aarch64 with systemd. Tried on Ubuntu 24.04; Debian, Fedora, RHEL, openSUSE and Arch are written from their documentation and not tried yet.
- Decided provisionally: (a).
- Answer: (Felix)

## Q108 — D12 — Upgrades and the helper
- Context: `cluster upgrade` needed the binaries by hand and left the helper, which runs as root, as it was.
- Options: (a) `cluster upgrade --version 1.2.0` downloads the binaries of the release and checks them against its `SHA256SUMS`; it first replaces the helper of every node over SSH, as a new helper understands an old daemon, then publishes the signed upgrade as before. The daemons still cannot replace what runs as root. `--skip-helpers` leaves them; `ORCHESTER_RELEASES` names a mirror; (b) the helper checks the signature and replaces itself. I'd pick (a).
- Decided provisionally: (a).
- Answer: (Felix)

## Q109 — D12 — macOS
- Context: People who deploy often use a Mac, but only Linux machines can be nodes.
- Options: (a) release the command for macOS as well, without what only a node does; `init` and `daemon` there say that a node needs Linux; (b) Linux only. I'd pick (a). Windows works through WSL.
- Decided provisionally: (a).
- Answer: (Felix)

## Q110 — D8 — Planning with an incomplete picture
- Context: A node that just joined, or was cut off, may know that an entry of the registry exists before it has its content, or may not know it at all. An owner took that for "not placed" and placed a replica a second time; with equal fencing tokens the newer owner always wins, so a container could start without its data.
- Options: (a) an owner plans only after it synced the registry since it sees a majority, leaves alone what a placement or report without content is about, and waits 3 s for news of a placement while it is new to the majority. It waits at most 30 s, as the content may be lost with its node; (b) another order for equal fencing tokens. That only changes who loses. I'd pick (a).
- Also: a replica with a replicated volume that went down starts again only after a sync since then (at most 30 s), as its volume may have moved. A node cut off before took it back from the one that had it.
- Also: for 22 s after a node sees a majority again, it moves nothing away from nodes it takes for dead: it may only not have heard them while it was cut off.
- Decided provisionally: (a).
- Answer: (Felix)

## Q111 — D2 — Gossip links that never come back
- Context: After a connection to a node that is no neighbour yet failed, iroh-gossip (0.101) never dials that node again, or goes on sending into the closed connection. When a third node joins it refuses the second one, which it does not know yet, and both end up like that for good. The first node passes their messages on, so nobody notices; when it fails, the other two do not hear each other, see no majority and move nothing.
- Options: (a) the daemon dials a member it has no link to itself and gives gossip the connection, every 15 s until there is a link (extends Q106); (b) wait for a fix in iroh-gossip. I'd pick (a).
- Decided provisionally: (a).
- Answer: (Felix)
