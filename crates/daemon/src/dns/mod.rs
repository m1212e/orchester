//! Service discovery (D11, §14): every node announces the replicas it runs
//! on `orchester/dns` and keeps the zone of all of them.

#[allow(dead_code)] // D11.2 answers names from the zone.
pub(crate) mod zone;

use crate::gossip::Topic;
use crate::gossip::messages::DnsMessage;
use crate::node::Node;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;
use zone::{Record, Zone};

/// How often a node announces its records without a change.
const ANNOUNCE_EVERY: Duration = Duration::from_secs(10);
/// How often stale records are dropped.
const EXPIRE_EVERY: Duration = Duration::from_secs(1);

/// The zone, shared between the gossip task and the resolver.
pub(crate) type SharedZone = Arc<Mutex<Zone>>;

/// The replicas this node runs with an address, as the reconciler last
/// reported them.
pub(crate) type OwnRecords = Arc<tokio::sync::watch::Sender<Vec<Record>>>;

/// Announces this node's records every 10 s and on change, and keeps
/// `node.zone` from its own records and the members' announcements.
pub(crate) async fn run(node: Node) {
    let Ok(own) = node.registry.own_id() else {
        return;
    };
    let mut heard = node.topics.subscribe(Topic::Dns);
    let mut changed = node.own_records.subscribe();
    let mut announce = tokio::time::interval(ANNOUNCE_EVERY);
    let mut expire = tokio::time::interval(EXPIRE_EVERY);
    loop {
        tokio::select! {
            _ = announce.tick() => announce_own(&node, own).await,
            result = changed.changed() => {
                if result.is_err() {
                    return;
                }
                announce_own(&node, own).await;
                announce.reset();
            }
            received = heard.recv() => match received {
                Ok((sender, payload)) => {
                    let Ok(DnsMessage::Records { records }) = DnsMessage::from_bytes(&payload) else {
                        continue;
                    };
                    lock(&node.zone).announce(sender, records, Instant::now());
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            },
            _ = expire.tick() => {
                let health = node.health.lock().expect("tracker lock is not poisoned");
                lock(&node.zone).expire(Instant::now(), |id| health.liveness(id));
            }
        }
    }
}

/// Puts this node's records into its zone and gossips them.
async fn announce_own(node: &Node, own: iroh::PublicKey) {
    let records = node.own_records.borrow().clone();
    lock(&node.zone).announce(own, records.clone(), Instant::now());
    let message = DnsMessage::Records { records };
    if let Err(e) = node.topics.broadcast(Topic::Dns, message.to_bytes()).await {
        tracing::debug!(error = %e, "could not gossip this node's dns records");
    }
}

pub(crate) fn lock(zone: &SharedZone) -> std::sync::MutexGuard<'_, Zone> {
    zone.lock().expect("zone lock is not poisoned")
}
