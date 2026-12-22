//! The task that suspends an idle node (§19, D14.4): every 30 s it gathers
//! a [`PolicyInput`] and suspends when [`decide`] says so.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use types::{ContainerStatus, PowerMode, PowerState};

use super::Host;
use super::policy::{Decision, IslandMember, PolicyInput, ReplicaPower, decide, holds};
use crate::node::Node;

/// How often the node looks at whether it may sleep.
const CHECK_EVERY: Duration = Duration::from_secs(30);

/// The node's own work in progress (image pulls, an upgrade): while any
/// runs, the node stays awake.
#[derive(Debug, Clone, Default)]
pub(crate) struct OwnWork(Arc<AtomicUsize>);

/// Ends a piece of own work when dropped.
pub(crate) struct WorkGuard(Arc<AtomicUsize>);

impl OwnWork {
    pub(crate) fn begin(&self) -> WorkGuard {
        self.0.fetch_add(1, Ordering::SeqCst);
        WorkGuard(self.0.clone())
    }

    pub(crate) fn busy(&self) -> bool {
        self.0.load(Ordering::SeqCst) > 0
    }
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What [`decide`] needs, as this node sees it now, with `idle_since`
/// unset; `None` when the node has no power policy or is asleep already
/// (the fake keeps running while "asleep").
pub(crate) async fn gather(
    node: &Node,
    host: &Host,
    snapshot: &state::Snapshot,
) -> Option<PolicyInput> {
    let own = node.endpoint.id();
    let policy = super::own_policy(node, snapshot).await?;
    let reports = match node.registry.power_reports().await {
        Ok(reports) => reports,
        Err(e) => {
            tracing::debug!(error = %e, "could not read the power reports");
            return None;
        }
    };
    if reports
        .get(&own)
        .is_some_and(|report| report.state == PowerState::Asleep)
    {
        return None;
    }
    let (holding_containers, own_work, inhibitors_or_sessions) =
        tokio::join!(holding_containers(node, snapshot), own_work(node), async {
            node.power.held_by_others().await.unwrap_or(false)
        },);
    let island = {
        let tracker = node.health.lock().expect("tracker lock is not poisoned");
        reports
            .iter()
            .filter(|(id, report)| {
                **id != own && report.subnets.iter().any(|s| host.subnets.contains(s))
            })
            .map(|(id, report)| {
                let liveness = tracker.liveness(*id);
                (*id, report.subnets.clone(), report.state, liveness)
            })
            .collect::<Vec<IslandMember>>()
    };
    Some(PolicyInput {
        policy,
        idle_since: None,
        own_work,
        inhibitors_or_sessions,
        holding_containers,
        island,
        own_subnets: host.subnets.clone(),
        own,
        has_wake_hook: node.wake_hook.is_some(),
    })
}

/// Suspends (or hibernates, per the policy) if [`decide`] allows it, with
/// `why` as the reason in the log; returns whether it asked to sleep.
pub(crate) async fn act(
    power: &dyn types::PowerControl,
    sleep_reason: &super::SleepReason,
    input: &PolicyInput,
    why: &str,
) -> bool {
    match decide(input) {
        Decision::StayAwake(reason) => {
            tracing::info!(%reason, "staying awake");
            false
        }
        Decision::Suspend => {
            *sleep_reason
                .lock()
                .expect("sleep reason lock is not poisoned") = Some(why.to_owned());
            let slept = match input.policy.mode {
                PowerMode::Suspend => power.suspend().await,
                PowerMode::Hibernate => power.hibernate().await,
            };
            if let Err(e) = slept {
                tracing::warn!(error = %e, "could not put this node to sleep");
                sleep_reason
                    .lock()
                    .expect("sleep reason lock is not poisoned")
                    .take();
                return false;
            }
            true
        }
    }
}

/// Checks every 30 s and suspends (or hibernates) once [`decide`] allows
/// it.
pub(crate) async fn run(node: Node, host: Host) {
    let mut idle_from: Option<Instant> = None;
    let mut last_reason = String::new();
    let mut tick = tokio::time::interval(CHECK_EVERY);
    loop {
        tick.tick().await;
        let snapshot = node.state.snapshot();
        let Some(mut input) = gather(&node, &host, &snapshot).await else {
            idle_from = None;
            continue;
        };
        let now = Instant::now();
        if input.own_work || input.inhibitors_or_sessions || input.holding_containers {
            idle_from = None;
        } else {
            idle_from.get_or_insert(now);
        }
        input.idle_since = idle_from.map(|from| now.saturating_duration_since(from));
        if let Decision::StayAwake(reason) = decide(&input) {
            if reason != last_reason {
                tracing::info!(%reason, "staying awake");
                last_reason = reason;
            }
            continue;
        }
        let idle = input.idle_since.unwrap_or_default();
        let why = format!("idle for {}", humanize(idle));
        if act(&*node.power, &node.sleep_reason, &input, &why).await {
            // After the resume, idleness counts anew.
            idle_from = None;
        }
    }
}

/// A duration as `1h 2m 3s`, for the log.
pub(crate) fn humanize(duration: Duration) -> String {
    let secs = duration.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m {s}s"),
        _ => format!("{h}h {m}m {s}s"),
    }
}

/// Whether a replica this node runs holds it (D14.4).
async fn holding_containers(node: &Node, snapshot: &state::Snapshot) -> bool {
    let containers = match node.runtime.list_containers().await {
        Ok(containers) => containers,
        // What runs cannot be told: as if something did.
        Err(_) => return true,
    };
    let mut replicas = Vec::new();
    for container in containers {
        let running = container.status == ContainerStatus::Running;
        let Some((space, name, _)) = container.id.parts() else {
            continue;
        };
        let power = snapshot
            .deployments
            .values()
            .flat_map(|deployment| &deployment.containers)
            .find(|c| c.space == space && c.name == name)
            .and_then(|c| c.spec.power.clone());
        let busy = match (&power, running) {
            (
                Some(types::AwakeWhen::Busy {
                    busy_check: Some(check),
                }),
                true,
            ) => match node.runtime.exec(&container.id, check).await {
                Ok(code) => Some(code == 0),
                Err(e) => {
                    tracing::debug!(id = %container.id.0, error = %e, "the busy check did not run");
                    None
                }
            },
            _ => None,
        };
        replicas.push(ReplicaPower {
            power,
            running,
            busy,
        });
    }
    holds(&replicas)
}

/// Whether the node pulls images or takes part in an upgrade.
async fn own_work(node: &Node) -> bool {
    if node.own_work.busy() {
        return true;
    }
    let own = node.endpoint.id();
    match node.registry.version_reports().await {
        Ok(reports) => reports.get(&own).is_some_and(|report| {
            matches!(
                report.state,
                types::UpgradeState::Downloading | types::UpgradeState::Restarting
            )
        }),
        Err(_) => false,
    }
}
