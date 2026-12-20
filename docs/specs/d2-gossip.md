# D2 — Gossip topics and peer addresses

`orchester.md` §8 (gossip topics). Depends on D3.3 (the `Node` handle), Q9.

After D2 every node is subscribed to the six topics of §8 with signed,
member-only messages, and can dial every member by node id even with
`--n0-services false`. The topics carry nothing yet except `orchester/ops`
announcements; D9, D8, D11 and D14 put their messages on them.

---

## D2.1

**Members are dialable by node id.**

Today a node dials others only with addresses passed explicitly (registry
sync). Gossip bootstraps by node id, so the endpoint must know members'
addresses itself.

Steps:

1. `crates/daemon/src/lib.rs`: build an `iroh::address_lookup::MemoryLookup`, add it to the endpoint builder with `.address_lookup(lookup.clone())` (in addition to the preset's lookups), and keep it in the `Node` handle.
2. New `crates/daemon/src/peers.rs`: `pub(crate) async fn refresh(lookup: &MemoryLookup, registry: &NodeRegistry, own_id)` adds an `EndpointInfo` with the reported direct addresses of every listed member except itself (`registry.list_nodes()`), replacing older info for that node (`set_endpoint_info`). `pub(crate) async fn keep_fresh(lookup, registry, own_id)` calls `refresh` at start and whenever a `nodes/` entry arrives (live events, same pattern as `removal_candidates`), and every 60 s.
3. Spawn `keep_fresh` in `run_until` after the first sync.

Tests (write first):

- `peers::tests::a_member_is_dialable_by_id_after_refresh` — two in-process nodes (`test_support`), relays and n0 off; node B is registered in A's registry with its address; after `refresh`, `endpoint_a.connect(EndpointAddr::new(b_id), ALPN)` (id only) succeeds.
- `peers::tests::a_removed_node_is_not_added` — a removed member's report is not added.

---

## D2.2

**The signed gossip envelope.** (Q9)

Steps:

1. New `crates/daemon/src/gossip/mod.rs` and `gossip/envelope.rs`:
   ```rust
   pub(crate) struct GossipEnvelope { pub sender: [u8; 32], pub sent_at_ms: u64, pub payload: Vec<u8>, pub signature: [u8; 64] }
   impl GossipEnvelope {
       pub(crate) fn seal(key: &SecretKey, topic: Topic, payload: Vec<u8>, now_ms: u64) -> Self;
       /// The sender, if the signature is valid for this topic and the message is fresh.
       pub(crate) fn open(&self, topic: Topic, now_ms: u64) -> anyhow::Result<PublicKey>;
   }
   ```
   The signature is the node key's Ed25519 signature (`SecretKey::sign`) over `blake3::derive_key("orchester gossip v0", postcard((topic.name(), sent_at_ms, &payload)))`. `open` fails with "bad signature", "too old" (`now_ms - sent_at_ms > 5 min`) or "from the future" (`sent_at_ms - now_ms > 1 min`). Encoded with postcard; at most 64 KiB.
2. `pub(crate) enum Topic { Health, Placement, Topology, Dns, Scheduler, Ops }` with `name()` (`"orchester/health"` …) and `id(cluster_id) -> TopicId` = `blake3::derive_key("orchester gossip topic v0", cluster_id ‖ name)`.

Tests (write first, `gossip::envelope::tests`):

- `a_sealed_message_opens_and_names_its_sender`.
- `a_message_for_another_topic_does_not_open`.
- `a_stale_or_future_message_does_not_open`.
- `topic_ids_differ_between_clusters`.

---

## D2.3

**Every node joins the six topics.**

Steps:

1. `crates/daemon/src/gossip/mod.rs`: `pub(crate) struct Topics { … }` with `pub(crate) async fn join(gossip: &Gossip, cluster_id, key: SecretKey, registry: NodeRegistry) -> anyhow::Result<Self>`, subscribing to every `Topic` with the listed members as bootstrap (`gossip.subscribe(topic.id(cluster_id), member_ids)`), and:
   - `pub(crate) async fn broadcast(&self, topic: Topic, payload: Vec<u8>) -> anyhow::Result<()>` — seals and broadcasts.
   - `pub(crate) fn subscribe(&self, topic: Topic) -> tokio::sync::broadcast::Receiver<(PublicKey, Arc<Vec<u8>>)>` — opened messages from members only (check `Members::is_member(sender)`), own messages excluded, invalid ones dropped with a `debug` log.
   - When new members appear (from `peers::keep_fresh`), call `join_peers` on each topic's sender so a late joiner is connected.
2. Add `Topics` to the `Node` handle; join after the first sync, before the control server starts.

Tests (write first, `gossip::tests`, two in-process nodes with gossip and a shared registry):

- `a_message_from_a_member_reaches_the_other_node` — A broadcasts on `Health`; B's subscriber gets `(a_id, payload)` within 10 s.
- `a_message_from_a_non_member_is_dropped` — a third endpoint, not a member, joins the topic directly (it knows the topic id) and broadcasts a validly sealed message; B never delivers it (wait 3 s).
- `a_message_on_one_topic_is_not_delivered_on_another`.

---

## D2.4

**Announcements on `orchester/ops`.**

iroh-docs syncs live already; announcements make a node that missed a live
update fetch it within seconds instead of at the next reconnect.

Steps:

1. Payload `enum OpsMessage { Announce { hash: [u8; 32] } }` (only grows at the end) in `gossip/messages.rs`.
2. `ClusterState::submit` broadcasts `Announce` after writing. A node that receives an announcement for a hash it does not have starts a sync with the sender (`doc.start_sync(vec![EndpointAddr::new(sender)])`), at most once per hash per minute.

Tests (write first):

- `cluster_state::tests::an_announced_operation_is_fetched_from_the_announcer` — two nodes whose docs are not syncing (no `start_sync` between them); A submits; B, which only gets the announcement, has the operation in its snapshot within 10 s.

---

## S4

**Spike: island gateways as iroh relays.**

Every island (until islands exist: nodes that share a subnet, see Q2) keeps
at least one member that is reachable from outside (§19 keeper, Felix
2026-12-20). That member can be the relay of the cluster, so no third-party
relay (n0) and no extra server is needed.

Questions to answer in `docs/specs/findings/S4.md`:

1. Can a node run `iroh-relay`'s server (feature `server`) inside the daemon process next to its endpoint, on the same or a second port? Which version matches `iroh` 1.0.3?
2. How does an iroh client verify a relay's TLS certificate when the relay has no domain? Options to test: a self-signed certificate whose fingerprint the relay node publishes in its registry report and clients pin (custom `rustls` verifier through the endpoint builder's relay/TLS settings); the relay's iroh node key; plain HTTP plus iroh's own end-to-end encryption (relayed traffic is encrypted end to end anyway, but the relay connection itself must not be hijackable). Say which works with the public API.
3. With a `RelayMap` made only of member relays and `--n0-services false`: do two nodes behind different NATs (Docker networks with masquerading) establish a connection, hole-punch to a direct path when possible, and fall back to relayed traffic when not?
4. What does a relay cost on the gateway (CPU, memory) idle and for 10 MB/s relayed?
5. Can the relay refuse clients that are not cluster members (an access hook on the client's node id)?

Proof: scratch crate `spikes/s4/` and a Docker compose setup with two NATed networks and one public one; paste commands and output.

---

## D2.5

**Gateways relay for the cluster.** (After S4; steps follow its findings.)

Steps:

1. Every node has the relay built in; it switches it on only when it is reachable from outside: its reported addresses include a public one and another member confirmed it can connect to the relay port (or `relay = true` in its `config.toml` forces it). The relay serves cluster members only (access check per S4: the client's node id must be a member). Such a node runs the embedded relay and reports it in a new node report `relay/<id>` (`RelayReport { node_id, url, cert_fingerprint /* per S4 */ }`, author-checked).
2. Every node builds its `RelayMap` from the members' relay reports (all of them; iroh picks the closest) and updates it when they change; the certificate check follows S4.
3. With at least one member relay, `--n0-services` defaults to false; without any, the daemon logs once "No member can relay; nodes behind NAT can only reach members they have a direct path to. Set relay = true on a reachable node or pass --n0-services true." (The flag stays and wins when given.)

Tests (write first; names may be refined by the S4 findings in a supervised pass):

- `relay::tests::the_relay_map_lists_member_relays_only`.
- e2e `crates/e2e/tests/relay.rs` `two_nodes_behind_nat_connect_through_a_member_relay` — compose networks with NAT for node2 and node3, node1 public; node2 and node3 list each other and sync with `--n0-services false`.
