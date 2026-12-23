//! Member relays (D2.5, after spike S4): a node that is reachable from
//! outside runs an iroh relay for the members of its cluster, so nodes
//! behind NAT reach each other without number 0's relays.
//!
//! - The relay serves HTTPS on TCP at the node's iroh port (the endpoint
//!   holds the UDP port of the same number) and QUIC address discovery on
//!   UDP at the next port. Its certificate is self-signed for the node's
//!   address; members pin its SHA-256 from the node's `relay/<id>` report.
//! - It admits members only (`AccessControl::on_connect`).
//! - It is switched on when the node reports a public address and another
//!   member confirmed it reached the relay (or `relay = true` forces it).
//! - Every node builds its relay map from the members' reports, and uses
//!   n0's relays and address lookup only without a member relay, unless
//!   `--n0-services` was given.

use iroh::address_lookup::MemoryLookup;
use iroh::{Endpoint, PublicKey, RelayConfig, RelayMap, RelayUrl, SecretKey};
use iroh_relay::RelayQuicConfig;
use iroh_relay::server::{
    Access, AccessControl, CertConfig, ClientRequest, QuicConfig, RelayConfig as ServerRelay,
    Server, ServerConfig, TlsConfig,
};
use iroh_relay::tls::CaTlsConfig;
use n0_future::StreamExt;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use types::Liveness;

use crate::gate::Members;
use crate::gossip::messages::TopologyMessage;
use crate::gossip::{Topic, Topics};
use crate::node_registry::NodeRegistry;

/// How often the relay map is rebuilt without a new report.
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// How long a node waits for a member to confirm its relay before asking
/// again.
const PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// How long a member tries to reach a relay it was asked to confirm.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a member tries the relay of one node at most.
const PROBE_EVERY: Duration = Duration::from_secs(60);

/// How long after start a node without a member relay says so.
const WARN_AFTER: Duration = Duration::from_secs(30);

/// What `--n0-services false` without a member relay means for NATed nodes.
pub(crate) const NO_MEMBER_RELAY: &str = "No member can relay; nodes behind NAT can only reach members they have a direct path to. Set relay = true on a reachable node or pass --n0-services true.";

/// The relay a node runs, as it reports it under `relay/<id>` (postcard;
/// fields only grow at the end).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RelayReport {
    pub(crate) node_id: [u8; 32],
    /// `https://<address>:<port>/`.
    pub(crate) url: String,
    /// The UDP port of QUIC address discovery.
    pub(crate) quic_port: u16,
    /// SHA-256 of the relay's DER certificate.
    pub(crate) cert_fingerprint: [u8; 32],
}

impl RelayReport {
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("a relay report encodes")
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(postcard::from_bytes(bytes)?)
    }

    /// The relay's address, which its certificate is pinned for.
    fn ip(&self) -> Option<IpAddr> {
        let url: RelayUrl = self.url.parse().ok()?;
        url.host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse()
            .ok()
    }

    fn relay_config(&self) -> Option<RelayConfig> {
        let url: RelayUrl = self.url.parse().ok()?;
        Some(RelayConfig::new(
            url,
            Some(RelayQuicConfig::new(self.quic_port)),
        ))
    }
}

/// A member relay's address and the SHA-256 of its certificate.
pub(crate) type Pin = (IpAddr, [u8; 32]);

/// The relays of the members: the map the endpoint uses and the
/// certificates it accepts from them.
#[derive(Debug, Default)]
pub(crate) struct MemberRelays {
    pub(crate) configs: BTreeMap<String, RelayConfig>,
    pub(crate) pins: BTreeSet<Pin>,
    /// The members that run them.
    pub(crate) nodes: BTreeSet<PublicKey>,
}

impl MemberRelays {
    /// The relays of `reports`, which must be members' (see
    /// [`NodeRegistry::relay_reports`]). Reports without an address URL
    /// are left out: their certificate could not be pinned.
    pub(crate) fn from_reports(reports: &[RelayReport]) -> Self {
        let mut relays = Self::default();
        for report in reports {
            let (Some(config), Some(ip)) = (report.relay_config(), report.ip()) else {
                tracing::debug!(url = %report.url, "ignoring a relay report without an address");
                continue;
            };
            relays.pins.insert((ip, report.cert_fingerprint));
            relays
                .nodes
                .extend(PublicKey::from_bytes(&report.node_id).ok());
            relays.configs.insert(config.url.to_string(), config);
        }
        relays
    }

    pub(crate) fn map(&self) -> RelayMap {
        RelayMap::from_iter(self.configs.values().cloned())
    }
}

/// The member relays in the registry.
pub(crate) async fn member_relays(registry: &NodeRegistry) -> anyhow::Result<MemberRelays> {
    Ok(MemberRelays::from_reports(&registry.relay_reports().await?))
}

// ------------------------------------------------------------ pinned TLS

/// The certificates of the member relays, shared between the endpoint's
/// verifier and the task that follows the reports.
#[derive(Debug, Clone, Default)]
pub(crate) struct Pins(Arc<RwLock<BTreeSet<Pin>>>);

impl Pins {
    pub(crate) fn set(&self, pins: BTreeSet<Pin>) {
        *self.0.write().expect("pins lock is not poisoned") = pins;
    }

    fn accepts(&self, ip: IpAddr, fingerprint: &[u8; 32]) -> bool {
        self.0
            .read()
            .expect("pins lock is not poisoned")
            .contains(&(ip, *fingerprint))
    }

    /// The endpoint's TLS settings for relays: a relay dialed by address is
    /// a member relay and must present the certificate its report pins;
    /// one dialed by name (n0's relays and address lookup) is checked
    /// against the usual web roots.
    pub(crate) fn ca_tls_config(&self) -> CaTlsConfig {
        let pins = self.clone();
        CaTlsConfig::custom_server_cert_verifier(Arc::new(move |provider: Arc<CryptoProvider>| {
            let web = CaTlsConfig::embedded().server_cert_verifier(provider.clone())?;
            Ok(Arc::new(PinnedRelays {
                pins: pins.clone(),
                web,
                provider,
            }) as Arc<dyn ServerCertVerifier>)
        }))
    }
}

#[derive(Debug)]
struct PinnedRelays {
    pins: Pins,
    web: Arc<dyn ServerCertVerifier>,
    provider: Arc<CryptoProvider>,
}

fn fingerprint(der: &[u8]) -> [u8; 32] {
    Sha256::digest(der).into()
}

impl ServerCertVerifier for PinnedRelays {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let ServerName::IpAddress(ip) = server_name else {
            return self
                .web
                .verify_server_cert(end_entity, intermediates, server_name, ocsp, now);
        };
        let print = fingerprint(end_entity);
        if self.pins.accepts(IpAddr::from(*ip), &print) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "the certificate of {} is not a member relay's",
                IpAddr::from(*ip)
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

// ------------------------------------------------------- the relay map

/// Answers every lookup with the member relays: a member's home relay is
/// one of them, so it is reachable through them even before this node has
/// its node report (gossip learns of new members from its neighbours).
#[derive(Debug, Clone, Default)]
pub(crate) struct RelayLookup(Arc<RwLock<Vec<RelayUrl>>>);

impl RelayLookup {
    fn set(&self, urls: Vec<RelayUrl>) {
        *self.0.write().expect("relay lookup lock is not poisoned") = urls;
    }
}

impl iroh::address_lookup::AddressLookup for RelayLookup {
    fn resolve(
        &self,
        endpoint_id: PublicKey,
    ) -> Option<
        n0_future::boxed::BoxStream<
            Result<iroh::address_lookup::Item, iroh::address_lookup::Error>,
        >,
    > {
        let urls = self
            .0
            .read()
            .expect("relay lookup lock is not poisoned")
            .clone();
        if urls.is_empty() {
            return None;
        }
        let addr = iroh::EndpointAddr::from_parts(
            endpoint_id,
            urls.into_iter().map(iroh::TransportAddr::Relay),
        );
        let item = iroh::address_lookup::Item::new(addr.into(), "member relays", None);
        Some(Box::pin(n0_future::stream::iter(Some(Ok(item)))))
    }
}

/// Whether the node uses number 0's relays and address lookup.
#[derive(Debug, Clone, Copy)]
pub(crate) struct N0Policy {
    /// `n0_services` as configured (default true).
    pub(crate) enabled: bool,
    /// Whether it was given rather than defaulted.
    pub(crate) given: bool,
}

impl N0Policy {
    /// With a member relay, n0 is used only when asked for (D2.5).
    pub(crate) fn uses_n0(self, member_relays: bool) -> bool {
        self.enabled && (self.given || !member_relays)
    }
}

/// Keeps the endpoint's relay map, its pins and its address lookup in step
/// with the members' relay reports: at start, whenever a report arrives,
/// and every minute.
pub(crate) async fn keep_map(
    endpoint: Endpoint,
    registry: NodeRegistry,
    pins: Pins,
    lookup: MemoryLookup,
    relay_lookup: RelayLookup,
    n0: N0Policy,
    health: crate::health::SharedTracker,
) {
    let events = match registry.relay_report_events().await {
        Ok(events) => events,
        Err(e) => {
            tracing::error!(error = %e, "cannot watch for relay reports");
            return;
        }
    };
    let mut events = std::pin::pin!(events);
    let mut interval = tokio::time::interval(REFRESH_INTERVAL);
    let mut current: BTreeMap<String, RelayConfig> = BTreeMap::new();
    let mut n0_lookup = false;
    let mut warned = false;
    let started = Instant::now();
    loop {
        match member_relays(&registry).await {
            Ok(relays) => {
                pins.set(relays.pins.clone());
                relay_lookup.set(
                    relays
                        .configs
                        .values()
                        .map(|config| config.url.clone())
                        .collect(),
                );
                // Every member's relay stays in the map, but only one that
                // may serve now makes n0's unnecessary.
                let serving = {
                    let tracker = health.lock().expect("tracker lock is not poisoned");
                    relays.nodes.iter().any(|node| {
                        tracker.liveness(*node) != Liveness::Dead && !tracker.is_asleep(*node)
                    })
                };
                let use_n0 = n0.uses_n0(serving);
                let mut desired = relays.configs.clone();
                if use_n0 {
                    for config in iroh::endpoint::default_relay_mode()
                        .relay_map()
                        .relays::<Vec<_>>()
                    {
                        desired.insert(config.url.to_string(), (*config).clone());
                    }
                }
                apply_map(&endpoint, &mut current, desired).await;
                if use_n0 != n0_lookup {
                    match set_n0_lookup(&endpoint, &lookup, &relay_lookup, use_n0) {
                        Ok(()) => n0_lookup = use_n0,
                        Err(e) => {
                            tracing::warn!(error = %e, "could not switch n0's address lookup")
                        }
                    }
                }
                // A joining node learns the relays with its first sync.
                if relays.configs.is_empty()
                    && !use_n0
                    && !warned
                    && started.elapsed() >= WARN_AFTER
                {
                    tracing::warn!("{NO_MEMBER_RELAY}");
                    warned = true;
                }
            }
            Err(e) => tracing::warn!(error = %e, "could not read the member relays"),
        }
        tokio::select! {
            _ = interval.tick() => {}
            event = events.next() => if event.is_none() {
                return;
            },
        }
    }
}

/// Makes the endpoint's relay map `desired`, changing only what differs.
async fn apply_map(
    endpoint: &Endpoint,
    current: &mut BTreeMap<String, RelayConfig>,
    desired: BTreeMap<String, RelayConfig>,
) {
    for (url, config) in current.iter() {
        if !desired.contains_key(url) {
            tracing::info!(relay = %url, "relay left the relay map");
            endpoint.remove_relay(&config.url).await;
        }
    }
    for (url, config) in &desired {
        if current.get(url) != Some(config) {
            tracing::info!(relay = %url, "relay in the relay map");
            endpoint
                .insert_relay(config.url.clone(), Arc::new(config.clone()))
                .await;
        }
    }
    *current = desired;
}

/// Adds n0's address lookup to the endpoint, or leaves only the members'.
fn set_n0_lookup(
    endpoint: &Endpoint,
    lookup: &MemoryLookup,
    relay_lookup: &RelayLookup,
    on: bool,
) -> anyhow::Result<()> {
    use iroh::address_lookup::{
        AddressLookupBuilder, DnsAddressLookup, PkarrPublisher, PkarrResolver,
    };
    let services = endpoint.address_lookup()?;
    services.clear();
    services.add(lookup.clone());
    services.add(relay_lookup.clone());
    if on {
        services.add(PkarrPublisher::n0_dns().into_address_lookup(endpoint)?);
        services.add(PkarrResolver::n0_dns().into_address_lookup(endpoint)?);
        services.add(DnsAddressLookup::n0_dns().into_address_lookup(endpoint)?);
    }
    Ok(())
}

// ------------------------------------------------------- running a relay

/// Admits only members of the cluster to the relay (S4 question 5).
#[derive(Debug, Clone)]
struct MembersOnly<M>(M);

impl<M: Members> AccessControl for MembersOnly<M> {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let id = request.endpoint_id();
        match self.0.is_member(id).await {
            Ok(true) => {
                tracing::debug!(client = %id, "relay admitted a member");
                Access::Allow
            }
            Ok(false) => {
                tracing::info!(client = %id, "relay refused a node that is no member");
                Access::Deny {
                    reason: Some("not a member of the cluster".into()),
                }
            }
            Err(e) => {
                tracing::warn!(client = %id, error = %e, "relay could not check a client");
                Access::Deny { reason: None }
            }
        }
    }
}

/// The relay this node runs.
pub(crate) struct MemberRelay {
    server: Server,
    pub(crate) report: RelayReport,
}

impl MemberRelay {
    pub(crate) async fn shutdown(self) {
        if let Err(e) = self.server.shutdown().await {
            tracing::debug!(error = %e, "the relay did not shut down cleanly");
        }
    }
}

/// Whether an address is reachable from the internet: not private,
/// loopback, link-local, shared (CGNAT), documentation or unique local.
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_multicast()
                || (a == 100 && (64..128).contains(&b))
                || a == 0
                || a >= 240)
        }
        IpAddr::V6(ip) => {
            let first = ip.segments()[0];
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || first == 0x2001 && ip.segments()[1] == 0x0db8)
        }
    }
}

/// The address the relay is announced at: the first public one the node
/// reports, an IPv4 one if there is any, as more members reach it; when
/// forced, else its first IPv4 address that is not loopback or link-local.
pub(crate) fn relay_address(addrs: &[SocketAddr], forced: bool) -> Option<IpAddr> {
    let ips: Vec<IpAddr> = addrs.iter().map(|addr| addr.ip()).collect();
    let public = |v4: bool| {
        ips.iter()
            .copied()
            .find(|ip| ip.is_ipv4() == v4 && is_public(*ip))
    };
    if let Some(ip) = public(true).or_else(|| public(false)) {
        return Some(ip);
    }
    if !forced {
        return None;
    }
    ips.into_iter().find(|ip| match ip {
        IpAddr::V4(ip) => !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified(),
        IpAddr::V6(_) => false,
    })
}

/// A self-signed certificate for `ip` and its SHA-256 fingerprint.
fn self_signed(ip: IpAddr) -> anyhow::Result<(rustls::ServerConfig, [u8; 32])> {
    let cert = rcgen::generate_simple_self_signed(vec![ip.to_string()])?;
    let der = cert.cert.der().clone();
    let print = fingerprint(&der);
    let key = rustls::pki_types::PrivateKeyDer::from(rustls::pki_types::PrivatePkcs8KeyDer::from(
        cert.signing_key.serialize_der(),
    ));
    let config = rustls::ServerConfig::builder_with_provider(iroh_relay::tls::default_provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![der], key)?;
    Ok((config, print))
}

/// Starts a relay for the members, announced at `ip`: HTTPS on TCP `port`,
/// QUIC address discovery on UDP `port + 1`, and the plain HTTP server
/// iroh-relay needs besides HTTPS on loopback only.
pub(crate) async fn spawn<M: Members>(
    node_id: PublicKey,
    ip: IpAddr,
    port: u16,
    members: M,
) -> anyhow::Result<MemberRelay> {
    let quic_port = port
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("no port above {port} for QUIC address discovery"))?;
    let any: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let (server_config, cert_fingerprint) = self_signed(ip)?;
    let mut relay = ServerRelay::new(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0));
    relay.key_cache_capacity = Some(1024);
    relay.access = Arc::new(MembersOnly(members));
    relay.tls = Some(TlsConfig::new(
        SocketAddr::new(any, port),
        CertConfig::Manual { server_config },
    ));
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    config.quic = Some(QuicConfig::new(SocketAddr::new(any, quic_port)));
    let server = Server::spawn(config).await?;
    let url = format!("https://{}", SocketAddr::new(ip, port));
    let url: RelayUrl = url.parse()?;
    Ok(MemberRelay {
        server,
        report: RelayReport {
            node_id: *node_id.as_bytes(),
            url: url.to_string(),
            quic_port,
            cert_fingerprint,
        },
    })
}

/// How often [`keep`] looks at the node's addresses.
const ADDRESS_CHECK: Duration = Duration::from_secs(15);

/// Runs the member relay while this node reports a public address or
/// `forced` is set (D2.5), and reports it once it may serve. When the
/// address changes, the relay starts again at the new one; without an
/// address the node takes its report back. An address counts as changed
/// once two checks in a row see the change. Runs until `stop` resolves.
pub(crate) async fn keep(
    forced: bool,
    addresses: impl Fn() -> Vec<SocketAddr>,
    port: u16,
    registry: NodeRegistry,
    topics: Topics,
    stop: impl Future<Output = ()>,
) {
    let mut stop = std::pin::pin!(stop);
    let mut running: Option<(IpAddr, MemberRelay)> = None;
    // Dropping it stops the announcement.
    let mut announcing = tokio::task::JoinSet::new();
    let mut seen: Option<Option<IpAddr>> = None;
    let mut checks = tokio::time::interval(ADDRESS_CHECK);
    loop {
        tokio::select! {
            _ = checks.tick() => {}
            () = &mut stop => break,
        }
        let wanted = relay_address(&addresses(), forced);
        let settled = seen.is_none_or(|seen| seen == wanted);
        let first = seen.replace(wanted).is_none();
        if !settled || (!first && running.as_ref().map(|(ip, _)| *ip) == wanted) {
            continue;
        }
        announcing.shutdown().await;
        if let Some((ip, relay)) = running.take() {
            tracing::info!(%ip, "this node's address changed; stopping its relay");
            relay.shutdown().await;
        }
        let Some(ip) = wanted else {
            if first && forced {
                tracing::warn!("relay = true, but this node reports no address to run a relay at");
            }
            if let Err(e) = registry.withdraw_relay().await {
                tracing::warn!(error = %e, "could not take back this node's relay report");
            }
            continue;
        };
        let own = match registry.own_id() {
            Ok(own) => own,
            Err(e) => {
                tracing::error!(error = %e, "this node has no id to run a relay with");
                return;
            }
        };
        match spawn(own, ip, port, registry.clone()).await {
            Ok(relay) => {
                announcing.spawn(announce(
                    relay.report.clone(),
                    forced,
                    registry.clone(),
                    topics.clone(),
                ));
                running = Some((ip, relay));
            }
            // The next check tries again.
            Err(e) => tracing::warn!(error = %e, "could not start the member relay"),
        }
    }
    if let Some((_, relay)) = running {
        relay.shutdown().await;
    }
}

/// Reports the relay once it may serve: at once when forced, else when
/// another member confirmed it reached it. Asks the members again every
/// 30 s until one does.
pub(crate) async fn announce(
    relay: RelayReport,
    forced: bool,
    registry: NodeRegistry,
    topics: Topics,
) {
    if !forced {
        let mut confirmations = topics.subscribe(Topic::Topology);
        let probe = TopologyMessage::RelayProbe {
            url: relay.url.clone(),
            quic_port: relay.quic_port,
            cert_fingerprint: relay.cert_fingerprint,
        };
        'confirmed: loop {
            if let Err(e) = topics.broadcast(Topic::Topology, probe.to_bytes()).await {
                tracing::debug!(error = %e, "could not ask the members to confirm the relay");
            }
            let deadline = tokio::time::Instant::now() + PROBE_INTERVAL;
            loop {
                let received = match tokio::time::timeout_at(deadline, confirmations.recv()).await {
                    Err(_) => break,
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(_)) => return,
                    Ok(Ok(received)) => received,
                };
                let (sender, payload) = received;
                if let Ok(TopologyMessage::RelayReachable { node, url }) =
                    TopologyMessage::from_bytes(&payload)
                    && node == relay.node_id
                    && url == relay.url
                {
                    tracing::info!(%sender, "a member reached this node's relay");
                    break 'confirmed;
                }
            }
        }
    }
    match registry.report_relay(&relay).await {
        Ok(()) => tracing::info!(url = %relay.url, "running a relay for the members"),
        Err(e) => tracing::error!(error = %e, "could not report the relay"),
    }
}

/// Tries the relays other members ask to have confirmed, and confirms those
/// it reaches on `orchester/topology`.
pub(crate) async fn confirm_probes(topics: Topics, key: SecretKey) {
    let mut probes = topics.subscribe(Topic::Topology);
    let mut tried: HashMap<PublicKey, Instant> = HashMap::new();
    loop {
        let (sender, payload) = match probes.recv().await {
            Ok(received) => received,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => return,
        };
        let Ok(TopologyMessage::RelayProbe {
            url,
            quic_port,
            cert_fingerprint,
        }) = TopologyMessage::from_bytes(&payload)
        else {
            continue;
        };
        let now = Instant::now();
        if tried
            .get(&sender)
            .is_some_and(|last| now.duration_since(*last) < PROBE_EVERY)
        {
            continue;
        }
        tried.insert(sender, now);
        let report = RelayReport {
            node_id: *sender.as_bytes(),
            url,
            quic_port,
            cert_fingerprint,
        };
        let topics = topics.clone();
        let key = key.clone();
        tokio::spawn(async move {
            match reach(&report, key).await {
                Ok(()) => {
                    let confirmed = TopologyMessage::RelayReachable {
                        node: report.node_id,
                        url: report.url.clone(),
                    };
                    if let Err(e) = topics
                        .broadcast(Topic::Topology, confirmed.to_bytes())
                        .await
                    {
                        tracing::debug!(error = %e, "could not confirm a relay");
                    }
                }
                Err(e) => {
                    tracing::info!(node = %sender, url = %report.url, error = %e, "could not reach a member's relay")
                }
            }
        });
    }
}

/// Whether this node gets the relay as its home relay: HTTPS with the
/// pinned certificate and QUIC address discovery both work (S4).
async fn reach(report: &RelayReport, key: SecretKey) -> anyhow::Result<()> {
    let relays = MemberRelays::from_reports(std::slice::from_ref(report));
    anyhow::ensure!(!relays.configs.is_empty(), "the relay URL has no address");
    let pins = Pins::default();
    pins.set(relays.pins.clone());
    let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(key)
        .relay_mode(iroh::RelayMode::Custom(relays.map()))
        .ca_tls_config(pins.ca_tls_config())
        .bind()
        .await?;
    let online = tokio::time::timeout(PROBE_TIMEOUT, endpoint.online()).await;
    endpoint.close().await;
    online.map_err(|_| anyhow::anyhow!("no relay connection within {PROBE_TIMEOUT:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::join::{JoinClaims, JoinToken};
    use crate::signed::tests::root_key;
    use crate::test_support::test_node;

    fn report(key: &SecretKey, host: &str) -> RelayReport {
        RelayReport {
            node_id: *key.public().as_bytes(),
            url: format!("https://{host}:11204/"),
            quic_port: 11205,
            cert_fingerprint: fingerprint(host.as_bytes()),
        }
    }

    #[tokio::test]
    async fn the_relay_map_lists_member_relays_only() {
        let root = root_key();
        let a = test_node().await;
        let cluster_id = a.found(&root);
        let registry = a.registry().await;
        let admit = |id: PublicKey| {
            JoinToken::sign(
                &root,
                &JoinClaims::new(cluster_id, id, Duration::from_secs(60)),
            )
        };
        let b = SecretKey::generate();
        let forged = SecretKey::generate();
        let stranger = SecretKey::generate();
        registry
            .admit(b.public(), &admit(b.public()))
            .await
            .unwrap();
        registry
            .admit(forged.public(), &admit(forged.public()))
            .await
            .unwrap();

        // A member's own report, another member's own report, a stranger's
        // own report, and a report about a member written by another node.
        registry
            .report_relay(&report(&a.key, "203.0.113.1"))
            .await
            .unwrap();
        registry
            .report_relay_as(&a.docs, &b, &report(&b, "203.0.113.2"))
            .await
            .unwrap();
        registry
            .report_relay_as(&a.docs, &stranger, &report(&stranger, "203.0.113.3"))
            .await
            .unwrap();
        registry
            .report_relay_as(&a.docs, &a.key, &report(&forged, "203.0.113.4"))
            .await
            .unwrap();

        let relays = member_relays(&registry).await.unwrap();

        let urls: Vec<String> = relays
            .map()
            .urls::<Vec<RelayUrl>>()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            urls,
            vec!["https://203.0.113.1:11204/", "https://203.0.113.2:11204/"]
        );
        let pinned: BTreeSet<IpAddr> = relays.pins.iter().map(|(ip, _)| *ip).collect();
        assert_eq!(
            pinned,
            BTreeSet::from([
                "203.0.113.1".parse().unwrap(),
                "203.0.113.2".parse().unwrap()
            ])
        );
        let quic: Vec<Option<u16>> = relays
            .configs
            .values()
            .map(|config| config.quic.as_ref().map(|quic| quic.port))
            .collect();
        assert_eq!(quic, vec![Some(11205), Some(11205)]);
    }

    /// An endpoint that reaches others only through the member relays.
    async fn relay_only(key: SecretKey, relays: &MemberRelays) -> Endpoint {
        let pins = Pins::default();
        pins.set(relays.pins.clone());
        Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(key)
            .alpns(vec![b"test".to_vec()])
            .relay_mode(iroh::RelayMode::Custom(relays.map()))
            .ca_tls_config(pins.ca_tls_config())
            .clear_ip_transports()
            .bind()
            .await
            .unwrap()
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[tokio::test]
    async fn members_reach_each_other_through_a_member_relay_and_strangers_do_not() {
        let root = root_key();
        let a = test_node().await;
        let cluster_id = a.found(&root);
        let registry = a.registry().await;
        let (b, c, stranger) = (
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate(),
        );
        for key in [&b, &c] {
            let token = JoinToken::sign(
                &root,
                &JoinClaims::new(cluster_id, key.public(), Duration::from_secs(60)),
            );
            registry.admit(key.public(), &token).await.unwrap();
        }
        let member_relay = spawn(
            a.id(),
            Ipv4Addr::LOCALHOST.into(),
            free_port(),
            registry.clone(),
        )
        .await
        .unwrap();
        let relays = MemberRelays::from_reports(std::slice::from_ref(&member_relay.report));
        let url: RelayUrl = member_relay.report.url.parse().unwrap();

        let b = relay_only(b, &relays).await;
        tokio::time::timeout(Duration::from_secs(10), b.online())
            .await
            .expect("a member gets the member relay as its home relay");
        let accept = b.clone();
        tokio::spawn(async move {
            while let Some(incoming) = accept.accept().await {
                if let Ok(connection) = incoming.await {
                    tokio::spawn(async move { connection.closed().await });
                }
            }
        });
        let target = iroh::EndpointAddr::new(b.id()).with_relay_url(url);
        let c = relay_only(c, &relays).await;
        let connection =
            tokio::time::timeout(Duration::from_secs(10), c.connect(target.clone(), b"test"))
                .await
                .expect("a member reaches another through the relay in time")
                .unwrap();
        assert_eq!(connection.remote_id(), b.id());

        let stranger = relay_only(stranger, &relays).await;
        let refused = tokio::time::timeout(
            Duration::from_secs(3),
            stranger.connect(target.clone(), b"test"),
        )
        .await;
        assert!(
            !matches!(refused, Ok(Ok(_))),
            "a stranger got through the member relay"
        );

        // A relay whose certificate is not the pinned one is not used.
        let mut wrong = MemberRelays::from_reports(std::slice::from_ref(&member_relay.report));
        wrong.pins = wrong.pins.iter().map(|(ip, _)| (*ip, [0; 32])).collect();
        let d = SecretKey::generate();
        let token = JoinToken::sign(
            &root,
            &JoinClaims::new(cluster_id, d.public(), Duration::from_secs(60)),
        );
        registry.admit(d.public(), &token).await.unwrap();
        let d = relay_only(d, &wrong).await;
        let refused =
            tokio::time::timeout(Duration::from_secs(3), d.connect(target, b"test")).await;
        assert!(
            !matches!(refused, Ok(Ok(_))),
            "a relay with another certificate was used"
        );

        member_relay.shutdown().await;
    }

    #[test]
    fn private_and_shared_addresses_are_not_public() {
        for ip in [
            "10.1.2.3",
            "192.168.1.1",
            "172.16.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "fd00::1",
            "fe80::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "2a01:4f8::1"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        let addrs: Vec<SocketAddr> = vec!["10.0.0.2:1".parse().unwrap()];
        assert_eq!(relay_address(&addrs, false), None);
        assert_eq!(
            relay_address(&addrs, true),
            Some("10.0.0.2".parse().unwrap())
        );
    }

    #[test]
    fn n0_is_the_default_only_without_a_member_relay() {
        let default = N0Policy {
            enabled: true,
            given: false,
        };
        assert!(default.uses_n0(false));
        assert!(!default.uses_n0(true));
        let given = N0Policy {
            enabled: true,
            given: true,
        };
        assert!(given.uses_n0(true));
        let off = N0Policy {
            enabled: false,
            given: true,
        };
        assert!(!off.uses_n0(false));
    }
}
