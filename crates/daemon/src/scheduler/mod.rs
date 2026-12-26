//! Placement (§13, D8): one owner per container decides where each replica
//! runs.

mod knowledge;
pub(crate) mod owner;
pub(crate) mod score;

use iroh::PublicKey;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use types::{ContainerPath, NodeState};

use crate::health::{self, Capacity};
use crate::node::Node;
use knowledge::Knowledge;

/// How often an owner plans at most (Part III: once per second).
const PLAN_EVERY: Duration = Duration::from_secs(1);
/// How long an owner waits between two moves of one container's replicas
/// off draining nodes (D8.8), so the others keep running meanwhile.
const DRAIN_EVERY: Duration = Duration::from_secs(10);

/// Plans once per second with the newest snapshot, placements, liveness and
/// capacity, and writes what this node must write as an owner (D8.4).
/// `plan` writes nothing while nothing changed, so it may run that often.
pub(crate) async fn run(node: Node) {
    let mut every = tokio::time::interval(PLAN_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut drained = BTreeMap::new();
    let mut knowledge = Knowledge::default();
    loop {
        every.tick().await;
        if let Err(e) = plan_once(&node, &mut drained, &mut knowledge).await {
            tracing::warn!(error = %e, "could not plan placements");
        }
    }
}

/// `drained`: when this node last moved a replica of each container off a
/// draining node.
async fn plan_once(
    node: &Node,
    drained: &mut BTreeMap<ContainerPath, Instant>,
    knowledge: &mut Knowledge,
) -> anyhow::Result<()> {
    // An asleep machine plans nothing (D14.5): the awake members own its
    // containers meanwhile and wake it when they need it. Only the fake
    // power control (e2e) keeps the daemon running then.
    if node.asleep.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(());
    }
    let own_id = node.registry.own_id()?;
    let members = health::member_ids(&node.registry).await?;
    let sees_majority = node.sees_majority().await?;
    let alone = members.iter().all(|member| *member == own_id);
    if !knowledge
        .settled(&node.registry, sees_majority, alone)
        .await?
    {
        return Ok(());
    }
    // Before and after the entries are read, as more may arrive meanwhile.
    let mut missing = node.registry.missing_for_plans().await?;
    let snapshot = node.state.snapshot();
    let placements = node.placements.all().await?;
    let names = node.registry.names().await?;
    let node_states: BTreeMap<PublicKey, NodeState> = snapshot
        .node_states
        .iter()
        .filter_map(|(node, info)| Some((PublicKey::from_bytes(node).ok()?, info.state)))
        .collect();
    let tracker = node
        .health
        .lock()
        .expect("tracker lock is not poisoned")
        .clone();
    let mut capacity: BTreeMap<PublicKey, Capacity> = members
        .iter()
        .filter_map(|member| Some((*member, tracker.capacity(*member)?)))
        .collect();
    capacity.insert(own_id, node.own_capacity());
    // An asleep node keeps what it has, but takes nothing new and owns
    // nothing (D14.5): as if it were suspect.
    let knows_the_dead = knowledge.knows_the_dead();
    let liveness = |member| {
        if tracker.is_asleep(member) {
            types::Liveness::Suspect
        } else {
            match tracker.liveness(member) {
                // A placement stays on a suspect node.
                types::Liveness::Dead if !knows_the_dead => types::Liveness::Suspect,
                liveness => liveness,
            }
        }
    };
    let homes = crate::volumes::Homes::read(&node.registry).await?;
    let restarting = crate::os_update::restarting_nodes(&node.registry.os_reports().await?);
    missing.extend(node.registry.missing_for_plans().await?);
    let held = knowledge.held(missing);
    let mut written = owner::plan_around_restarts(
        &snapshot,
        &placements,
        &liveness,
        &capacity,
        &members,
        own_id,
        tracker.sees_majority(&members),
        &names,
        &node_states,
        &homes,
        &restarting,
    );
    knowledge.withhold(&mut written, &held, &snapshot);
    let asleep: Vec<PublicKey> = members
        .iter()
        .copied()
        .filter(|member| tracker.is_asleep(*member))
        .collect();
    if !asleep.is_empty() {
        let alive: Vec<PublicKey> = members
            .iter()
            .copied()
            .filter(|member| liveness(*member) == types::Liveness::Alive)
            .collect();
        let mut unplaced: std::collections::BTreeSet<ContainerPath> = written
            .iter()
            .filter(|placement| placement.node.is_none())
            .map(|placement| placement.container.clone())
            .collect();
        unplaced.extend(
            placements
                .iter()
                .filter(|placement| {
                    placement.node.is_none()
                        && owner::owner(&placement.container, &alive) == Some(own_id)
                })
                .map(|placement| placement.container.clone()),
        );
        for target in owner::to_wake(
            &snapshot,
            &unplaced,
            &members,
            &names,
            &asleep,
            &node_states,
            &homes,
        ) {
            crate::power::wake::wake(node, target, "a replica has nowhere else to run").await;
        }
    }
    let now = Instant::now();
    drained.retain(|_, at| now.duration_since(*at) < DRAIN_EVERY);
    for placement in written {
        let from = placements
            .iter()
            .find(|p| p.container == placement.container && p.replica == placement.replica)
            .and_then(|p| p.node_id());
        let off_draining = from.is_some_and(|from| {
            node_states.get(&from) == Some(&NodeState::Draining) || restarting.contains(&from)
        });
        if off_draining && placement.node.is_some() {
            if drained.contains_key(&placement.container) {
                continue;
            }
            drained.insert(placement.container.clone(), now);
        }
        tracing::info!(
            container = %placement.container,
            replica = placement.replica,
            node = ?placement.node_id(),
            fencing = placement.fencing,
            "placing a replica"
        );
        node.placements.write(&placement).await?;
    }
    Ok(())
}
