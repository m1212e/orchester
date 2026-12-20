# Questions for Felix

When a spec is wrong, unclear or contradicts the code, an agent does not
change the spec. It adds a question here, sets the task to "blocked" with
`blocked_by = "docs/questions.md Q<n>"`, and ends the session.
Felix answers below the question and updates the spec; then the task goes
back to "todo".

Format:

```
## Q<n> — <task id> — <one-line question>
- Context: what the spec says, what the code does, what is unclear.
- Options the agent sees, with the one it would pick and why.
- Answer: (Felix)
```

---

# Design questions from the D0–D14 design pass (2026-12-20)

The phase specs `docs/specs/d*.md` are written with the recommended answer
to each question below. Every task that depends on a question is `blocked`
with `blocked_by` naming it. Once Felix answers, a supervised session sets
the tasks to `todo` (or rewrites the spec where the answer differs from the
recommendation).

## Q1 — all D phases — Phase order, and splitting D9

- Context: `orchester.md` §23 lists D0–D14 "in rough order". Several phases need later ones: D0 sessions for CI should accept delegated keys (D4); placement owners (D8) need liveness from heartbeats (D9); self-healing (D9) needs placement (D8). D1 and D5 have no work left (D1's `orchester/peer/0` placeholder gets its first use in D8 `logs` forwarding only if needed, see `d8-scheduler.md`).
- Recommendation: build in this order: D3 → D4 → D0 → D2 → D9 part 1 (heartbeats, liveness, majority) → D7 → D8 → D6 → D9 part 2 (self-healing) → D10 → D13 → D11 → D12 → D14. D1 and D5 get no tasks. `orchester.md` §23 would be updated to say so.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q2 — scope — What is v1, and what is deferred?

- Context: `orchester.md` §23 says "Not yet phased: topology and islands (§9), volumes (§15), resource management (§18), proxy integration (§11)". §15 has no host path field on `VolumeSpec`; dynamic volumes are replicated block storage, a project of their own. §10 names `keys.rhai`/`secrets.rhai` without saying what they contain. §12 names a `ReadSecrets` capability, but an SSH agent cannot decrypt, so no CLI command could use it.
- Recommendation:
  - New phases after D14: **D15** proxy integration (Caddy admin API, Traefik HTTP provider, §11), **D16** static volumes (adds `host_path` to `VolumeSpec`, `HostAccess` only), **D17** live TUI data. Specs for these follow in a second design pass.
  - Deferred past v1: dynamic (replicated) volumes, the measured topology graph and islands (§9; v1 uses "same subnet" wherever §19 says "until islands exist"), automatic resource adjustment (§18; v1 applies `resources` as cgroup limits), learned scheduler weights and weight overrides in `compose.rhai` (v1 uses fixed weights), `keys.rhai` and `secrets.rhai`, the `ReadSecrets` capability, the podman runtime.
- Answer: (Felix, 2026-12-20) The recommendation, but dynamic (replicated) volumes are in v1 too, as their own phase after D16 (call it D18); it needs its own design pass. Everything else in the deferred list stays deferred.

## Q3 — D3 — Store operations in the node registry document?

- Context: §7 says operations live in iroh-docs under `ops/<blake3>`; it does not say which document. A second document needs a second ticket in the join protocol (`JoinResponse::Accepted` is a postcard struct variant; adding a field breaks old nodes) and a second first-sync.
- Options: (a) the registry document, under the prefix `ops/`; (b) a new state document, its ticket sent in a new appended `JoinResponse` variant.
- Recommendation: (a). One document, one sync, the R4 limits cover it, and the registry's rule "an entry counts only for its signature" already holds. The registry will grow with the operation log; compaction is deferred past v1.
- Answer: (Felix, 2026-12-20) (b): a separate state document, kept small by a retention policy ("e.g. the last 5 updates per entity or 1 year"). Worked out in `roadmap.md` "Retention" and task D3.7: per-object sequence numbers instead of `supersedes` hashes, keep the last 5 versions and tombstones, drop conflicts/invalid after 30 days of cluster time. The ticket travels in a founder-written `state-doc` registry entry, so the join protocol stays unchanged.

## Q4 — D3 — The signed operation envelope

- Context: §7 sketches `SignedOperation { schema_version, payload, token, signer, signature, clock }` with a raw signature. Root and delegated keys are SSH keys in an agent, which signs `sshsig` best and gives domain separation for free.
- Recommendation:
  - `SignedOperation { schema_version: u16, payload: Vec<u8>, token: Vec<u8>, clock: Hlc, signature: String }`, where `signature` is a PEM `sshsig` in the new namespace `orchester-operation` over the postcard bytes of `(schema_version, payload, token, clock)`. The signer is the public key inside the `sshsig`, so there is no separate `signer` field. `token` is empty for the root key.
  - The operation hash is `blake3(postcard(SignedOperation))`; the entry key is `ops/<hex hash>`.
  - `Hlc { wall_ms: u64, logical: u32 }`, set by the signer's machine. Nodes never refuse an operation for its clock (validity must not depend on when a node saw it); a far-future clock only orders that operation last.
  - The fold lives in a new pure crate `crates/state` (no iroh, no tokio), so it is tested without a network.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q5 — D3 — Objects, versions and conflicts

- Context: §7 says every object carries a version and an operation names the version it replaces (`supersedes`), but not what an object is or what happens on a mismatch.
- Recommendation: objects are a deployment (keyed by its root space, the deployed directory's name), a pin (container path), a secret (secret path), a node's scheduling state (node id), the secrets key, the cluster config and the upgrade (singletons). An object's version is the hash of the operation that last changed it; `supersedes` is `None` to create. In `(clock, hash)` order, an operation whose `supersedes` is not the current version is a **conflict**: kept out of the fold and reported. The CLI reads the current version from a node before it signs, waits for the outcome and reports "changed by someone else, run again" on a conflict.
- Update after Q3: versions are now per-object sequence numbers (`seq`), not `supersedes` hashes, so old versions can be pruned (see `roadmap.md` "Retention"). The question is whether that model and the conflict behaviour are right.
- Answer: Recommendation accepted with per-object sequence numbers (Felix, 2026-12-20).

## Q6 — D4 — Revocation and root key rotation: what stays valid?

- Context: §7 says a revocation has an "effective clock" and everything the key signed after it becomes invalid. But a thief with the key can backdate the clock, which the signer sets. §6 says after a rotation "every signature by the old key is refused" — that would also invalidate every deployment and secret the old root key signed.
- Recommendation: both statements carry a **keep list**: the hashes of the operations signed by the revoked (or old) key that stay valid, which the CLI fills from the current fold. Every other operation signed by that key, earlier or later, backdated or not, is invalid. Deterministic, and immune to backdating. A rotation (`RootRotation { cluster_id, sequence, new_key, members, keep }`) is signed by the old key and countersigned by the new key (proves the new key is in the agent, so a typo cannot lock the cluster out). CLI: `orchester root-key rotate --new-pubkey <file>`.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q7 — D4 — Rights of delegated keys, and the `keys` CLI

- Context: §7 names `Deploy` and `HostAccess`, §12 `ReadSecrets`; nothing lists the full set or the CLI flags.
- Recommendation: rights `deploy` (deploy, undeploy, redeploy), `host-access` (host ports, proxy backends, later host paths; only the root key can grant it, Biscuit attenuation cannot add rights), `secrets` (set and delete), `pin`, `nodes` (drain, cordon, wake, sleep). Not delegable: node removal, key management, root rotation, cluster config, upgrades. A token is scoped by space prefixes (a prefix `p` matches `p` and `p/…`) and expiry; expiry is judged against the operation's clock. A deploy replaces a whole root space, so deploying needs a scope that covers the root; keys scoped to a subspace are for secrets and pins. `orchester keys add <name> --pubkey <file> --allow deploy,pin --space my-app [--space …] [--expires 90d] [--out <file>]` signs the token with the root key and records a root-signed `RegisterKey` operation so `keys list` works; `keys revoke <name>` signs a revocation with a keep list (Q6). `keys add` without `--pubkey` takes the key from the agent (fixes the stub's help text).
- Answer: (Felix, 2026-12-20) Everything is delegable except root key rotation; with Biscuit kept, minting tokens (keys add/revoke) also stays with the root key, since a Biscuit cannot be handed to a new holder. Delegable rights: deploy, host-access, secrets, pin, nodes, join, remove-node, cluster-config, upgrade (overrides §20's root-only upgrades). Space-less operations need cluster-wide scope (--space '*'). New task D4.8 for delegated join tokens and removals.

## Q8 — D0 — Client protocol and flags, built after D4

- Context: §5 specifies a root-signed `Signed<SessionClaims>`. A CI runner should not hold the root key.
- Recommendation: build D0 after D4. A session is `Session { claims: SessionClaims { cluster_id, client_id, expires_at }, token, signature }` (namespace `orchester-session`), signed by the root key or by a delegated key with its Biscuit token; sessions live at most 1 h. On `orchester/client/0` (open in the gate) the client sends the session on the first stream, then one `ControlRequest` / `ControlResponse` per stream, the same enums as the control socket. CLI: `--iroh` on every command that takes `--via`/`--local` (dial the nodes of the cluster file over iroh instead of SSH), and a global `--identity <file>` / `ORCHESTER_IDENTITY` (sign with an OpenSSH private key file instead of the agent).
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q9 — D2 — Gossip messages

- Context: iroh-gossip tells only which neighbour delivered a message, not who wrote it.
- Recommendation: every gossip message is `GossipEnvelope { sender: [u8; 32], sent_at_ms: u64, payload: Vec<u8>, signature: [u8; 64] }`, signed with the sender's node key over the topic name, `sent_at_ms` and `payload`. Receivers drop messages from non-members, with a bad signature, older than 5 minutes or more than 1 minute in the future. Topic ids are `blake3::derive_key("orchester gossip topic v0", cluster_id ‖ topic name)`, so two clusters never share a topic. Payloads are postcard enums that only grow at the end.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q10 — D8, D6, D14, D12 — Node names and new node reports

- Context: `Pin::Node("node-4")` and `cluster.rhai` sections pin nodes "by name", but nodes have no names anywhere. Later phases need more node-written facts (WireGuard/overlay data, power state, version, running containers). `NodeRegistryEntry` is postcard, so it cannot grow fields.
- Recommendation: each new fact is its own author-checked registry key, written by the node about itself like `nodes/<id>`: `names/<id>` (the machine's hostname, sent at every start), `net/<id>` (D6), `power/<id>` (D14), `version/<id>` (D12), `status/<id>` (running containers, D8). A name that two members report is ambiguous: a pin by that name is refused with a clear error. `orchester nodes` gets a `NAME` column.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q11 — D8 — Placement records, and where `Pin::Auto` is locked

- Context: §13 says the owner writes the placement and "`Pin::Auto` picks once, then the pin is recorded as an operation". Nodes cannot sign operations (only the root key and delegated keys can).
- Recommendation: placements are node-written entries `placements/<container path>/<replica>` (author = the owner that wrote it) holding `{ node, fencing, deployment version, restarts, sticky }`. A reader takes, per replica, the entry with the highest fencing token whose author is a member; ties go to the higher rendezvous hash of the author. `Pin::Auto` sets `sticky = true`, and owners keep a sticky placement on its node while that node is a member and not drained (it waits through a node failure instead of moving). `orchester pin set <container> --auto` records it as a signed pin operation; the lock itself lives in the placement.
- Answer: Recommendation accepted (Felix, 2026-12-20).

## Q12 — D6 — WireGuard, or IP packets over iroh?

- Context: §17 decides a `boringtun` WireGuard mesh. WireGuard needs direct UDP reachability between nodes; iroh's NAT traversal and relays do not help it, so a node behind NAT without a forwarded port could not join the overlay, though it is a full member over iroh. iroh's QUIC already encrypts and authenticates by node id.
- Options: (a) `boringtun` on its own UDP port as decided (second port, fails behind NAT); (b) a TUN device whose IP packets travel as QUIC datagrams over the existing iroh connection on a new ALPN `orchester/net/0` (no WireGuard; NAT traversal, relays and one port for free; encryption by QUIC/TLS with the node keys); (c) `boringtun` encapsulated over iroh (double encryption, no gain over b).
- Recommendation: (b). It keeps "one port, dial by key" (§8), works for every member, drops a dependency, and `--wg-backend` goes away. Throughput is lower than kernel WireGuard, which §17 itself says only matters at 10+ Gbps. This changes a decided section, so it needs your OK.
- Answer: (Felix, 2026-12-20) Both: maximum throughput by default, iroh as fallback. Kernel WireGuard (orchwg0, via the helper) for every pair of nodes that reach each other over UDP; IP packets as QUIC datagrams over iroh (orch0) for pairs where the WireGuard handshake fails. Chosen per peer, re-checked every 5 s (D6.6, D6.7). boringtun is dropped (the kernel module is a prerequisite), and so is --wg-backend. Heavy relayed traffic (> 1 MB/s over 60 s or > 1 GB/day to one peer) logs a warning and shows in `nodes`; orchester.md §17 gets updated.

## Q13 — D6 — Overlay addresses

- Context: §17 does not say how containers get addresses. No consensus is allowed for allocation.
- Recommendation: one IPv4 overlay prefix per cluster, default `10.213.0.0/16`, set by `cluster.rhai` later. Each node claims a /24 in its `net/<id>` report; on a collision the earlier claim wins (ties: lower node id) and the loser takes the next free /24 in a probe order derived from its node id. Containers get addresses from their node's /24, chosen by the node. The node's own overlay address is `.1` of its /24 and serves DNS (D11). IPv6 later.
- Answer: Recommendation accepted (Felix, 2026-12-20), and IPv6 now, not later: dual stack with a ULA /48 derived from the cluster id, node /64s and addresses mirroring the IPv4 ones (D6.9).

## Q14 — D6, D7 — The privileged helper

- Context: §16 decides `orchester-helper` but leaves open how it is installed, whether it forwards containerd gRPC or offers its own requests ("D7 decides"), and lists only WireGuard, containerd and ports, not the per-container network namespace, veth and firewall rules the overlay needs.
- Recommendation:
  - Install: `sudo orchester helper install --user <name>` writes `/etc/orchester/helper.toml` (user, uid, root public key), a system unit `orchester-helper.service` and starts it; it listens on `/run/orchester/helper.sock` (0660, the user's group) and checks `SO_PEERCRED` uid. `orchester init`/`join` over SSH run it with `sudo -n` when that works and print the command otherwise.
  - Requests are high level (`PullImage`, `CreateContainer` from a validated spec, `Start`, `Stop`, `Delete`, `Status`, `Logs`, `CreateTun`, `ContainerNetwork`, `ApplyFirewall`, `BindPort`, `Version`); the helper builds the OCI spec itself. Forwarding raw gRPC would let the daemon user pass any OCI spec, i.e. mount `/` and become root.
  - The helper also creates container network namespaces and veths and applies the nftables isolation rules.
  - In v1 the helper is upgraded by rerunning `helper install`; D12 upgrades only the user-space binary.
- Answer: Recommendation accepted (Felix, 2026-12-20). With Q12's answer the helper also manages the kernel WireGuard interface.

## Q15 — D7 — containerd bindings and e2e with real containers

- Context: §16 plans own bindings via `tonic` + `prost-build`. The containerd project publishes `containerd-client` (0.9, tonic 0.14), generated from its protobufs. The e2e machines have no container runtime today.
- Recommendation: use `containerd-client` (a spike S3 confirms it against containerd 2.x first). e2e node machines get containerd and runc and run `privileged: true`; a `registry` service in the e2e compose file serves a tiny test image built from `scratch`, so tests never pull from the internet.
- Answer: Recommendation accepted (Felix, 2026-12-20): containerd-client crate after spike S3; privileged e2e nodes with containerd+runc and a local registry with a test image.

## Q16 — D11 — DNS zone and resolver

- Context: §14 shows `db`, `db.api`, `db.api.my-app` but no zone, and no resolver address or library.
- Recommendation: zone `internal.` (reserved by ICANN for private use): `db.api.my-app.internal`. Each container's `resolv.conf` names its node's overlay address and the search list of its space and ancestors (`api.my-app.internal my-app.internal internal`). The resolver is `hickory-server` on port 53 of the node's overlay address (socket bound by the helper); names outside `internal.` go to the host's upstream resolvers. A container asking for a name in a sibling space gets NXDOMAIN.
- Answer: Recommendation accepted (Felix, 2026-12-20): zone internal., hickory-server on the node's overlay address, search list per space.

## Q17 — D10 — The cluster secrets key

- Context: §12 decides one cluster secrets key wrapped to each node key, but not the encoding or who writes the wraps.
- Recommendation: the key is an age X25519 identity. It is wrapped to each node with age's `ssh-ed25519` recipient built from the node id (node ids are Ed25519 keys), so nodes need no extra key. The admin's CLI generates it on the first `secrets set` and signs `SetSecretsKey { recipient, wrapped, generation }`. For nodes that join later, any member that holds the key writes `secrets-key/<node id>` (node-written); a node accepts a wrap only if it decrypts to a key whose recipient matches the signed operation. `node remove --rotate-secrets-key` signs a new generation wrapped only to the remaining members. The admin's machine never holds the key, so it cannot re-encrypt existing values: secrets set under the old generation stay readable by the nodes that have it (including the removed one) until the admin sets them again, and the command lists them. This matches §12 ("rotating the secret values themselves is the admin's call").
- Answer: Recommendation accepted (Felix, 2026-12-20): age X25519 key wrapped to node ids via age ssh-ed25519; members wrap for new nodes.

## Q18 — D12 — Upgrade binaries

- Context: §20 says one content hash; nodes may run x86_64 and aarch64. The binary (~30 MB) must get into iroh-blobs from the admin's machine.
- Recommendation: the upgrade operation lists one `(target triple, blake3 hash, size)` per architecture. `orchester cluster upgrade --version 1.2.0 --binary x86_64-unknown-linux-gnu=<path> [--binary …]` streams each binary over SSH (or `--iroh`) into one node's blob store, then signs the operation; nodes fetch the blob for their own target. The running version is `CARGO_PKG_VERSION`, overridable at build time with `ORCHESTER_VERSION` (the e2e builder uses this for a second binary).
- Answer: Recommendation accepted (Felix, 2026-12-20): one (target, hash, size) per architecture, uploaded over SSH or iroh.

## Q19 — all — New CLI surface

- Context: the specs need commands and output the CLI table in §21 does not list.
- Recommendation, all following the existing `--via`/`--local` pattern:
  - `orchester deployments` (table: ROOT, VERSION, CONTAINERS, RESTARTS) and `orchester ps [<space>]` (CONTAINER, REPLICA, NODE, STATUS).
  - `orchester root-key rotate --new-pubkey <file>` (Q6), `keys add` flags (Q7), `--iroh` and `--identity` (Q8).
  - `orchester cluster apply <file>` (§19, already decided), `orchester node wake|sleep` (decided).
  - `orchester helper install|check` and the hidden `orchester helper` service command (Q14).
  - `node remove --rotate-secrets-key` (Q17), `cluster upgrade --binary` (Q18).
  - `orchester nodes` gets `NAME`, `STATUS` (alive/suspect/dead) and later `POWER` columns.
  - From Q7/Q12/D2.5: `keys add --space '*'` for space-less rights, an `orchester nodes` `NET` column (wg/iroh/forwarded/relayed per peer) with the relay-traffic warning, and `relay = true` in the node config.
  - Hidden plumbing commands for SSH (like today's `--removal-file`): `orchester op submit --local --op-file -`, `orchester op status --local <hash>`, `orchester op version --local <object>`, `orchester blob add --local --file -`.
- Answer: Recommendation accepted as listed (Felix, 2026-12-20).

## Q20 — D3 — Freeze `ContainerSpec` before operations store it

- Context: D3 is the first phase that stores `ContainerSpec` with postcard (inside signed operations, kept forever). Postcard cannot add fields later without a schema version and a compatibility path. Later phases need fields the spec does not have: §19's `power` (`AwakeWhen`), a host path for static volumes (§15, Q2's D16), and an explicit command (most images need one, and the e2e tests do).
- Recommendation: add them in D3.1, before anything is stored: `ContainerSpec::command: Option<Vec<String>>`, `ContainerSpec::power: Option<AwakeWhen>`, `VolumeSpec::host_path: Option<String>`, all optional in Rhai. Unused fields are ignored until their phase.
- Answer: Recommendation accepted (Felix, 2026-12-20): add the three optional fields in D3.1.
