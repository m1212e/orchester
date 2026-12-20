# D11 — Service discovery (DNS)

`orchester.md` §14. Depends on D6 (addresses, node `.1`), D2.3, Q16.

After D11, a container finds `db` in its own space, `db.api` in a child
space and `db.api.my-app.internal` fully qualified, and gets NXDOMAIN for
names in spaces it may not reach.

## Shared definitions

- Zone `internal.`. The fully qualified name of replica set `name` in space `a/b` is `name.b.a.internal.` (segments reversed). One A and one AAAA record per running replica with an address (the AAAA address mirrors the A one, D6).
- A container's search list: its space and every ancestor, then `internal` (`api.my-app.internal my-app.internal internal`).

---

## D11.1

**DNS records from the cluster state.**

Steps:

1. Payload on `Topic::Dns` (`gossip/messages.rs`, only grows at the end): `DnsMessage::Records { records: Vec<(ContainerPath, u32 /* replica */, Ipv4Addr)> }` — each node announces the replicas it runs every 10 s and on change. (Records also follow from `status/` reports; gossip makes them fresh within a second.)
2. Pure `crates/daemon/src/dns/zone.rs`: `pub(crate) fn fqdn(container: &ContainerPath) -> String` and `pub(crate) struct Zone` built from announcements, dropping a node's records 30 s after its last announcement or when it is `Dead`; `lookup(&self, name: &str) -> Vec<Ipv4Addr>`.

Tests (write first, `dns::zone::tests`):

- `the_fqdn_reverses_the_space`.
- `stale_records_expire`.

---

## D11.2

**A resolver on every node.**

Steps:

1. `cargo add -p daemon hickory-server hickory-resolver` (versions matching the `hickory-*` already in `Cargo.lock`). Append `HelperRequest::BindPort { address: Ipv4Addr, port: u16, protocol: Protocol }` and `HelperResponse::Socket` — the helper binds the socket and passes the file descriptor over the Unix socket (`SCM_RIGHTS`); allowed only for `53` on the node's `.1` address and for ports named in a placement the daemon holds (D15).
2. `crates/daemon/src/dns/server.rs`: a `hickory-server` request handler on UDP and TCP port 53 of the node address: names under `internal.` answer from the `Zone`, filtered by the asking container (source address → its space via the local `status/` data): a record is returned only if `net::isolation::related(asker_space, record_space)`; otherwise NXDOMAIN. Other names are forwarded to the host's resolvers (`hickory-resolver` from `/etc/resolv.conf`).
3. The reconciler gives each container a `resolv.conf` (`nameserver <node .1>`, `search …`, `options ndots:2`) through `HelperContainerSpec::resolv_conf` (in place since D7.3).

Tests (write first):

- `dns::server::tests::answers_a_name_in_the_same_space_and_hides_a_sibling` — handler with a fixed zone and source map.
- `dns::server::tests::forwards_other_names` — with a fake upstream.
- e2e `crates/e2e/tests/dns.rs`: `a_container_resolves_a_service_in_its_parent_space` — `api` in `my-app/api` resolves `web` (in `my-app`) by `web.my-app.internal` and by `web` via the search list.
- e2e `a_container_cannot_resolve_a_sibling_space` — `api` gets NXDOMAIN for `worker.workers.my-app.internal`.
- e2e `names_follow_a_moved_container` — stop the node running `web`; after it moved (D9.5), `api` resolves the new address.
