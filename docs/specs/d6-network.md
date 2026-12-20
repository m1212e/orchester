# D6 — Container network

`orchester.md` §10 (isolation), §16 (helper), §17 (overlay). Depends on D8,
D7, Q12, Q13, Q14.

**Two paths between nodes (Q12, answered: maximum throughput by default,
maximum compatibility as fallback).** Between two nodes that reach each
other directly over UDP, packets go through **kernel WireGuard** (`orchwg0`,
managed by the helper). For every pair where the WireGuard handshake does
not complete (NAT, firewall), packets go as **QUIC datagrams over iroh**
through the TUN device `orch0`. The choice is per peer and is re-checked
continuously. The kernel module is a node prerequisite (§4: Linux ≥ 5.6),
so `boringtun` is not used and the `--wg-backend` flag goes away.

After D6 every container has an overlay address, reaches containers in its
own space, its ancestors and descendants on any node, and nothing else.

## Shared definitions

- **Overlay prefix**: `10.213.0.0/16` (constant `OVERLAY_PREFIX` in `crates/daemon/src/net/mod.rs`; configurable in a later phase).
- **Node subnet**: a /24 inside the prefix, claimed by the node (D6.1). The node's address is `.1`; containers get `.2`–`.254`.
- **IPv6, dual stack** (Felix, 2026-12-20: "mach ipv6 trotzdem jetzt"): the cluster's ULA /48 is `fd` followed by the first 40 bits of `blake3::derive_key("orchester overlay v6", cluster_id)`. A node's /64 uses its IPv4 claim as subnet id (`<ula48>:00<third octet as hex>::/64`), and every address mirrors its IPv4 one (`…::<last octet>`), so IPv6 needs no allocation of its own and both stacks always agree. Every route, WireGuard `allowed-ips` entry, firewall rule and DNS answer exists for both families (D6.9).
- **Devices** on each node: one WireGuard interface `orchwg0` (kernel, created and configured by the helper, UDP port 51820, configurable later); one TUN device `orch0` (owned by the daemon user, created by the helper) carrying the node address; one veth pair per container (`oc<hash>` on the host, `eth0` inside), routed, no bridge. The host side gets a /32 route to the container.
- **Routes**: per peer subnet, `10.213.x.0/24` goes either `dev orchwg0` (direct path) or `dev orch0` (iroh path). The helper sets them on the daemon's request; the default for a new peer is the iroh path until WireGuard has proven itself (no packet loss while switching on).
- **WireGuard keys**: each node generates an X25519 key pair on first start, kept in `redb` (new `StoredValue` `wg_key` in `crates/db`), and publishes the public key and port in its `net/<id>` report. The private key goes to the helper only in `ConfigureWireGuard`; the helper keeps no copy on disk.

---

## D6.1

**Subnet claims.** (Q13)

Steps:

1. Node report `net/<id>` (Q10): `NetReport { node_id: [u8; 32], subnet: [u8; 3] /* first three octets */, claimed_at_ms: u64, wg_public: [u8; 32], wg_port: u16 }`, author-checked.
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

**The iroh path: packets as QUIC datagrams.** (Q12, the fallback path)

Steps:

1. `crates/daemon/src/net/forward.rs`:
   - `pub(crate) const ALPN: &[u8] = b"orchester/net/0";` (behind the membership gate).
   - A `PacketDevice` trait (`read`/`write` of whole IPv4 packets); `TunDevice` opens `/dev/net/tun` attaching to `orch0` (crate `tun-rs`), a channel-backed fake for tests.
   - Pure `pub(crate) fn route(dst: Ipv4Addr, subnets: &BTreeMap<PublicKey, [u8; 3]>, own: PublicKey) -> Route` (`Local`, `Node(PublicKey)`, `Drop`).
   - Sending: packets arriving on `orch0` (the kernel only routes a peer's subnet there while it uses the iroh path) are routed; for `Node(peer)` they go as one QUIC datagram on a cached connection to `peer` on `ALPN` (`Connection::send_datagram`; packets larger than `max_datagram_size()` are dropped and counted — the TUN MTU of 1280 keeps that rare).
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

---

## D6.6

**The direct path: kernel WireGuard.** (Q12, the default path)

Steps:

1. Append to `HelperRequest`: `ConfigureWireGuard { private_key: [u8; 32], port: u16, address: Ipv4Addr, peers: Vec<WgPeer> }` with `WgPeer { public_key: [u8; 32], endpoints: Vec<SocketAddr>, subnet: [u8; 3] }`, `WireGuardStatus` → `HelperResponse::WireGuardStatus { peers: Vec<(/* public key */ [u8; 32], /* last handshake, s since epoch */ Option<u64>, /* rx, tx bytes */ u64, u64)> }`, and `SetPeerRoute { subnet: [u8; 3], path: PeerPath { WireGuard, Iroh } }`.
2. `crates/helper/src/wireguard.rs`: create or reuse `orchwg0` over netlink (crate `wireguard-control` or `defguard_wireguard_rs` with the kernel backend only; rule which), set key, port, address, `allowed-ips` = the peer's /24 and `persistent-keepalive` 25 s, up. Endpoints: the peer's first reported address with `port`; the daemon rotates through its other addresses on failure. Idempotent; peers not in the list are removed (a removed node loses its tunnel at the next configuration).
3. `SetPeerRoute` replaces the route of that /24 to `orchwg0` or `orch0`.
4. The daemon (`crates/daemon/src/net/wireguard.rs`) sends `ConfigureWireGuard` at start and when `net/` or `nodes/` reports of members change.

Tests (write first, `helper` crate):

- `wireguard::tests::peers_get_their_subnet_as_allowed_ips_and_keepalive` (the pure function that builds the device configuration).
- `wireguard::tests::refuses_a_subnet_outside_the_overlay`.
- e2e `crates/e2e/tests/network.rs` `two_nodes_on_one_network_use_wireguard` — 2 nodes, a container on each; traffic between them works and `wg show orchwg0 latest-handshakes` on node1 shows a recent handshake with node2, and the route to node2's /24 is `dev orchwg0`.

---

## D6.7

**Choosing the path per peer.**

Steps:

1. Pure `crates/daemon/src/net/path.rs`: `pub(crate) fn choose(previous: PeerPath, last_handshake: Option<u64>, configured_at: u64, now: u64) -> PeerPath`. Switch to `WireGuard` when a handshake is younger than 30 s; back to `Iroh` when the last handshake is older than 180 s (WireGuard renews every 120 s while traffic flows; keepalive keeps it fresh); a peer configured less than 10 s ago stays where it is.
2. Every 5 s the daemon asks `WireGuardStatus`, runs `choose` per peer and sends `SetPeerRoute` for each change. Both paths stay up, so switching loses at most the packets in flight. Log every switch with the peer and the reason.
3. **Relay warning.** For each peer on the iroh path, the forwarder counts bytes sent and received and asks iroh whether the connection currently goes through a relay (the connection's selected path / remote info). Pure `pub(crate) fn relay_warning(samples: &[(u64 /* s */, u64 /* bytes */, bool /* relayed */)], now: u64) -> Option<String>`: warn when relayed traffic to one peer averages more than 1 MB/s over the last 60 s, or exceeds 1 GB within 24 h. The daemon logs the warning at `warn` (at most once per peer per 10 min) with the peer and a hint ("open UDP 51820 between these nodes, or run your own relay"), and `nodes` marks the pair `iroh (relay)` with a trailing `!` while the warning holds.
4. `orchester nodes` shows the path in a `NET` column (`wireguard`, `iroh`, `iroh (relay)`, `-`), via the node status (D9.3's `NodeStatusEntry` gains nothing; add `ControlRequest::NetPaths` → `ControlResponse::NetPaths { paths: Vec<([u8; 32], PeerPath)> }`, appended).

Tests (write first):

- `net::path::tests::a_fresh_handshake_switches_to_wireguard`.
- `net::path::tests::a_stale_handshake_falls_back_to_iroh`.
- `net::path::tests::a_new_peer_waits_before_switching`.
- `net::path::tests::heavy_relayed_traffic_warns_and_direct_traffic_does_not`.
- e2e `crates/e2e/tests/network.rs` `blocked_udp_falls_back_to_iroh` — 2 nodes; drop UDP port 51820 between them (`iptables -A INPUT -p udp --dport 51820 -j DROP` on node2, helper `Cluster::exec`); containers on both still reach each other, and `nodes` shows `iroh` for the pair; after removing the rule, the pair moves to `wireguard`.

---

## D6.8

**Overlay packets through a member when two nodes have no path at all.**

If the iroh connection between A and B fails (no direct path and no relay
reaches both), A forwards overlay packets for B's subnet to a member that
reaches both (an island gateway, D2.5), which passes them on. This is the
last fallback; D6.7's relay warning covers it too.

Steps:

1. Pure `net::forward::next_hop(dst_node, reachable: &BTreeMap<PublicKey, BTreeSet<PublicKey>>, own) -> Option<PublicKey>`: B itself if reachable, else the member with the highest rendezvous hash among those that report reaching B. Nodes gossip their reachable set on `Topic::Topology` as `TopologyMessage::Reachable { peers: Vec<[u8; 32]> }` (appended) every 10 s.
2. IPv6 packets (D6.9) are forwarded exactly like IPv4 ones, with the /64 counterparts of the subnets. A forwarding node accepts packets whose destination is another member's subnet and whose source is the sending peer's subnet, and sends them on; it never forwards a packet back to where it came from (no loops), and a packet is forwarded at most once (a 1-byte hop marker in front of the datagram payload).

Tests (write first):

- `net::forward::tests::next_hop_prefers_the_destination_then_a_shared_member`.
- `net::forward::tests::a_forwarded_packet_is_not_forwarded_again`.

---

## D6.9

**IPv6 alongside IPv4.**

Steps:

1. Pure `net::v6::{cluster_prefix(cluster_id) -> Ipv6Addr, node_subnet(prefix, v4_subnet) -> Ipv6Net, mirror(prefix, v4_addr) -> Ipv6Addr}` in `crates/daemon/src/net/v6.rs`.
2. Helper: D6.2 and D6.6 ship first (`depends_on`), so their request variants stay as they are. Append, in this order, `HelperRequest::CreateTunDual`, `ContainerNetworkDual`, `ConfigureWireGuardDual` and `SetPeerRouteDual`: each carries the same fields as its IPv4 variant plus the IPv6 counterpart (`Ipv6Net` subnet or `Ipv6Addr` address, named `subnet_v6` / `address_v6`). The daemon sends only the `Dual` variants from now on; the helper keeps serving the old ones (a helper may be newer than its daemon during an upgrade). Containers get `eth0` with both addresses and both default routes; `net.ipv6.conf.all.forwarding = 1`.
3. The iroh path forwards IPv6 packets the same way (source check against the peer's /64).
4. `net::isolation` produces IPv6 sets too; the helper's nftables table is `inet`, so one ruleset covers both.
5. `ContainerReport` already has `address: Option<Ipv4Addr>`; the IPv6 address is derived with `mirror`, so no report change. `ps` shows the IPv4 address in `ADDRESS`; with the new flag `--wide` it shows both, separated by a space.

Tests (write first):

- `net::v6::tests::the_prefix_is_a_ula_and_stable_per_cluster`.
- `net::v6::tests::addresses_mirror_their_ipv4_counterpart`.
- `net::forward::tests::an_ipv6_packet_crosses_two_nodes`.
- `net::isolation::tests::ipv6_rules_match_the_ipv4_ones`.
- e2e `crates/e2e/tests/network.rs` `containers_reach_each_other_over_ipv6` — like `containers_on_two_nodes_reach_each_other`, with the IPv6 address.
