# D6 — Container network

`orchester.md` §10 (isolation), §16 (helper), §17 (overlay). Depends on D8,
D7, Q12, Q13, Q14.

**Written for the recommendation in Q12 (b): IP packets over iroh datagrams,
no WireGuard.** If Felix keeps WireGuard, D6.3 is rewritten; the rest stays.

After D6 every container has an overlay address, reaches containers in its
own space, its ancestors and descendants on any node, and nothing else.

## Shared definitions

- **Overlay prefix**: `10.213.0.0/16` (constant `OVERLAY_PREFIX` in `crates/daemon/src/net/mod.rs`; configurable in a later phase).
- **Node subnet**: a /24 inside the prefix, claimed by the node (D6.1). The node's address is `.1`; containers get `.2`–`.254`.
- **Devices** on each node: one TUN device `orch0` (owned by the daemon user, created by the helper) carrying the node address and a route for the overlay prefix; one veth pair per container (`oc<hash>` on the host, `eth0` inside), routed, no bridge. The host side gets a /32 route to the container.

---

## D6.1

**Subnet claims.** (Q13)

Steps:

1. Node report `net/<id>` (Q10): `NetReport { node_id: [u8; 32], subnet: [u8; 3] /* first three octets */, claimed_at_ms: u64 }`, author-checked.
2. Pure `crates/daemon/src/net/subnets.rs`: `pub(crate) fn assign(claims: &[NetReport], members: &[PublicKey]) -> BTreeMap<PublicKey, [u8; 3]>` — members only; on a collision the earlier `claimed_at_ms` wins, ties the lower node id; a loser gets nothing (it must reclaim). `pub(crate) fn next_claim(own: PublicKey, taken: &BTreeSet<[u8; 3]>) -> Option<[u8; 3]>` — probe `10.213.(blake3(node id ‖ i)[0])` for `i = 0..`, skipping `.0` and taken ones; `None` when all 255 are taken.
3. At start, the daemon keeps its last claim if it still wins, else claims `next_claim` and writes `net/<id>`; it re-checks when `net/` entries change and reclaims if it lost (its containers are restarted with new addresses by D6.4).

Tests (write first, `net::subnets::tests`):

- `the_earlier_claim_wins_a_collision`.
- `next_claim_skips_taken_subnets_and_is_stable_per_node`.
- `claims_of_non_members_are_ignored`.

---

## D6.2

**Helper network requests.**

Steps:

1. Append to `HelperRequest`: `CreateTun { address: Ipv4Addr /* node .1 */, prefix_len: u8 /* 16 */ }`, `ContainerNetwork { id: HelperContainerId, address: Ipv4Addr, gateway: Ipv4Addr }`, `DeleteContainerNetwork { id }`; to `HelperResponse`: `Netns { path: PathBuf }`.
2. `crates/helper/src/net.rs` (with `rtnetlink`, or `ip` commands only if rtnetlink cannot do it — rule which; never a shell):
   - `CreateTun`: create (or reuse) TUN `orch0` with `owner = config.uid`, `multi_queue` off, set the address, MTU 1280, up, route the overlay prefix to it, enable `net.ipv4.ip_forward`. Idempotent.
   - `ContainerNetwork`: create netns `/run/netns/orchester-<hash of id>`, a veth pair, move one end in as `eth0` with `address/32`, default route via `gateway` (onlink), host end `oc<first 10 hex of hash>` up with a `/32` route to `address`. Returns the netns path for the OCI spec (D7.3 `netns`).
   - Validation: `address` and `gateway` inside the overlay prefix; interface names only ever built by the helper.

Tests (write first, `helper` crate):

- `net::tests::names_are_derived_from_the_id_and_fit_in_ifnamsiz` — host interface names ≤ 15 bytes, stable per id.
- `net::tests::refuses_addresses_outside_the_overlay`.
- e2e `crates/e2e/tests/network.rs` `helper_creates_the_tun_device_for_the_daemon_user` — after `init`, `ip -br link show orch0` on node1 succeeds and the device is owned by the daemon user (`/sys/class/net/orch0/owner` equals its uid).

---

## D6.3

**Packets travel between nodes over iroh.** (Q12 b)

Steps:

1. `crates/daemon/src/net/forward.rs`:
   - `pub(crate) const ALPN: &[u8] = b"orchester/net/0";` (behind the membership gate).
   - A `PacketDevice` trait (`read`/`write` of whole IPv4 packets); `TunDevice` opens `/dev/net/tun` attaching to `orch0` (crate `tun-rs`), a channel-backed fake for tests.
   - Pure `pub(crate) fn route(dst: Ipv4Addr, subnets: &BTreeMap<PublicKey, [u8; 3]>, own: PublicKey) -> Route` (`Local`, `Node(PublicKey)`, `Drop`).
   - Sending: packets from the device are routed; for `Node(peer)` they go as one QUIC datagram on a cached connection to `peer` on `ALPN` (`Connection::send_datagram`; packets larger than `max_datagram_size()` are dropped and counted — the TUN MTU of 1280 keeps that rare).
   - Receiving: datagrams from a peer are written to the device only if the packet's source address is inside that peer's subnet (no spoofing) and its destination inside ours.
2. Started in `run_until` after the helper created `orch0` (`HelperRequest::CreateTun`); without a reachable helper the node logs one warning and runs without a network.

Tests (write first):

- `net::forward::tests::routes_by_subnet_and_drops_unknown_destinations`.
- `net::forward::tests::a_packet_crosses_two_nodes` — two in-process nodes with fake devices and a shared subnet map; a packet written into A's device for an address in B's subnet comes out of B's device unchanged.
- `net::forward::tests::a_spoofed_source_is_dropped`.

---

## D6.4

**Containers get addresses.**

Steps:

1. The reconciler (D8.5), before creating a replica, picks a free address in the node's subnet (lowest free from `.2`, stable per `(container, replica)` while it runs), asks the helper for `ContainerNetwork`, and passes the netns path in `RunSpec::netns`. On stop it sends `DeleteContainerNetwork`.
2. `ContainerReport::address` carries the address.
3. `orchester ps` gains an `ADDRESS` column.

Tests (write first):

- `reconciler::tests::addresses_are_unique_and_reused_after_stop`.
- e2e `crates/e2e/tests/network.rs` `containers_on_two_nodes_reach_each_other` — deploy `web` with 2 replicas on 2 nodes (test image runs `httpd`); from replica 0's node, `nsenter --net=<netns> busybox wget -qO- http://<replica 1 address>:8080/` succeeds (find the netns with `ip netns list`; helper in `crates/e2e/src/lib.rs`).

---

## D6.5

**Space isolation.** (§10)

Steps:

1. Pure `crates/daemon/src/net/isolation.rs`: `pub(crate) fn allowed_sources(local: &[(Ipv4Addr, SpacePath)], all: &[(Ipv4Addr, SpacePath)]) -> BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>` — for each local container address, every address (any node) whose space is the same, an ancestor or a descendant. `pub(crate) fn related(a: &SpacePath, b: &SpacePath) -> bool`.
2. Append `HelperRequest::ApplyFirewall { allowed: BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>> }`; the helper replaces the `inet orchester` nftables table (crate `nftables`) atomically: in the `forward` chain, accept established/related, accept `ip saddr @allowed_<dst> ip daddr <dst>` per local container, drop anything else to an overlay address. Node `.1` (DNS, D11) is reachable from local containers.
3. The daemon recomputes and applies on every change of `status/` reports (addresses of all containers come from there).

Tests (write first):

- `net::isolation::tests::parents_children_and_the_same_space_are_related_siblings_are_not` — `my-app` ↔ `my-app/api` yes; `my-app/api` ↔ `my-app/workers` no; `my-app/workers` ↔ `my-app/workers/heavy` yes; `my-app/api` ↔ `my-app/workers/heavy` no.
- `net::isolation::tests::allowed_sources_cover_other_nodes`.
- e2e `crates/e2e/tests/network.rs` `a_container_reaches_its_parent_space_but_not_its_sibling` — deploy `my-app` with `web` in `my-app`, `api` in `my-app/api`, `worker` in `my-app/workers`; `api` reaches `web`, `web` reaches `api`, `api` cannot reach `worker` (wget times out).
