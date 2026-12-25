//! Waking nodes and putting them to sleep on request (§19, D14.5).

use iroh::PublicKey;
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use types::{PowerError, PowerReport, PowerState, Waker};

use super::Host;
use crate::cluster_id::ClusterId;
use crate::gossip::Topic;
use crate::gossip::messages::HealthMessage;
use crate::node::Node;
use crate::signed::{SleepClaims, Statement};

/// How long a node may be asleep before the members send a check wake.
pub(crate) const CHECK_WAKE_AFTER: Duration = Duration::from_secs(24 * 3600);
/// How often a node sends a wake for one target at most.
const WAKE_AGAIN_AFTER: Duration = Duration::from_secs(30);
/// How far ahead a sleep request may expire.
const MAX_AHEAD_SECS: u64 = 5 * 60;
/// How long a wake hook may run.
const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

/// When this node last sent a wake to each node, so the triggers do not
/// send one every second.
#[derive(Debug, Clone, Default)]
pub(crate) struct Wakes(Arc<Mutex<BTreeMap<PublicKey, Instant>>>);

impl Wakes {
    /// Whether a wake for `node` may go out now; notes it if so.
    fn take(&self, node: PublicKey, now: Instant) -> bool {
        let mut sent = self.0.lock().expect("wakes lock is not poisoned");
        match sent.get(&node) {
            Some(at) if now.saturating_duration_since(*at) < WAKE_AGAIN_AFTER => false,
            _ => {
                sent.insert(node, now);
                true
            }
        }
    }
}

/// Whether `outer` contains `inner` (both as network address and prefix
/// length).
fn contains(outer: (Ipv4Addr, u8), inner: (Ipv4Addr, u8)) -> bool {
    inner.1 >= outer.1 && super::magic::network(inner.0, outer.1) == outer.0
}

/// Whether one of `own` subnets contains one of the target's.
pub(crate) fn on_same_subnet(own: &[(Ipv4Addr, u8)], target: &PowerReport) -> bool {
    own.iter()
        .any(|own| target.subnets.iter().any(|theirs| contains(*own, *theirs)))
}

/// The MAC as `aa:bb:cc:dd:ee:ff`.
fn mac_text(mac: [u8; 6]) -> String {
    mac.map(|byte| format!("{byte:02x}")).join(":")
}

/// What this member does about a wake for `target`: with a wake hook it
/// runs the hook (`ORCHESTER_WAKE_NODE`, `ORCHESTER_WAKE_MAC`); without, it
/// sends the magic packet if it shares a subnet with the target. Returns
/// whether it sent anything.
pub(crate) async fn send_wake(
    own_subnets: &[(Ipv4Addr, u8)],
    target: &PowerReport,
    waker: &dyn Waker,
    hook: Option<&str>,
) -> Result<bool, PowerError> {
    if let Some(hook) = hook {
        let node = PublicKey::from_bytes(&target.node_id)
            .map_or_else(|_| "?".to_owned(), |id| id.to_string());
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", hook])
            .env("ORCHESTER_WAKE_NODE", node)
            .env(
                "ORCHESTER_WAKE_MAC",
                target.mac.map(mac_text).unwrap_or_default(),
            )
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let status = tokio::time::timeout(HOOK_TIMEOUT, command.status())
            .await
            .map_err(|_| PowerError::Other("the wake hook ran longer than 30 s".into()))?
            .map_err(|e| PowerError::Other(format!("cannot run the wake hook: {e}")))?;
        if !status.success() {
            return Err(PowerError::Other(format!(
                "the wake hook failed with {status}"
            )));
        }
        return Ok(true);
    }
    if !on_same_subnet(own_subnets, target) {
        return Ok(false);
    }
    waker.wake(target).await?;
    Ok(true)
}

/// The asleep members that need a check wake: asleep longer than `limit`
/// (§19, review L5).
pub(crate) fn check_wakes(
    reports: &BTreeMap<PublicKey, PowerReport>,
    now_ms: u64,
    limit: Duration,
) -> Vec<PublicKey> {
    reports
        .iter()
        .filter(|(_, report)| {
            report.state == PowerState::Asleep
                && now_ms.saturating_sub(report.since_ms) > limit.as_millis() as u64
        })
        .map(|(id, _)| *id)
        .collect()
}

/// The claims of a sleep request for this node, if it is one: a
/// `Statement<SleepClaims>` signed by `root` or endorsed by a key with the
/// `nodes` right whose token none of `revoked` names, for `cluster_id` and
/// `own`, not expired at `now` (seconds) and expiring at most 5 min ahead.
pub(crate) fn verify_sleep(
    statement: &[u8],
    root: &ssh_key::PublicKey,
    revoked: &BTreeSet<Vec<u8>>,
    cluster_id: ClusterId,
    own: PublicKey,
    now: u64,
) -> anyhow::Result<SleepClaims> {
    let statement: Statement<SleepClaims> =
        postcard::from_bytes(statement).map_err(|_| anyhow::anyhow!("not a sleep request"))?;
    let claims = statement.verify(std::slice::from_ref(root), "nodes", revoked)?;
    anyhow::ensure!(claims.cluster_id == cluster_id, "it is for another cluster");
    anyhow::ensure!(claims.node == *own.as_bytes(), "it is for another node");
    ensure_current(claims.expires_at, now)?;
    Ok(claims)
}

/// Fails for a request to a node that expired, or that would stay valid for
/// more than 5 minutes.
pub(crate) fn ensure_current(expires_at: u64, now: u64) -> anyhow::Result<()> {
    anyhow::ensure!(expires_at >= now, "it expired");
    anyhow::ensure!(
        expires_at <= now + MAX_AHEAD_SECS,
        "it expires more than 5 minutes ahead"
    );
    Ok(())
}

fn now_secs() -> u64 {
    super::now_ms() / 1000
}

/// Wakes `target` (D14.5): notes the wake in the tracker, asks the members
/// on `Topic::Health`, and sends the magic packet (or runs the hook)
/// itself when it can. At most once per 30 s per target.
pub(crate) async fn wake(node: &Node, target: PublicKey, reason: &str) {
    if target == node.endpoint.id() || !node.wakes.take(target, Instant::now()) {
        return;
    }
    tracing::info!(node = %target, %reason, "waking a node");
    node.health
        .lock()
        .expect("tracker lock is not poisoned")
        .wake_sent(target, Instant::now());
    let message = HealthMessage::Wake {
        node: *target.as_bytes(),
    };
    if let Err(e) = node
        .topics
        .broadcast(Topic::Health, message.to_bytes())
        .await
    {
        tracing::debug!(error = %e, "could not pass the wake on");
    }
    act_on_wake(node, target).await;
}

/// Sends the magic packet (or runs the hook) for `target` if this node can.
async fn act_on_wake(node: &Node, target: PublicKey) {
    let report = match node.registry.power_reports().await {
        Ok(mut reports) => reports.remove(&target),
        Err(_) => None,
    };
    let Some(report) = report else {
        tracing::debug!(node = %target, "no power report to wake the node by");
        return;
    };
    match send_wake(
        &Host::read().subnets,
        &report,
        &*node.waker,
        node.wake_hook.as_deref(),
    )
    .await
    {
        Ok(true) => tracing::info!(node = %target, "sent a wake"),
        Ok(false) => {}
        Err(e) => tracing::warn!(node = %target, error = %e, "could not wake the node"),
    }
}

/// Passes a sleep request on to the members and acts on it if it names
/// this node.
pub(crate) async fn request_sleep(node: &Node, cluster_id: ClusterId, statement: Vec<u8>) {
    let message = HealthMessage::Sleep {
        statement: statement.clone(),
    };
    if let Err(e) = node
        .topics
        .broadcast(Topic::Health, message.to_bytes())
        .await
    {
        tracing::debug!(error = %e, "could not pass the sleep request on");
    }
    // Gathering what `decide` needs may run busy checks: not while the
    // admin waits.
    let node = node.clone();
    tokio::spawn(async move { on_sleep_request(&node, cluster_id, &statement).await });
}

/// What a sleep request is checked against (D4.8, new action).
pub(crate) struct SleepCheck<'a> {
    pub(crate) root: &'a ssh_key::PublicKey,
    pub(crate) revoked: &'a BTreeSet<Vec<u8>>,
    pub(crate) cluster_id: ClusterId,
    pub(crate) own: PublicKey,
    /// Seconds since the Unix epoch, by this node's clock.
    pub(crate) now: u64,
}

/// Obeys a sleep request: drops it unless [`verify_sleep`] accepts it,
/// then sleeps if `decide` allows it with `input` (`None`: no power
/// policy) — ignoring containers with `force`, never its own work —
/// without waiting for the idle timeout. Returns whether it asked to sleep.
pub(crate) async fn obey_sleep(
    statement: &[u8],
    check: &SleepCheck<'_>,
    input: Option<super::policy::PolicyInput>,
    power: &dyn types::PowerControl,
    reason: &super::SleepReason,
) -> bool {
    let claims = match verify_sleep(
        statement,
        check.root,
        check.revoked,
        check.cluster_id,
        check.own,
        check.now,
    ) {
        Ok(claims) => claims,
        Err(e) => {
            tracing::debug!(error = %e, "ignoring a sleep request");
            return false;
        }
    };
    tracing::info!(force = claims.force, "an admin asks this node to sleep");
    let Some(mut input) = input else {
        tracing::info!("not sleeping: power management is off for this node");
        return false;
    };
    input.idle_since = Some(Duration::MAX);
    if claims.force {
        input.holding_containers = false;
    }
    super::idle::act(power, reason, &input, "an admin asked it to").await
}

async fn on_sleep_request(node: &Node, cluster_id: ClusterId, statement: &[u8]) {
    let snapshot = node.state.snapshot();
    let root = node.registry.root_key();
    let check = SleepCheck {
        root: &root,
        revoked: &snapshot.revoked_ids,
        cluster_id,
        own: node.endpoint.id(),
        now: now_secs(),
    };
    // Only a request for this node is worth gathering the input for.
    if verify_sleep(
        statement,
        check.root,
        check.revoked,
        cluster_id,
        check.own,
        check.now,
    )
    .is_err()
    {
        return;
    }
    let input = super::idle::gather(node, &Host::read(), &snapshot).await;
    obey_sleep(statement, &check, input, &*node.power, &node.sleep_reason).await;
}

/// Follows wakes and sleep requests on `Topic::Health`, and sends a check
/// wake to members asleep longer than a day.
pub(crate) async fn run(node: Node, cluster_id: ClusterId) {
    let mut received = node.topics.subscribe(Topic::Health);
    let mut checks = tokio::time::interval(Duration::from_secs(60));
    loop {
        tokio::select! {
            _ = checks.tick() => {
                if let Ok(reports) = node.registry.power_reports().await {
                    for target in check_wakes(&reports, super::now_ms(), CHECK_WAKE_AFTER) {
                        // One whose check wake failed is suspect already.
                        let failed = node
                            .health
                            .lock()
                            .expect("tracker lock is not poisoned")
                            .liveness(target)
                            != types::Liveness::Alive;
                        if !failed {
                            wake(&node, target, "asleep for more than a day").await;
                        }
                    }
                }
            }
            message = received.recv() => match message {
                Ok((sender, payload)) => match HealthMessage::from_bytes(&payload) {
                    Ok(HealthMessage::Wake { node: target }) => {
                        let Ok(target) = PublicKey::from_bytes(&target) else { continue };
                        tracing::debug!(%sender, node = %target, "a member asks to wake a node");
                        node.health
                            .lock()
                            .expect("tracker lock is not poisoned")
                            .wake_sent(target, Instant::now());
                        if target != node.endpoint.id() && node.wakes.take(target, Instant::now()) {
                            act_on_wake(&node, target).await;
                        }
                    }
                    Ok(HealthMessage::Sleep { statement }) => {
                        on_sleep_request(&node, cluster_id, &statement).await;
                    }
                    Ok(HealthMessage::Reset { statement }) => crate::reset::note(&node, &statement),
                    Ok(HealthMessage::Heartbeat { .. }) | Err(_) => {}
                },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return,
            },
        }
    }
}
