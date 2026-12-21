//! Placement (§13, D8): one owner per container decides where each replica
//! runs.

pub(crate) mod owner;
pub(crate) mod score;

use iroh::PublicKey;
use std::collections::BTreeMap;
use std::time::Duration;

use crate::health::{self, Capacity};
use crate::node::Node;

/// How often an owner plans at most (Part III: once per second).
const PLAN_EVERY: Duration = Duration::from_secs(1);

/// Plans once per second with the newest snapshot, placements, liveness and
/// capacity, and writes what this node must write as an owner (D8.4).
/// `plan` writes nothing while nothing changed, so it may run that often.
pub(crate) async fn run(node: Node) {
    let mut every = tokio::time::interval(PLAN_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        if let Err(e) = plan_once(&node).await {
            tracing::warn!(error = %e, "could not plan placements");
        }
    }
}

async fn plan_once(node: &Node) -> anyhow::Result<()> {
    let own_id = node.registry.own_id()?;
    let snapshot = node.state.snapshot();
    let placements = node.placements.all().await?;
    let members = health::member_ids(&node.registry).await?;
    let names = node.registry.names().await?;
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
    let written = owner::plan(
        &snapshot,
        &placements,
        &|member| tracker.liveness(member),
        &capacity,
        &members,
        own_id,
        tracker.sees_majority(&members),
        &names,
    );
    for placement in written {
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
