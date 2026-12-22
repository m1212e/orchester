//! Service discovery (D11, §14): every node announces the replicas it runs
//! on `orchester/dns` and keeps the zone of all of them.

pub(crate) mod server;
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

/// How long a TCP client may stay silent before the resolver closes the
/// connection.
const TCP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the node waits before asking the helper again for its port.
const BIND_AGAIN_AFTER: Duration = Duration::from_secs(10);

/// Wakes one node of `container`'s replicas when all of them sit on
/// asleep nodes (D14.5).
async fn wake_for(node: &Node, container: &types::ContainerPath) {
    let Ok(placements) = node.placements.all().await else {
        return;
    };
    let on: Vec<iroh::PublicKey> = placements
        .iter()
        .filter(|placement| placement.container == *container)
        .filter_map(crate::placement::Placement::node_id)
        .collect();
    let target = {
        let tracker = node.health.lock().expect("tracker lock is not poisoned");
        if on.is_empty() || !on.iter().all(|n| tracker.is_asleep(*n)) {
            return;
        }
        on[0]
    };
    crate::power::wake::wake(
        node,
        &node.host,
        target,
        "a name of its replicas was looked up",
    )
    .await;
}

/// Runs the resolver on UDP and TCP port 53 of the node's address (D11.2)
/// while `orch0` has it; the helper binds the ports. Without a network
/// there is nothing to serve.
pub(crate) async fn serve(node: Node) {
    use server::{DnsHandler, HostUpstream, Upstream};
    let Some(host) = node.net_host.clone() else {
        return;
    };
    let Some(outside) = node.firewall.clone() else {
        return;
    };
    let upstream: Arc<dyn Upstream> = match HostUpstream::from_system() {
        Ok(upstream) => Arc::new(upstream),
        Err(e) => {
            tracing::warn!(error = %e, "cannot read the host's resolvers; only names under internal. resolve");
            Arc::new(NoUpstream)
        }
    };
    let zone = node.zone.clone();
    let sources: server::Sources = Arc::new(move |source| {
        let std::net::IpAddr::V4(source) = source else {
            return None;
        };
        lock(&zone)
            .records()
            .find(|(_, _, address)| *address == source)
            .map(|(container, _, _)| container.space.clone())
    });
    let waking = node.clone();
    let asked: Arc<dyn Fn(types::ContainerPath) + Send + Sync> = Arc::new(move |container| {
        let node = waking.clone();
        tokio::spawn(async move { wake_for(&node, &container).await });
    });
    let handler = DnsHandler {
        zone: node.zone.clone(),
        sources,
        upstream,
        outside,
        v6_prefix: node.v6_prefix,
        asked: Some(asked),
    };
    let mut tun = node.tun.clone();
    loop {
        let Ok(address) = tun
            .wait_for(Option::is_some)
            .await
            .map(|a| a.expect("some"))
        else {
            return;
        };
        let bound = async {
            use helper::protocol::Protocol;
            let udp = host.bind_port(address, 53, Protocol::Udp).await?;
            let tcp = host.bind_port(address, 53, Protocol::Tcp).await?;
            let udp = std::net::UdpSocket::from(udp);
            udp.set_nonblocking(true)?;
            let tcp = std::net::TcpListener::from(tcp);
            tcp.set_nonblocking(true)?;
            anyhow::Ok((
                tokio::net::UdpSocket::from_std(udp)?,
                tokio::net::TcpListener::from_std(tcp)?,
            ))
        }
        .await;
        match bound {
            Ok((udp, tcp)) => {
                let mut dns = hickory_server::Server::new(handler.clone());
                dns.register_socket(udp);
                dns.register_listener(tcp, TCP_TIMEOUT, 32);
                tracing::info!(%address, "answering dns on port 53");
                // Until the node's address changes (D6.1).
                let changed = tun.wait_for(|now| *now != Some(address)).await.is_err();
                let _ = dns.shutdown_gracefully().await;
                if changed {
                    return;
                }
            }
            Err(e) => {
                tracing::warn!(%address, error = %e, "cannot answer dns on port 53; trying again");
                tokio::time::sleep(BIND_AGAIN_AFTER).await;
            }
        }
    }
}

/// Answers every forwarded name with `SERVFAIL`.
struct NoUpstream;

impl server::Upstream for NoUpstream {
    fn lookup(
        &self,
        _: hickory_server::proto::rr::Name,
        _: hickory_server::proto::rr::RecordType,
    ) -> types::BoxFuture<'_, server::Answer> {
        Box::pin(async { server::Answer::Code(hickory_server::proto::op::ResponseCode::ServFail) })
    }
}
