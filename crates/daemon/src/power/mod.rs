//! Power management (§19, D14): suspend through logind, wake through the
//! magic packet.

pub(crate) mod fake;
pub(crate) mod idle;
pub(crate) mod logind;
pub(crate) mod magic;
pub(crate) mod policy;
pub(crate) mod wake;

use std::sync::Arc;
use types::{
    BoxFuture, InhibitorGuard, PowerControl, PowerError, PowerReport, PowerState, SleepSignals,
    Waker,
};

/// Power control on a machine without logind over D-Bus: every request
/// fails, and the node never suspends.
#[derive(Debug, Clone)]
pub(crate) struct NoPower {
    reason: String,
}

impl NoPower {
    fn error<T: Send + 'static>(&self) -> BoxFuture<'_, Result<T, PowerError>> {
        let error = PowerError::Unavailable(self.reason.clone());
        Box::pin(async move { Err(error) })
    }
}

impl PowerControl for NoPower {
    fn suspend(&self) -> BoxFuture<'_, Result<(), PowerError>> {
        self.error()
    }

    fn hibernate(&self) -> BoxFuture<'_, Result<(), PowerError>> {
        self.error()
    }

    fn can_suspend(&self) -> BoxFuture<'_, Result<bool, PowerError>> {
        self.error()
    }

    fn hold_delay_inhibitor(&self) -> BoxFuture<'_, Result<InhibitorGuard, PowerError>> {
        self.error()
    }

    fn sleep_signals(&self) -> BoxFuture<'_, Result<SleepSignals, PowerError>> {
        self.error()
    }
}

/// The power control and waker this node runs with: the fake when
/// `ORCHESTER_FAKE_POWER` names a directory, else logind, else none.
pub(crate) async fn select(mac: Option<[u8; 6]>) -> (Arc<dyn PowerControl>, Arc<dyn Waker>) {
    let waker: Arc<dyn Waker> = Arc::new(magic::MagicPacketWaker);
    if let Some(dir) = std::env::var_os(fake::ENV).filter(|dir| !dir.is_empty()) {
        tracing::info!(dir = %std::path::Path::new(&dir).display(), "using the fake power control");
        return (Arc::new(fake::MarkerPower::new(dir.into(), mac)), waker);
    }
    match logind::LogindPower::connect().await {
        Ok(power) => (Arc::new(power), waker),
        Err(e) => {
            tracing::info!(error = %e, "logind is not reachable; this node cannot suspend");
            (
                Arc::new(NoPower {
                    reason: e.to_string(),
                }),
                waker,
            )
        }
    }
}

/// Why this node is about to sleep, set by whoever asked logind to suspend
/// (D14.4, D14.5) and logged when the machine goes to sleep.
pub(crate) type SleepReason = Arc<std::sync::Mutex<Option<String>>>;

/// What this machine reports for Wake-on-LAN and the keeper (D14.2), read
/// when it is needed: networks come and go while the daemon runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Host {
    pub(crate) mac: Option<[u8; 6]>,
    pub(crate) interface: Option<String>,
    pub(crate) wol_armed: bool,
    pub(crate) subnets: Vec<(std::net::Ipv4Addr, u8)>,
}

impl Host {
    /// Reads the interface carrying the default route from
    /// `/proc/net/route`, its MAC and whether it wakes the machine from
    /// `/sys/class/net`, and the subnets of every LAN interface.
    pub(crate) fn read() -> Self {
        let interface = default_interface();
        let class = |name: &str, file: &str| {
            std::fs::read_to_string(format!("/sys/class/net/{name}/{file}")).ok()
        };
        let mac = interface
            .as_deref()
            .and_then(|name| class(name, "address"))
            .and_then(|address| parse_mac(&address));
        let wol_armed = interface
            .as_deref()
            .and_then(|name| class(name, "device/power/wakeup"))
            .is_some_and(|wakeup| wakeup.trim() == "enabled");
        let mut subnets: Vec<_> = magic::interfaces()
            .iter()
            .map(magic::Interface::subnet)
            .collect();
        subnets.sort();
        subnets.dedup();
        Self {
            mac,
            interface,
            wol_armed,
            subnets,
        }
    }

    /// This machine's report, in `state` since `since_ms`.
    pub(crate) fn report(
        &self,
        node_id: iroh::PublicKey,
        state: PowerState,
        since_ms: u64,
    ) -> PowerReport {
        PowerReport {
            node_id: *node_id.as_bytes(),
            state,
            since_ms,
            mac: self.mac,
            interface: self.interface.clone(),
            wol_armed: self.wol_armed,
            subnets: self.subnets.clone(),
        }
    }
}

/// The interface that carries the default route.
pub(crate) fn default_interface() -> Option<String> {
    default_route_interface(&std::fs::read_to_string("/proc/net/route").ok()?)
}

/// The interface of the default route in `/proc/net/route`.
fn default_route_interface(table: &str) -> Option<String> {
    table.lines().skip(1).find_map(|line| {
        let mut fields = line.split_whitespace();
        let interface = fields.next()?;
        let destination = fields.next()?;
        let _gateway = fields.next()?;
        let _flags = fields.next()?;
        let mask = fields.nth(3)?;
        (destination == "00000000" && mask == "00000000").then(|| interface.to_owned())
    })
}

/// `aa:bb:cc:dd:ee:ff`, as `/sys/class/net/<if>/address` holds it; the
/// all-zero MAC of a device without one is none.
fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = text.trim().split(':');
    for byte in &mut mac {
        *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    (parts.next().is_none() && mac != [0; 6]).then_some(mac)
}

/// Unix milliseconds now.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// How often the machine's network is compared with what it reported.
const HOST_CHECK: std::time::Duration = std::time::Duration::from_secs(30);

/// How long the machine stays awake after it reported `Asleep`, so the
/// report reaches the other members: logind waits up to 5 s for a delay
/// inhibitor, and the members must not take the silence for a failure.
const REPORT_TRAVELS: std::time::Duration = std::time::Duration::from_secs(2);

/// Reports `Awake`, then follows `PrepareForSleep` until its stream ends:
/// before the machine sleeps it writes `Asleep` and releases the delay
/// inhibitor, after it resumed it writes `Awake` and takes a new one
/// (D14.2). Without an inhibitor (no logind) it logs that once and goes on.
/// While awake it reports again when `host` reads something else, such as
/// another network.
pub(crate) async fn follow_sleep<W, F>(
    power: &dyn PowerControl,
    host: impl Fn() -> Host,
    node_id: iroh::PublicKey,
    reason: &SleepReason,
    mut write: W,
) where
    W: FnMut(PowerReport) -> F,
    F: std::future::Future<Output = ()>,
{
    let signals = power.sleep_signals().await;
    let mut awake_since = now_ms();
    let mut reported = host();
    write(reported.report(node_id, PowerState::Awake, awake_since)).await;
    let mut said_no_inhibitor = false;
    let hold = async |said: &mut bool| match power.hold_delay_inhibitor().await {
        Ok(guard) => Some(guard),
        Err(e) => {
            if !std::mem::replace(said, true) {
                tracing::info!(error = %e, "running without a sleep inhibitor");
            }
            None
        }
    };
    let mut inhibitor = hold(&mut said_no_inhibitor).await;
    let mut signals = match signals {
        Ok(signals) => signals,
        Err(e) => {
            tracing::debug!(error = %e, "cannot follow PrepareForSleep");
            Box::pin(n0_future::stream::pending())
        }
    };
    let mut checks = tokio::time::interval(HOST_CHECK);
    let mut asleep_since: Option<(u64, std::time::Instant)> = None;
    loop {
        let sleeping = tokio::select! {
            signal = n0_future::StreamExt::next(&mut signals) => match signal {
                Some(sleeping) => sleeping,
                None => break,
            },
            _ = checks.tick() => {
                let now = host();
                if asleep_since.is_none() && now != reported {
                    reported = now;
                    write(reported.report(node_id, PowerState::Awake, awake_since)).await;
                }
                continue;
            }
        };
        if sleeping {
            if asleep_since.is_some() {
                continue;
            }
            let why = reason
                .lock()
                .expect("sleep reason lock is not poisoned")
                .take()
                .unwrap_or_else(|| "something else suspended the machine".to_owned());
            tracing::info!(reason = %why, "going to sleep");
            let since = now_ms();
            write(reported.report(node_id, PowerState::Asleep, since)).await;
            asleep_since = Some((since, std::time::Instant::now()));
            inhibitor = None;
        } else {
            let Some((since, at)) = asleep_since.take() else {
                continue;
            };
            let slept =
                std::time::Duration::from_millis(now_ms().saturating_sub(since)).max(at.elapsed());
            tracing::info!(slept = ?slept, "resumed from sleep");
            awake_since = now_ms();
            reported = host();
            write(reported.report(node_id, PowerState::Awake, awake_since)).await;
            if inhibitor.is_none() {
                inhibitor = hold(&mut said_no_inhibitor).await;
            }
        }
    }
    drop(inhibitor);
}

/// Writes this node's power report and keeps it current (D14.2).
pub(crate) async fn run(node: crate::node::Node) {
    let node_id = node.endpoint.id();
    let registry = node.registry.clone();
    follow_sleep(
        &*node.power,
        Host::read,
        node_id,
        &node.sleep_reason,
        |report| {
            let registry = registry.clone();
            node.asleep.store(
                report.state == PowerState::Asleep,
                std::sync::atomic::Ordering::SeqCst,
            );
            async move {
                if let Err(e) = registry.report_power(&report).await {
                    tracing::warn!(error = %e, "could not write this node's power report");
                } else if report.state == PowerState::Asleep {
                    tokio::time::sleep(REPORT_TRAVELS).await;
                }
            }
        },
    )
    .await;
}

/// The power policy of the section that names `node`, by the name it
/// reports or by an id prefix of at least 8 hex characters, as pins match
/// (D8.7); the first such section counts. `None`: the node never sleeps.
pub(crate) fn policy_for(
    config: &types::ClusterConfig,
    node: iroh::PublicKey,
    name: Option<&str>,
) -> Option<types::PowerPolicy> {
    config
        .nodes
        .iter()
        .find(|section| match &section.selector {
            types::NodeSelector::Name(wanted) => name == Some(wanted.as_str()),
            types::NodeSelector::Id(prefix) => {
                state::is_id_prefix(prefix) && node.to_string().starts_with(prefix.as_str())
            }
        })
        .map(|section| section.power)
}

/// This node's power policy in `snapshot`.
pub(crate) async fn own_policy(
    node: &crate::node::Node,
    snapshot: &state::Snapshot,
) -> Option<types::PowerPolicy> {
    let config = &snapshot.cluster_config.as_ref()?.config;
    let own = node.endpoint.id();
    let name = match node.registry.names().await {
        Ok(names) => names.get(&own).cloned(),
        Err(_) => None,
    }
    .or_else(crate::node_registry::hostname);
    policy_for(config, own, name.as_deref())
}

/// At start and whenever the cluster config changes: warns when this
/// node's section enables power but the machine cannot be woken or cannot
/// suspend (§19, D14.3).
pub(crate) async fn warn_unready(node: crate::node::Node) {
    let mut snapshots = node.state.subscribe();
    let mut checked: Option<Option<state::OpHash>> = None;
    loop {
        let snapshot = snapshots.borrow_and_update().clone();
        let version = snapshot
            .cluster_config
            .as_ref()
            .map(|config| config.version);
        if checked != Some(version) {
            checked = Some(version);
            if own_policy(&node, &snapshot)
                .await
                .is_some_and(|policy| policy.enabled)
            {
                let host = Host::read();
                if !host.wol_armed {
                    tracing::warn!(
                        interface = host.interface.as_deref().unwrap_or("-"),
                        "power is enabled for this node, but Wake-on-LAN is not armed: the other nodes cannot wake it (`ethtool -s <interface> wol g`)"
                    );
                }
                match node.power.can_suspend().await {
                    Ok(true) => {}
                    Ok(false) => tracing::warn!(
                        "power is enabled for this node, but logind refuses CanSuspend: it cannot suspend"
                    ),
                    Err(e) => tracing::warn!(
                        error = %e,
                        "power is enabled for this node, but it cannot ask logind whether it may suspend"
                    ),
                }
            }
        }
        if snapshots.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::sync::broadcast;

    /// A power control that logs what it is asked, next to the reports.
    #[derive(Clone)]
    struct FakePower {
        log: Arc<Mutex<Vec<String>>>,
        signals: broadcast::Sender<bool>,
    }

    struct Release(Arc<Mutex<Vec<String>>>);

    impl Drop for Release {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("release".into());
        }
    }

    impl FakePower {
        fn new() -> Self {
            Self {
                log: Arc::default(),
                signals: broadcast::channel(16).0,
            }
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }

        async fn wait_for(&self, entries: usize) {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while self.log().len() < entries {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("only {:?}", self.log()));
        }
    }

    impl PowerControl for FakePower {
        fn suspend(&self) -> BoxFuture<'_, Result<(), PowerError>> {
            self.log.lock().unwrap().push("suspend".into());
            Box::pin(async { Ok(()) })
        }

        fn hibernate(&self) -> BoxFuture<'_, Result<(), PowerError>> {
            Box::pin(async { Ok(()) })
        }

        fn can_suspend(&self) -> BoxFuture<'_, Result<bool, PowerError>> {
            Box::pin(async { Ok(true) })
        }

        fn hold_delay_inhibitor(&self) -> BoxFuture<'_, Result<InhibitorGuard, PowerError>> {
            self.log.lock().unwrap().push("hold".into());
            let release = Release(self.log.clone());
            Box::pin(async move { Ok(InhibitorGuard::new(release)) })
        }

        fn sleep_signals(&self) -> BoxFuture<'_, Result<SleepSignals, PowerError>> {
            let receiver = self.signals.subscribe();
            Box::pin(async move {
                let signals: SleepSignals = Box::pin(n0_future::stream::unfold(
                    receiver,
                    |mut receiver| async move {
                        receiver
                            .recv()
                            .await
                            .ok()
                            .map(|sleeping| (sleeping, receiver))
                    },
                ));
                Ok(signals)
            })
        }
    }

    /// A waker that records whom it woke.
    #[derive(Default)]
    struct FakeWaker(Mutex<Vec<[u8; 32]>>);

    impl Waker for FakeWaker {
        fn wake<'a>(&'a self, target: &'a PowerReport) -> BoxFuture<'a, Result<(), PowerError>> {
            self.0.lock().unwrap().push(target.node_id);
            Box::pin(async { Ok(()) })
        }
    }

    fn report(state: PowerState, since_ms: u64, subnets: &[(&str, u8)]) -> PowerReport {
        PowerReport {
            node_id: *iroh::SecretKey::generate().public().as_bytes(),
            state,
            since_ms,
            mac: Some([2, 0, 0, 0, 0, 1]),
            interface: Some("eth0".into()),
            wol_armed: true,
            subnets: subnets
                .iter()
                .map(|(address, len)| (address.parse().unwrap(), *len))
                .collect(),
        }
    }

    #[tokio::test]
    async fn a_wake_request_is_sent_by_a_member_on_the_same_subnet() {
        let own = vec![("192.168.1.0".parse().unwrap(), 24)];
        let target = report(PowerState::Asleep, 0, &[("192.168.1.0", 24)]);
        let waker = FakeWaker::default();
        assert!(wake::send_wake(&own, &target, &waker, None).await.unwrap());
        assert_eq!(*waker.0.lock().unwrap(), [target.node_id]);

        // A member on another subnet cannot reach it with a broadcast.
        let elsewhere = report(PowerState::Asleep, 0, &[("10.0.0.0", 24)]);
        assert!(
            !wake::send_wake(&own, &elsewhere, &waker, None)
                .await
                .unwrap()
        );
        assert_eq!(waker.0.lock().unwrap().len(), 1);

        // A wake hook runs instead, with the target's id and MAC.
        let hook = format!(
            "test \"$ORCHESTER_WAKE_MAC\" = 02:00:00:00:00:01 && test \"$ORCHESTER_WAKE_NODE\" = {}",
            iroh::PublicKey::from_bytes(&elsewhere.node_id).unwrap()
        );
        assert!(
            wake::send_wake(&own, &elsewhere, &waker, Some(&hook))
                .await
                .unwrap()
        );
        assert!(
            wake::send_wake(&own, &elsewhere, &waker, Some("exit 3"))
                .await
                .is_err()
        );
        assert_eq!(waker.0.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_node_asleep_for_a_day_gets_a_check_wake() {
        let hour = 3600 * 1000;
        let now = 100 * 24 * hour;
        let day_and_hour = report(PowerState::Asleep, now - 25 * hour, &[]);
        let night = report(PowerState::Asleep, now - 23 * hour, &[]);
        let awake = report(PowerState::Awake, now - 48 * hour, &[]);
        let id = |report: &PowerReport| iroh::PublicKey::from_bytes(&report.node_id).unwrap();
        let reports: std::collections::BTreeMap<_, _> = [&day_and_hour, &night, &awake]
            .into_iter()
            .map(|report| (id(report), report.clone()))
            .collect();
        assert_eq!(
            wake::check_wakes(&reports, now, wake::CHECK_WAKE_AFTER),
            [id(&day_and_hour)]
        );
    }

    #[tokio::test]
    async fn a_sleep_request_without_a_valid_statement_is_ignored() {
        use crate::signed::{Endorsed, SleepClaims, Statement, tests::delegated};
        use std::collections::BTreeSet;
        let root = crate::signed::test_root_key();
        let cluster_id =
            crate::cluster_id::ClusterId::founded_by(iroh::SecretKey::generate().public());
        let lan = ("192.168.1.0".parse().unwrap(), 24);
        // Two nodes on one subnet; the other one keeps it awake.
        let (keeper, own) = loop {
            let (a, b) = (
                iroh::SecretKey::generate().public(),
                iroh::SecretKey::generate().public(),
            );
            if crate::scheduler::owner::rendezvous_order(&policy::subnet_key(lan), &[a, b])[0] == a
            {
                break (a, b);
            }
        };
        let now = 2_000_000_000;
        let claims = |node: iroh::PublicKey, expires_at| SleepClaims {
            cluster_id,
            node: *node.as_bytes(),
            force: false,
            expires_at,
        };
        let encode = |statement: &Statement<SleepClaims>| postcard::to_stdvec(statement).unwrap();
        let root_signed = |claims: &SleepClaims| {
            encode(&Statement::Root(crate::signed::Signed::sign(&root, claims)))
        };
        let revoked = BTreeSet::new();
        let check = wake::SleepCheck {
            root: root.public_key(),
            revoked: &revoked,
            cluster_id,
            own,
            now,
        };
        // An idle node that may sleep: the keeper of its subnet is awake.
        let input = || policy::PolicyInput {
            policy: types::PowerPolicy {
                enabled: true,
                ..Default::default()
            },
            idle_since: None,
            own_work: false,
            inhibitors_or_sessions: false,
            holding_containers: false,
            island: vec![(keeper, vec![lan], PowerState::Awake, types::Liveness::Alive)],
            own_subnets: vec![lan],
            own,
            has_wake_hook: false,
        };
        let power = FakePower::new();
        let reason = SleepReason::default();
        let suspends = |power: &FakePower| power.log().iter().filter(|e| *e == "suspend").count();

        let unsigned = b"not a statement".to_vec();
        let (no_right_key, no_right) = delegated(&root, "right(\"deploy\");\nall_spaces(true);");
        let without_nodes = encode(&Statement::Endorsed(Endorsed::sign(
            &no_right_key,
            no_right,
            &claims(own, now + 60),
        )));
        let other_key = crate::signed::test_root_key();
        let by_another_root = encode(&Statement::Root(crate::signed::Signed::sign(
            &other_key,
            &claims(own, now + 60),
        )));
        for (what, statement) in [
            ("unsigned", unsigned),
            ("signed by a key without nodes", without_nodes),
            ("signed by another root key", by_another_root),
            ("for another node", root_signed(&claims(keeper, now + 60))),
            ("expired", root_signed(&claims(own, now - 1))),
            ("too far ahead", root_signed(&claims(own, now + 600))),
        ] {
            let slept = wake::obey_sleep(&statement, &check, Some(input()), &power, &reason).await;
            assert!(!slept, "{what}");
            assert_eq!(suspends(&power), 0, "{what}");
        }

        // A valid one from a key with `nodes` for all spaces does.
        let (nodes_key, nodes_token) = delegated(&root, "right(\"nodes\");\nall_spaces(true);");
        let endorsed = encode(&Statement::Endorsed(Endorsed::sign(
            &nodes_key,
            nodes_token,
            &claims(own, now + 60),
        )));
        assert!(wake::obey_sleep(&endorsed, &check, Some(input()), &power, &reason).await);
        assert_eq!(suspends(&power), 1);
        // Not while a container holds it, unless forced.
        let mut held = input();
        held.holding_containers = true;
        assert!(!wake::obey_sleep(&endorsed, &check, Some(held.clone()), &power, &reason).await);
        let forced = root_signed(&SleepClaims {
            force: true,
            ..claims(own, now + 60)
        });
        assert!(wake::obey_sleep(&forced, &check, Some(held), &power, &reason).await);
        // Never during its own work.
        let mut working = input();
        working.own_work = true;
        assert!(!wake::obey_sleep(&forced, &check, Some(working), &power, &reason).await);
        assert_eq!(suspends(&power), 2);
    }

    #[test]
    fn a_section_names_a_node_by_name_or_id_prefix() {
        use types::{ClusterConfig, NodeSection, NodeSelector, PowerPolicy};
        let node = iroh::SecretKey::generate().public();
        let id = node.to_string();
        let section = |selector, enabled| NodeSection {
            selector,
            power: PowerPolicy {
                enabled,
                ..PowerPolicy::default()
            },
        };
        let config = ClusterConfig {
            nodes: vec![
                section(NodeSelector::Id(id[..7].to_owned()), false),
                section(NodeSelector::Id(id[..8].to_owned()), true),
                section(NodeSelector::Name("nas".into()), false),
            ],
        };
        assert_eq!(
            policy_for(&config, node, None).map(|p| p.enabled),
            Some(true)
        );
        let other = iroh::SecretKey::generate().public();
        assert_eq!(
            policy_for(&config, other, Some("nas")).map(|p| p.enabled),
            Some(false)
        );
        assert_eq!(policy_for(&config, other, Some("router")), None);
    }

    #[test]
    fn reads_the_default_route_and_the_mac() {
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                     eth1\t0000A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n\
                     eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n";
        assert_eq!(default_route_interface(table).as_deref(), Some("eth0"));
        assert_eq!(default_route_interface("Iface\tDestination\n"), None);
        assert_eq!(
            parse_mac("02:42:ac:11:00:02\n"),
            Some([0x02, 0x42, 0xac, 0x11, 0x00, 0x02])
        );
        assert_eq!(parse_mac("00:00:00:00:00:00"), None);
        assert_eq!(parse_mac("02:42:ac"), None);
    }

    #[tokio::test]
    async fn prepare_for_sleep_writes_asleep_then_awake() {
        let power = FakePower::new();
        let host = Host {
            mac: Some([2, 0, 0, 0, 0, 1]),
            interface: Some("eth0".into()),
            wol_armed: true,
            subnets: vec![("192.168.1.0".parse().unwrap(), 24)],
        };
        let node_id = iroh::SecretKey::generate().public();
        let reason = SleepReason::default();
        *reason.lock().unwrap() = Some("idle".into());
        let reports = Arc::new(Mutex::new(Vec::new()));
        let follow = {
            let (power, reports, log) = (power.clone(), reports.clone(), power.log.clone());
            tokio::spawn(async move {
                follow_sleep(
                    &power,
                    || host.clone(),
                    node_id,
                    &reason,
                    |report: PowerReport| {
                        let (reports, log) = (reports.clone(), log.clone());
                        async move {
                            log.lock().unwrap().push(format!("{:?}", report.state));
                            reports.lock().unwrap().push(report);
                        }
                    },
                )
                .await;
            })
        };

        power.wait_for(2).await;
        assert_eq!(power.log(), ["Awake", "hold"]);
        power.signals.send(true).unwrap();
        power.wait_for(4).await;
        power.signals.send(false).unwrap();
        power.wait_for(6).await;
        assert_eq!(
            power.log(),
            ["Awake", "hold", "Asleep", "release", "Awake", "hold"]
        );
        let reports = reports.lock().unwrap().clone();
        assert!(
            reports
                .iter()
                .all(|report| report.node_id == *node_id.as_bytes()
                    && report.mac == Some([2, 0, 0, 0, 0, 1])
                    && report.wol_armed
                    && report.interface.as_deref() == Some("eth0"))
        );
        assert!(reports[1].since_ms >= reports[0].since_ms);
        follow.abort();
    }
}
