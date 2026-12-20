# D14 — Power management

`orchester.md` §19 (decided in detail). Depends on D3, D9, D8 (triggers),
D11 (DNS trigger), Q10, Q19. Suspend, wake and the power report come first
(D14.1–D14.3); policy and triggers after.

e2e containers cannot suspend: e2e daemons run with fakes when
`ORCHESTER_FAKE_POWER=<dir>` is set (the fake writes `suspended`/`woken`
marker files into `<dir>` and reports what a real machine would).

---

## D14.1

**`PowerControl` and `Waker`, with the magic packet.**

Steps:

1. `crates/types/src/power.rs` (exported): `PowerReport { node_id: [u8; 32], state: PowerState { Awake, Asleep }, since_ms: u64, mac: Option<[u8; 6]>, interface: Option<String>, wol_armed: bool, subnets: Vec<(Ipv4Addr, u8)> }`; traits
   ```rust
   pub trait PowerControl: Send + Sync + 'static {
       fn suspend(&self) -> impl Future<Output = Result<(), PowerError>> + Send;
       fn hibernate(&self) -> impl Future<Output = Result<(), PowerError>> + Send;
       fn can_suspend(&self) -> impl Future<Output = Result<bool, PowerError>> + Send;
       fn hold_delay_inhibitor(&self) -> impl Future<Output = Result<InhibitorGuard, PowerError>> + Send;
       fn sleep_signals(&self) -> impl Future<Output = Result<SleepSignals /* Stream<Item = bool> of PrepareForSleep */, PowerError>> + Send;
   }
   pub trait Waker: Send + Sync + 'static {
       fn wake(&self, target: &PowerReport) -> impl Future<Output = Result<(), PowerError>> + Send;
   }
   ```
2. `crates/daemon/src/power/magic.rs`: `pub(crate) fn magic_packet(mac: [u8; 6]) -> [u8; 102]` (6 × `0xFF`, then the MAC 16 times) and `MagicPacketWaker` sending it as UDP broadcast to port 9 on the interface whose subnet contains one of the target's subnets (`SO_BROADCAST`).
3. `crates/daemon/src/power/logind.rs`: `LogindPower` over `zbus` (`cargo add -p daemon zbus`): `org.freedesktop.login1.Manager.Suspend(false)`, `Hibernate(false)`, `CanSuspend`, `Inhibit("sleep", "orchester", "report power state", "delay")`, signal `PrepareForSleep`.
4. `testkit::FakePower` and `testkit::FakeWaker` recording calls; `daemon::power::fake::MarkerPower` for `ORCHESTER_FAKE_POWER`.

Tests (write first):

- `power::magic::tests::the_packet_is_six_ff_and_sixteen_macs`.
- `power::magic::tests::picks_the_interface_on_the_targets_subnet` (pure helper taking interface list and target subnets).

---

## D14.2

**The power report.**

Steps:

1. Node report `power/<id>` (Q10) with `PowerReport`; MAC and interface from `/sys/class/net/<if>/address` of the interface carrying the default route, `wol_armed` from `ethtool`-free reading of `/sys/class/net/<if>/device/power/wakeup` (`enabled`), subnets from the interface addresses.
2. The daemon holds a delay inhibitor; on `PrepareForSleep(true)` it writes `Asleep` and releases the inhibitor; on `PrepareForSleep(false)` it writes `Awake` and takes a new one. Each suspend/resume is logged with reason and duration.
3. At start, if the cluster config (D14.3) enables power for this node, warn when `wol_armed` is false or `can_suspend` is false.
4. D9 liveness: an `Asleep` node is neither suspect nor dead (`Tracker` gets the power reports) until a wake was sent and it did not report `Awake` within 60 s.

Tests (write first):

- `health::tests::an_asleep_node_is_not_suspect_until_a_wake_fails`.
- `power::tests::prepare_for_sleep_writes_asleep_then_awake` (with `FakePower` signals).

---

## D14.3

**`cluster.rhai` and `orchester cluster apply`.**

Steps:

1. `crates/compose`: `pub fn evaluate_cluster(file: &Path) -> Result<ClusterConfig, Vec<ComposeError>>` — the same sandboxed engine with constructors `node(#{ name | id, power })` and `power(#{ enabled, idle_timeout, mode })` and the static module `PowerMode::{Suspend, Hibernate}`; every top-level `node(..)` value is a section. `types::ClusterConfig { nodes: Vec<NodeSection> }`, `NodeSection { selector: NodeSelector { Name(String), Id(String) }, power: PowerPolicy { enabled: bool /* false */, idle_timeout_secs: u64 /* 1800, from humantime */, mode: PowerMode /* Suspend */ } }`. `wake_hook` is not a field (unknown field error).
2. Append `Operation::ApplyClusterConfig { config: ClusterConfig, seq: u64 }` (right `cluster-config`, cluster-wide scope); `ObjectKey` appends `ClusterConfig`; `Snapshot` appends `cluster_config`.
3. `orchester cluster apply <file>` (signing + `TargetArgs`).
4. `config.toml` gains `[power] wake_hook = "<command>"` (`crates/config`), never read from the cluster file.

Tests (write first):

- `compose` `tests/cluster.rs` `a_cluster_file_defines_power_per_node`, `wake_hook_is_refused_in_the_cluster_file`, `defaults_are_disabled_thirty_minutes_suspend`.
- e2e `crates/e2e/tests/power.rs` `cluster_apply_records_the_config` — after `cluster apply`, a new `orchester cluster show [--via|--local|--iroh]` prints the applied config, one line per node section: `{selector}  power {on|off}  idle {humantime}  {suspend|hibernate}` (append `ControlRequest::ClusterConfig` → `ControlResponse::ClusterConfig { config: Option<types::ClusterConfig> }`). The `POWER` column of `nodes` belongs to D14.5 and shows the power state, not the policy.

---

## D14.4

**Idle nodes suspend; one keeper per island stays awake.**

Steps:

1. Pure `crates/daemon/src/power/policy.rs`: `pub(crate) fn decide(input: &PolicyInput) -> Decision { StayAwake(reason), Suspend }` with `PolicyInput { policy: PowerPolicy, idle_since: Option<Duration>, own_work: bool, inhibitors_or_sessions: bool, holding_containers: bool, island: Vec<(PublicKey, PowerState, Liveness)>, own: PublicKey, has_wake_hook: bool }`. Rules from §19: disabled → awake; the keeper (among the island's awake members, those running a member relay (D2.5) first, then the highest `rendezvous_order(island id, …)`, so the island's reachable server is both keeper and relay, island = members whose reported subnets share one with ours, until islands exist) never sleeps; others only if the keeper is awake and reachable (`Alive`); alone in the island → never unless `has_wake_hook`; anything holding the node (containers per `AwakeWhen`, own work, inhibitors, sessions) → awake.
2. `ContainerSpec::power` (added in D3.1, Q20) decides what holds the node: `None` or `AwakeWhen::Running` → any running replica holds it; `AwakeWhen::Busy { busy_check }` → only while the check command (run in the container through a new appended `HelperRequest::Exec { id, command }`, exit 0 = busy) says busy, or without a check, while the container's CPU is above 5 % or it has open connections on its ports.
3. A task checks every 30 s and suspends through `PowerControl` when `decide` says so for `idle_timeout`.

Tests (write first, `power::policy::tests`):

- `the_keeper_never_suspends`.
- `a_node_alone_in_its_island_needs_a_wake_hook`.
- `a_running_container_holds_the_node_by_default`.
- `a_busy_only_container_lets_an_idle_node_sleep`.
- `nobody_sleeps_while_the_keeper_is_unreachable`.

---

## D14.5

**Waking nodes.**

Steps:

1. Append `ControlRequest::WakeNode { node: [u8; 32] }` / `ControlResponse::WakeSent`; members on the target's subnet send the magic packet (or run `wake_hook` with the target's id and MAC in env vars `ORCHESTER_WAKE_NODE`, `ORCHESTER_WAKE_MAC`); the request is relayed on `Topic::Health` as `HealthMessage::Wake { node }` (appended) so a member on the right subnet acts.
2. Triggers: `orchester node wake <id>`; an owner (D8.4) whose replica can only go to an asleep node (pin, or not enough awake capacity) wakes it and waits; a DNS lookup (D11) of a name whose replicas all sit on asleep nodes wakes one; members send a check wake to a node asleep longer than 24 h, and mark it suspect if it does not report back.
3. `orchester node sleep <id> [--force]`: the admin signs a `SleepClaims { cluster_id, node: [u8; 32], force: bool, expires_at: u64 /* now + 60 s */ }` statement (namespace `orchester-sleep`) as a `Statement<SleepClaims>` (D4.8: root-signed, or endorsed by a delegated key whose token grants `nodes` for all spaces), sends it to one node (`ControlRequest::SleepNode { statement: Vec<u8> }` → `ControlResponse::SleepSent`, appended), which relays it on `Topic::Health` as `HealthMessage::Sleep { statement: Vec<u8> }` (appended). The target verifies the statement (signature, right, cluster id, itself as `node`, `expires_at` not passed by its own clock and at most 5 min ahead) and drops it otherwise, so a member node cannot put another node to sleep on its own. A valid request suspends if `decide` allows it, ignoring containers with `force` but never its own work. Waking needs no statement: an unauthenticated wake costs only power.
4. `orchester nodes` gets the `POWER` column (`awake`, `asleep 2h`, `-`).

Tests (write first):

- `power::tests::a_wake_request_is_sent_by_a_member_on_the_same_subnet`.
- `power::tests::a_node_asleep_for_a_day_gets_a_check_wake`.
- `power::tests::a_sleep_request_without_a_valid_statement_is_ignored` — unsigned, signed by a key without `nodes`, for another node, or expired: the fake records no suspend.
- e2e `crates/e2e/tests/power.rs` `node_sleep_then_wake_with_the_fake` — `ORCHESTER_FAKE_POWER` set in the e2e compose environment; `node sleep node2` → node2's fake writes `suspended` and `nodes` shows `asleep`; `node wake node2` → `woken`, `awake`.
- e2e `an_idle_node_suspends_and_the_keeper_stays_awake` — cluster config with `idle_timeout: "10s"` for all; the island keeper stays awake, the others suspend (fake), and deploying a container pinned to a sleeping node wakes it.
