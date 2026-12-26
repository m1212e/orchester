//! The orchester daemon: the long-running process on each node.

mod backup;
pub mod client;
pub mod cluster_id;
mod cluster_state;
mod containers;
mod content;
pub mod control;
mod dns;
pub mod enroll;
mod gate;
mod gossip;
mod health;
mod ingress;
pub mod join;
mod limit;
mod metrics;
mod net;
mod node;
pub mod node_identity;
pub mod node_info;
mod node_registry;
mod os_update;
pub mod peer;
mod peers;
mod placeholders;
mod placement;
mod power;
mod probes;
mod reconciler;
mod relay;
pub mod releases;
pub mod removal;
mod replication;
mod reset;
mod rollout;
pub mod rotation;
pub mod runtime;
mod scheduler;
mod secrets;
pub mod sessions;
pub mod signed;
#[cfg(test)]
mod test_support;
mod upgrade;
mod volumes;
mod who;

use db::Db;
use iroh::{
    PublicKey, RelayMap, RelayMode,
    address_lookup::MemoryLookup,
    endpoint::{BindOpts, Builder, Connection, presets},
    protocol::{AcceptError, ProtocolHandler, Router},
};
use iroh_blobs::{
    ALPN as BLOBS_ALPN, BlobsProtocol,
    store::GcConfig,
    store::fs::{FsStore, options::Options},
};
use iroh_docs::engine::ProtectCallbackHandler;
use iroh_docs::{ALPN as DOCS_ALPN, protocol::Docs};
use iroh_gossip::{ALPN as GOSSIP_ALPN, net::Gossip};
use n0_future::StreamExt;
use orchester_config::AppConfig;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use client::ClientProtocol;
use cluster_id::ClusterId;
use cluster_state::ClusterState;
use control::ControlServer;
use gate::MembershipGate;
use gossip::Topics;
use join::JoinProtocol;
use limit::ConnectionLimit;
use node::Node;
use node_info::NodeInfo;
use node_registry::NodeRegistry;
use removal::RemovalNotices;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::Notify;
use types::ContainerRuntime;

/// The version of this orchester binary (D12): `ORCHESTER_VERSION` at build
/// time, else the crate's.
pub const VERSION: &str = match option_env!("ORCHESTER_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// The Rust target triple this binary was built for (D12).
pub const TARGET: &str = env!("ORCHESTER_TARGET");

/// ALPN identifying the orchester peer protocol. Bumping the version breaks
/// compatibility with nodes running an older/newer daemon.
const ALPN: &[u8] = b"orchester/peer/0";

/// How many requests each open protocol (joining, removal notices) serves
/// at once. Anyone can connect to them, so they must not tie up the node.
const MAX_OPEN_REQUESTS: usize = 32;
/// How long a starting node waits for the members to answer at their
/// addresses.
const FIRST_ANSWERS: std::time::Duration = std::time::Duration::from_secs(1);
/// How often blobs nothing needs any more are deleted.
const BLOB_GC_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// An endpoint builder that uses number 0's public relays and address
/// lookup only if the config allows it.
pub fn endpoint_builder(config: &AppConfig) -> Builder {
    if config.n0_services {
        iroh::Endpoint::builder(presets::N0)
    } else {
        iroh::Endpoint::builder(presets::Minimal)
    }
}

/// Runs the daemon until it is interrupted or the node is removed from the
/// cluster.
pub async fn run(db: &Db, config: &AppConfig) -> anyhow::Result<()> {
    // systemd stops a service with SIGTERM.
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let result = run_until(db, config, async {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    })
    .await;
    if let Err(e) = &result
        && upgrade::after_failed_start(&config.upgrade_attempt_path(), e)
    {
        // The old binary is back in place; the service manager starts it.
        std::process::exit(upgrade::RESTART_STATUS);
    }
    result
}

/// Runs the daemon until `shutdown` completes or the node is removed from
/// the cluster, with the container runtime the config names.
pub async fn run_until(
    db: &Db,
    config: &AppConfig,
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let runtime: Arc<dyn ContainerRuntime> = match config.runtime {
        orchester_config::Runtime::Containerd => {
            let volumes = replication::Paths::new(config);
            Arc::new(runtime::HelperRuntime::new(helper::SOCKET).with_volumes(volumes))
        }
        orchester_config::Runtime::Podman => {
            anyhow::bail!("The podman runtime is not supported yet")
        }
    };
    let network: Arc<dyn net::host::NetHost> = Arc::new(net::host::HelperNet::new(helper::SOCKET));
    run_until_on(db, config, runtime, Some(network), shutdown).await
}

/// Runs the daemon until `shutdown` completes or the node is removed from
/// the cluster, running containers with `runtime`.
pub async fn run_until_with(
    db: &Db,
    config: &AppConfig,
    runtime: Arc<dyn ContainerRuntime>,
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    run_until_on(db, config, runtime, None, shutdown).await
}

/// [`run_until_with`], with the host's network (D6.2); `None` runs without
/// a container network.
async fn run_until_on(
    db: &Db,
    config: &AppConfig,
    runtime: Arc<dyn ContainerRuntime>,
    net_host: Option<Arc<dyn net::host::NetHost>>,
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let cluster_id = ClusterId::load(db)?.ok_or_else(|| {
        anyhow::anyhow!(
            "This node is not part of a cluster yet. Run `orchester init` or `orchester join` first."
        )
    })?;
    let root_key = db
        .root_key()
        .get()?
        .ok_or_else(|| anyhow::anyhow!("This node has no root key"))?;
    let secret_key = node_identity::load_or_create(db)?;
    let (wg_private, wg_public) = net::wg_keys(db)?;
    let registry_key = secret_key.clone();

    // Joining is how a node becomes a member, and a removed node can only
    // be told over an open protocol, so only those are open to everyone;
    // clients prove themselves with a session (D0.1). Whoever may be a
    // member at an old address is asked who it is.
    let gate = MembershipGate::new(&[
        join::ALPN,
        enroll::ALPN,
        removal::ALPN,
        client::ALPN,
        sessions::ALPN,
        who::ALPN,
    ]);

    let links = gossip::links::Links::default();

    // The members' reported addresses, so every member is dialable by its
    // id alone (D2.1).
    let lookup = MemoryLookup::new();
    // Relays and n0's address lookup follow the members' relay reports
    // (D2.5): the endpoint starts without them, `relay::keep_map` adds them.
    let pins = relay::Pins::default();
    let relay_lookup = relay::RelayLookup::default();
    let endpoint = iroh::Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Custom(RelayMap::empty()))
        .ca_tls_config(pins.ca_tls_config())
        .address_lookup(lookup.clone())
        .address_lookup(relay_lookup.clone())
        .secret_key(secret_key)
        .hooks(gate.clone())
        .hooks(links.clone())
        .bind_addr(SocketAddr::new(
            Ipv4Addr::UNSPECIFIED.into(),
            config.iroh_port,
        ))?
        // IPv6 is optional so the daemon still starts on IPv4-only hosts.
        .bind_addr_with_opts(
            SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), config.iroh_port),
            BindOpts::default().set_is_required(false),
        )?
        .bind()
        .await?;

    tracing::info!(node_id = %endpoint.id(), "starting orchester daemon");

    let mut blob_options = Options::new(&config.iroh_blobs_path());
    // The files of old releases of orchester-os would fill the disk (D19.8).
    let protect_documents = if config.managed {
        let (handler, add_protected) = ProtectCallbackHandler::new();
        blob_options.gc = Some(GcConfig {
            interval: BLOB_GC_EVERY,
            add_protected: Some(add_protected),
        });
        Some(handler)
    } else {
        None
    };
    let blobs =
        FsStore::load_with_opts(config.iroh_blobs_path().join("blobs.db"), blob_options).await?;
    let gossip = Gossip::builder()
        .max_message_size(gossip::MAX_GOSSIP_FRAME)
        .spawn(endpoint.clone());
    std::fs::create_dir_all(config.iroh_docs_path())?;
    let mut docs = Docs::persistent(config.iroh_docs_path());
    if let Some(handler) = protect_documents {
        docs = docs.protect_handler(handler);
    }
    let docs = docs
        .spawn(endpoint.clone(), (*blobs).clone(), gossip.clone())
        .await?;

    let (node_registry, first_sync) = NodeRegistry::open(db, &docs, &blobs, &registry_key).await?;
    node_registry.follow_syncs().await?;
    let own_id = endpoint.id();
    if node_registry.is_removed(own_id).await? {
        // It may have stopped before they did.
        reconciler::stop_everything(runtime.as_ref(), net_host.as_deref()).await;
        anyhow::bail!("{REMOVED}");
    }
    gate.set_members(node_registry.clone());
    // `relay::keep_map` replaces the endpoint's address lookups, the one that
    // iroh-docs added for the ticket's peers too. Without this only n0's
    // lookup could find them, so no node could join without the internet.
    for peer in first_sync.iter().flat_map(|sync| sync.peers()) {
        lookup.add_endpoint_info(peer.clone());
    }
    // The members' addresses as this node last synced them, before gossip
    // and the documents dial the members by id: a restarted node (an
    // upgrade, D12.3) otherwise finds no address for them and does not
    // dial again. It does not wait long for those that are away.
    let mut book = peers::AddressBook::new(lookup.clone(), node_registry.clone(), own_id)?;
    if let Ok(Err(e)) = tokio::time::timeout(FIRST_ANSWERS, book.refresh(|_| ())).await {
        tracing::warn!(error = %e, "could not read the members' addresses");
    }
    let health = Arc::new(std::sync::Mutex::new(health::Tracker::new(
        own_id,
        health::LivenessConfig::default(),
    )));
    tokio::spawn(relay::keep_map(
        endpoint.clone(),
        node_registry.clone(),
        pins,
        lookup.clone(),
        relay_lookup,
        relay::N0Policy {
            enabled: config.n0_services,
            given: config.n0_services_given,
        },
        health.clone(),
    ));
    // A joining node lists no members before its first sync; `keep_fresh`
    // joins them on every topic once they are synced.
    let topics = Topics::join(
        &gossip,
        &endpoint,
        &links,
        cluster_id,
        registry_key.clone(),
        node_registry.clone(),
    )
    .await?;
    let state = ClusterState::new(&node_registry);
    state.announce_on(topics.clone());
    let (subnet_tx, subnet_rx) = tokio::sync::watch::channel(None);
    let (tun_tx, tun_rx) = tokio::sync::watch::channel(None);
    let (subnets_tx, subnets_rx) = tokio::sync::watch::channel(Default::default());
    let net_protocol = net::forward::NetProtocol::default();
    let volume_protocol = replication::VolumeProtocol::default();
    let (power, waker) = power::select(power::Host::read().mac).await;
    let v6_prefix = net::v6::cluster_prefix(&cluster_id);
    let node = Node {
        registry: node_registry.clone(),
        state: state.clone(),
        topics,
        health: health.clone(),
        runtime,
        placements: placement::PlacementStore::new(node_registry.clone()),
        usage: Arc::default(),
        subnet: subnet_rx,
        subnets: subnets_rx,
        firewall: net_host.clone().map(|host| {
            Arc::new(net::firewall::Firewall::new(
                host,
                node_registry.clone(),
                state.clone(),
                tun_rx.clone(),
                v6_prefix,
            ))
        }),
        net_host,
        tun: tun_rx,
        v6_prefix,
        net_paths: Arc::default(),
        net_relay: Arc::default(),
        forwarder: net_protocol.forwarder.clone(),
        volumes: volume_protocol.clone(),
        secrets: secrets::SecretsKeys::new(registry_key.clone()),
        own_records: Arc::new(tokio::sync::watch::channel(Vec::new()).0),
        zone: Arc::default(),
        blobs: (*blobs).clone(),
        incoming: config.incoming_path(),
        upgrade_attempt: config.upgrade_attempt_path(),
        endpoint: endpoint.clone(),
        power,
        sleep_reason: Default::default(),
        reset: Default::default(),
        asleep: Default::default(),
        own_work: Default::default(),
        wake_hook: config.power.wake_hook.clone(),
        wakes: Default::default(),
        cluster_id,
        waker,
    };
    tokio::spawn(power::run(node.clone()));
    tokio::spawn(dns::run(node.clone()));
    tokio::spawn(dns::serve(node.clone()));
    tokio::spawn(secrets::run(
        node.secrets.clone(),
        node_registry.clone(),
        node.state.clone(),
    ));
    tokio::spawn(health::run(
        node.topics.clone(),
        node_registry.clone(),
        health,
        node.usage.clone(),
    ));

    tokio::spawn(watch_rotations(node_registry.clone(), node.state.clone()));
    let removed = Arc::new(Notify::new());
    tokio::spawn(watch_removals(
        node_registry.clone(),
        gate.clone(),
        endpoint.clone(),
        removed.clone(),
    ));

    let iroh_port = endpoint
        .bound_sockets()
        .iter()
        .find(|addr| addr.is_ipv4())
        .map_or(config.iroh_port, |addr| addr.port());
    let info = NodeInfo {
        node_id: endpoint.id(),
        iroh_port,
        cluster_id: Some(cluster_id),
    };
    let _control = ControlServer::start(&config.control_socket_path(), info.clone(), node.clone())?;
    let _sessions = sessions::SessionServer::start(&config.session_socket_path(), node.clone())?;
    let _metrics = match config.metrics_listen {
        Some(address) => Some({
            let own = *endpoint.id().as_bytes();
            metrics::MetricsServer::start(address, own, node.clone()).await?
        }),
        None => None,
    };
    let addresses = own_addresses(&endpoint, v6_prefix);
    node_registry
        .register(endpoint.id(), Vec::new(), addresses.clone())
        .await?;
    tokio::spawn(follow_addresses(node.clone(), addresses));

    match node_registry::hostname() {
        Some(name) => {
            if let Err(e) = node_registry.report_name(endpoint.id(), &name).await {
                tracing::warn!(error = %e, "could not report this node's name");
            }
        }
        None => tracing::warn!("this machine has no hostname to report"),
    }
    let (stop_relay, relay_stopped) = tokio::sync::oneshot::channel();
    let member_relay = tokio::spawn({
        let endpoint = endpoint.clone();
        relay::keep(
            config.relay,
            move || own_addresses(&endpoint, v6_prefix),
            iroh_port,
            node_registry.clone(),
            node.topics.clone(),
            async move {
                let _ = relay_stopped.await;
            },
        )
    });
    tokio::spawn(relay::confirm_probes(
        node.topics.clone(),
        registry_key.clone(),
    ));

    let router = Router::builder(endpoint.clone())
        .accept(who::ALPN, who::Here)
        .accept(gossip::links::ALPN, links)
        .accept(
            join::ALPN,
            JoinProtocol {
                registry: node_registry.clone(),
                limit: ConnectionLimit::new(MAX_OPEN_REQUESTS),
            },
        )
        .accept(
            enroll::ALPN,
            enroll::EnrolProtocol::new(
                node_registry.clone(),
                ConnectionLimit::new(MAX_OPEN_REQUESTS),
            ),
        )
        .accept(
            removal::ALPN,
            RemovalNotices {
                root_key,
                cluster_id,
                own_id,
                removed: removed.clone(),
                registry: Some(node_registry.clone()),
                limit: ConnectionLimit::new(MAX_OPEN_REQUESTS),
            },
        )
        .accept(
            client::ALPN,
            ClientProtocol::new(info.clone(), node.clone()),
        )
        .accept(
            sessions::ALPN,
            ClientProtocol::for_sessions(info, node.clone()),
        )
        .accept(ALPN, PeerProtocol)
        .accept(net::forward::ALPN, net_protocol.clone())
        .accept(replication::ALPN, volume_protocol.clone())
        .accept(BLOBS_ALPN, BlobsProtocol::new(&blobs, None))
        .accept(GOSSIP_ALPN, gossip)
        .accept(DOCS_ALPN, docs.clone())
        .spawn();

    // Only after the router is up, so the other nodes can sync back.
    // A node removed while it syncs for the first time stops at once; it
    // recorded its removal, so it does not start again.
    if let Some(first_sync) = first_sync {
        let synced = tokio::select! {
            synced = node_registry.finish_first_sync(db, first_sync, &endpoint) => synced,
            _ = removed.notified() => Err(anyhow::anyhow!("{REMOVED}")),
        };
        if let Err(e) = synced {
            // Shut down cleanly, so the documents keep what this node wrote,
            // such as its own removal, which keeps it from starting again.
            router.shutdown().await?;
            let _ = stop_relay.send(());
            let _ = member_relay.await;
            return Err(e);
        }
    }
    node_registry.start_sync(endpoint.id()).await?;
    // After the first sync, so the node sees the published upgrade and the
    // others' reports (D12.3).
    // A managed system is replaced as a whole, with the binary in it (§27).
    if config.managed {
        tokio::spawn(os_update::run(node.clone(), config.os_update_path()));
        tokio::spawn(os_update::check_releases(
            node.clone(),
            config.os_update_path(),
        ));
    } else {
        tokio::spawn(upgrade::run(node.clone()));
    }
    // After the first sync, so a joining node claims against the subnets
    // the others claimed (D6.1).
    tokio::spawn(net::keep_claim(
        node_registry.clone(),
        wg_public,
        subnet_tx,
        subnets_tx,
    ));
    let (reachable_tx, reachable_rx) = tokio::sync::watch::channel(Default::default());
    if let Some(host) = node.net_host.clone() {
        tokio::spawn(net::keep_tun(
            host,
            node.v6_prefix,
            node.subnet.clone(),
            tun_tx,
        ));
        tokio::spawn(net::start_forwarder(
            endpoint.clone(),
            node.tun.clone(),
            node.subnets.clone(),
            node.v6_prefix,
            reachable_rx,
            net_protocol.clone(),
        ));
    }
    tokio::spawn(content::keep_registry_complete(
        node_registry.clone(),
        endpoint.clone(),
    ));
    tokio::spawn(content::keep_state_complete(
        node.state.clone(),
        node_registry.clone(),
        endpoint.clone(),
    ));
    tokio::spawn(content::keep_synced(
        node.state.clone(),
        node_registry.clone(),
        own_id,
    ));
    let topics = node.topics.clone();
    tokio::spawn(peers::keep_fresh(book, move |members| {
        let topics = topics.clone();
        tokio::spawn(async move { topics.join_peers(members).await });
    }));
    // After the first sync, so a joining node folds what it synced.
    node.state.open(db, &docs).await?;
    tracing::info!(
        deployments = node.state.snapshot().deployments.len(),
        "folded the cluster state"
    );
    // Only once the state is folded: owners plan from it (D8.4), and the
    // node runs what is placed on it (D8.5).
    tokio::spawn(power::warn_unready(node.clone()));
    tokio::spawn(power::idle::run(node.clone()));
    tokio::spawn(power::wake::run(node.clone(), cluster_id));
    tokio::spawn(replication::run(
        node.clone(),
        replication::Paths::new(config),
        volume_protocol,
    ));
    tokio::spawn(scheduler::run(node.clone()));
    let reconciling = tokio::spawn(reconciler::run(node.clone()));
    tokio::spawn(net::firewall::keep(node.clone()));
    tokio::spawn(ingress::keep(node.clone()));
    tokio::spawn(net::wireguard::keep_wireguard(node.clone(), wg_private));
    tokio::spawn(net::path::watch_relays(node.clone()));
    tokio::spawn(net::keep_reachable(node.clone(), reachable_tx));

    tracing::info!(
        nodes = ?node_registry.list_nodes().await?,
        "registered self in the node registry"
    );

    tracing::info!("listening, press ctrl-c to stop");
    let outcome = tokio::select! {
        _ = shutdown => Ok(()),
        _ = removed.notified() => {
            // The cluster does not count on this node any more: what it
            // ran starts elsewhere, so it must end here.
            reconciling.abort();
            let _ = reconciling.await;
            reconciler::stop_everything(node.runtime.as_ref(), node.net_host.as_deref()).await;
            reset::after_removal(&node.reset).await;
            Err(anyhow::anyhow!("{REMOVED}"))
        }
    };

    tracing::info!("shutting down");
    router.shutdown().await?;
    let _ = stop_relay.send(());
    let _ = member_relay.await;

    outcome
}

/// How often the node's own addresses are read again.
const ADDRESS_CHECK: std::time::Duration = std::time::Duration::from_secs(5);

/// The addresses this node reports: those its endpoint found, without the
/// overlay's own.
fn own_addresses(endpoint: &iroh::Endpoint, v6_prefix: Ipv6Addr) -> Vec<SocketAddr> {
    endpoint
        .addr()
        .ip_addrs()
        .copied()
        .filter(|addr| !net::in_overlay(addr.ip(), v6_prefix))
        .collect()
}

/// Reports the node's addresses again whenever they change: a laptop that
/// moves to another network, a new lease, an interface that came up after
/// the daemon started.
async fn follow_addresses(node: Node, mut reported: Vec<SocketAddr>) {
    reported.sort();
    let mut interval = tokio::time::interval(ADDRESS_CHECK);
    loop {
        interval.tick().await;
        let mut now = own_addresses(&node.endpoint, node.v6_prefix);
        now.sort();
        // Without any address nobody hears about the change either.
        if now.is_empty() || now == reported {
            continue;
        }
        match node
            .registry
            .register(node.endpoint.id(), Vec::new(), now.clone())
            .await
        {
            Ok(()) => {
                tracing::info!(addrs = ?now, "this node's addresses changed");
                reported = now;
            }
            Err(e) => tracing::warn!(error = %e, "could not report this node's addresses"),
        }
    }
}

const REMOVED: &str =
    "This node was removed from the cluster. Set it up again to rejoin it with a new node id.";

/// Follows the root key rotations that arrive (D4.6): the registry checks
/// members and removals with the new key, and the cluster state is folded
/// again with it.
async fn watch_rotations(registry: NodeRegistry, state: ClusterState) {
    let mut events = match registry.rotation_events().await {
        Ok(events) => std::pin::pin!(events),
        Err(e) => {
            tracing::error!(error = %e, "cannot watch for root key rotations");
            return;
        }
    };
    while events.next().await.is_some() {
        match registry.refresh_chain().await {
            Ok(true) => state.refold(),
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, "could not follow a root key rotation"),
        }
    }
}

/// How long before a removed node that still connects is told again.
const TELL_AGAIN_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// Closes the connections to nodes removed from the cluster and tells them,
/// and reports when this node was removed.
async fn watch_removals(
    registry: NodeRegistry,
    gate: MembershipGate<NodeRegistry>,
    endpoint: iroh::Endpoint,
    removed: Arc<Notify>,
) {
    let own_id = endpoint.id();
    let mut candidates = match registry.removal_candidates().await {
        Ok(candidates) => std::pin::pin!(candidates),
        Err(e) => {
            tracing::error!(error = %e, "cannot watch for removed nodes");
            return;
        }
    };

    // A node that was away when it was removed tries to connect once it is
    // back. It is told again, at most once a minute.
    let mut refused = gate.refused();
    let mut told: std::collections::HashMap<PublicKey, std::time::Instant> = Default::default();
    loop {
        let node_id = tokio::select! {
            candidate = candidates.next() => match candidate {
                Some(node_id) => node_id,
                None => return,
            },
            node_id = refused.recv() => {
                told.retain(|_, at| at.elapsed() < TELL_AGAIN_AFTER);
                if let Ok(node_id) = node_id
                    && !told.contains_key(&node_id)
                    && registry.is_removed(node_id).await.unwrap_or(false)
                {
                    told.insert(node_id, std::time::Instant::now());
                    tokio::spawn(tell_removed(registry.clone(), endpoint.clone(), node_id));
                }
                continue;
            }
        };
        match registry.is_removed(node_id).await {
            Ok(true) if node_id == own_id => {
                removed.notify_one();
                return;
            }
            Ok(true) => {
                tracing::info!(%node_id, "node removed from the cluster");
                gate.disconnect(node_id);
                tokio::spawn(tell_removed(registry.clone(), endpoint.clone(), node_id));
            }
            Ok(false) => tracing::warn!(%node_id, "ignoring a removal not signed by the root key"),
            Err(e) => tracing::warn!(%node_id, error = %e, "could not check a removal"),
        }
    }
}

/// Tells a removed node that it was removed, so it stops.
async fn tell_removed(registry: NodeRegistry, endpoint: iroh::Endpoint, node_id: PublicKey) {
    let told = async {
        let removal = registry
            .removal_of(node_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("the removal is gone"))?;
        let addrs = registry.reported_addrs(node_id).await?;
        let node =
            iroh::EndpointAddr::from_parts(node_id, addrs.into_iter().map(iroh::TransportAddr::Ip));
        removal::notify(&endpoint, node, &removal).await
    };
    if let Err(e) = told.await {
        tracing::debug!(%node_id, error = %e, "could not tell the node it was removed");
    }
}

#[derive(Debug, Clone)]
struct PeerProtocol;

impl ProtocolHandler for PeerProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        tracing::info!(peer = %connection.remote_id(), "accepted connection");
        connection.closed().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::RelayMode;
    use std::time::Duration;

    #[tokio::test]
    async fn peer_protocol_accepts_direct_connection() {
        let server_endpoint = iroh::Endpoint::builder(presets::N0)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .expect("server endpoint should bind");
        let router = Router::builder(server_endpoint)
            .accept(ALPN, PeerProtocol)
            .spawn();

        let server_addr = router.endpoint().addr();
        let server_id = router.endpoint().id();

        let client = iroh::Endpoint::builder(presets::N0)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .expect("client endpoint should bind");

        tokio::time::timeout(Duration::from_secs(5), async {
            let conn = client
                .connect(server_addr, ALPN)
                .await
                .expect("client should connect to server over the orchester ALPN");

            assert_eq!(conn.remote_id(), server_id);

            conn.close(0u32.into(), b"bye");
            client.close().await;
        })
        .await
        .expect("connection did not complete within timeout");

        router
            .shutdown()
            .await
            .expect("router should shut down cleanly");
    }
}
