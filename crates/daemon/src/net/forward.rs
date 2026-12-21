//! The iroh path (D6.3, Q12's fallback): IP packets (IPv4, and IPv6 since
//! D6.9) that the kernel routes to `orch0` travel as QUIC datagrams to the node whose subnet holds their
//! destination, which writes them to its own `orch0`.
//!
//! A datagram is one hop byte (0 here; D6.8 uses it) and the packet.

use bytes::Bytes;
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, PublicKey};
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use types::BoxFuture;

/// The overlay's protocol, behind the membership gate.
pub(crate) const ALPN: &[u8] = b"orchester/net/0";

/// The largest packet read from the device.
const MAX_PACKET: usize = 65_536;

/// Packets waiting per peer while its connection is made.
const QUEUE: usize = 256;

/// How long a connection may take before its packets are dropped.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a failed connection is not tried again.
const RETRY_AFTER: Duration = Duration::from_secs(1);

/// A device that carries whole IP packets: `orch0`, or a fake in tests.
pub(crate) trait PacketDevice: Send + Sync + 'static {
    /// The next packet the kernel sends into the device.
    fn read(&self) -> BoxFuture<'_, std::io::Result<Vec<u8>>>;
    /// Hands a packet to the kernel.
    fn write<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, std::io::Result<()>>;
}

/// `orch0`, attached by its name: the helper made it for this user
/// (D6.2), so attaching needs no privileges.
pub(crate) struct TunDevice(tun_rs::AsyncDevice);

impl TunDevice {
    pub(crate) fn open() -> std::io::Result<Self> {
        let device = tun_rs::DeviceBuilder::new()
            .name(helper::net::TUN)
            .multi_queue(false)
            .packet_information(false)
            .inherit_enable_state()
            .build_async()?;
        Ok(Self(device))
    }
}

impl PacketDevice for TunDevice {
    fn read(&self) -> BoxFuture<'_, std::io::Result<Vec<u8>>> {
        Box::pin(async move {
            let mut buffer = vec![0; MAX_PACKET];
            let read = self.0.recv(&mut buffer).await?;
            buffer.truncate(read);
            Ok(buffer)
        })
    }

    fn write<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, std::io::Result<()>> {
        Box::pin(async move { self.0.send(packet).await.map(|_| ()) })
    }
}

/// Where a packet goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// Into this node's subnet.
    Local,
    /// To the node that owns the destination's subnet.
    Node(PublicKey),
    /// Nowhere: no member owns the destination's subnet.
    Drop,
}

/// Where a packet for `dst` goes, by the members' subnets.
#[cfg(test)]
pub(crate) fn route(
    dst: Ipv4Addr,
    subnets: &BTreeMap<PublicKey, [u8; 3]>,
    own: PublicKey,
) -> Route {
    // The prefix does not matter for IPv4.
    route_to(IpAddr::V4(dst), subnets, own, Ipv6Addr::UNSPECIFIED)
}

/// [`route`] for IPv4 and IPv6 (D6.9): an IPv6 destination goes to the
/// node whose /64 in the cluster's prefix `v6_prefix` holds it.
pub(crate) fn route_to(
    dst: IpAddr,
    subnets: &BTreeMap<PublicKey, [u8; 3]>,
    own: PublicKey,
    v6_prefix: Ipv6Addr,
) -> Route {
    match subnets
        .iter()
        .find(|(_, subnet)| in_subnet(dst, **subnet, v6_prefix))
    {
        Some((node, _)) if *node == own => Route::Local,
        Some((node, _)) => Route::Node(*node),
        None => Route::Drop,
    }
}

/// The source and destination of an IPv4 or IPv6 packet.
fn packet_addresses(packet: &[u8]) -> Option<(IpAddr, IpAddr)> {
    match packet.first()? >> 4 {
        4 if packet.len() >= 20 => {
            let src = Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]);
            let dst = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
            Some((src.into(), dst.into()))
        }
        6 if packet.len() >= 40 => {
            let src: [u8; 16] = packet[8..24].try_into().ok()?;
            let dst: [u8; 16] = packet[24..40].try_into().ok()?;
            Some((Ipv6Addr::from(src).into(), Ipv6Addr::from(dst).into()))
        }
        _ => None,
    }
}

/// Whether `address` lies in the /24 `subnet`, or for IPv6 in its /64
/// counterpart in the cluster's prefix.
fn in_subnet(address: IpAddr, subnet: [u8; 3], v6_prefix: Ipv6Addr) -> bool {
    match address {
        IpAddr::V4(address) => address.octets()[..3] == subnet,
        IpAddr::V6(address) => super::v6::node_subnet(v6_prefix, subnet).contains(&address),
    }
}

/// What the forwarder dropped, by reason.
#[derive(Debug, Default)]
pub(crate) struct Dropped {
    /// No member owns the destination, or it is not an IP packet.
    pub(crate) unroutable: AtomicU64,
    /// Larger than the connection's largest datagram.
    pub(crate) too_large: AtomicU64,
    /// No connection to the peer, or its queue was full.
    pub(crate) unreachable: AtomicU64,
    /// Received with a source outside the sender's subnet or a destination
    /// outside ours, or an unknown hop byte.
    pub(crate) refused: AtomicU64,
}

/// Moves packets between `orch0` and the other members.
#[derive(Clone)]
pub(crate) struct Forwarder {
    inner: Arc<Inner>,
}

struct Inner {
    endpoint: Endpoint,
    /// The cluster's IPv6 prefix (D6.9).
    v6_prefix: Ipv6Addr,
    own: PublicKey,
    device: Arc<dyn PacketDevice>,
    subnets: watch::Receiver<BTreeMap<PublicKey, [u8; 3]>>,
    peers: Mutex<HashMap<PublicKey, mpsc::Sender<Bytes>>>,
    dropped: Dropped,
    /// Per peer: bytes sent and received, and the connection to it
    /// (D6.7's relay warning asks it which path it takes).
    traffic: Mutex<HashMap<PublicKey, Traffic>>,
}

/// What the forwarder knows about the traffic to one peer.
#[derive(Default)]
struct Traffic {
    bytes: u64,
    connection: Option<Connection>,
}

impl std::fmt::Debug for Forwarder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Forwarder")
            .field("own", &self.inner.own)
            .field("dropped", &self.inner.dropped)
            .finish_non_exhaustive()
    }
}

impl Forwarder {
    pub(crate) fn new(
        endpoint: Endpoint,
        device: Arc<dyn PacketDevice>,
        subnets: watch::Receiver<BTreeMap<PublicKey, [u8; 3]>>,
        v6_prefix: Ipv6Addr,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                v6_prefix,
                own: endpoint.id(),
                endpoint,
                device,
                subnets,
                peers: Mutex::new(HashMap::new()),
                dropped: Dropped::default(),
                traffic: Mutex::new(HashMap::new()),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn dropped(&self) -> &Dropped {
        &self.inner.dropped
    }

    /// Per peer: the bytes sent and received so far, and whether its
    /// connection goes through a relay now.
    pub(crate) fn traffic(&self) -> Vec<(PublicKey, u64, bool)> {
        let traffic = self.inner.traffic.lock().expect("traffic lock");
        traffic
            .iter()
            .map(|(peer, traffic)| {
                let relayed = traffic.connection.as_ref().is_some_and(|connection| {
                    connection.close_reason().is_none()
                        && connection
                            .paths()
                            .iter()
                            .any(|path| path.is_selected() && path.is_relay())
                });
                (*peer, traffic.bytes, relayed)
            })
            .collect()
    }

    /// Reads packets from the device and sends each to its node, until
    /// the device fails.
    pub(crate) async fn run(self) {
        loop {
            match self.inner.device.read().await {
                Ok(packet) => self.send(packet),
                Err(e) => {
                    tracing::warn!(error = %e, "the overlay device failed; the iroh path stops");
                    return;
                }
            }
        }
    }

    /// Routes one packet the kernel sent into the device.
    fn send(&self, packet: Vec<u8>) {
        let inner = &self.inner;
        let peer = match packet_addresses(&packet) {
            Some((_, dst)) => route_to(dst, &inner.subnets.borrow(), inner.own, inner.v6_prefix),
            None => Route::Drop,
        };
        let Route::Node(peer) = peer else {
            // `Local` cannot come from the device: the kernel delivers
            // those itself.
            inner.dropped.unroutable.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let mut datagram = Vec::with_capacity(packet.len() + 1);
        datagram.push(0);
        datagram.extend_from_slice(&packet);
        let mut peers = inner.peers.lock().expect("peers lock is not poisoned");
        let queue = peers.entry(peer).or_insert_with(|| {
            let (queue, queued) = mpsc::channel(QUEUE);
            tokio::spawn(send_to_peer(inner.clone(), peer, queued));
            queue
        });
        if queue.try_send(Bytes::from(datagram)).is_err() {
            inner.dropped.unreachable.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Checks a datagram `from` sent: the packet it carries, if this node
    /// takes it.
    fn accept<'a>(&self, from: PublicKey, datagram: &'a [u8]) -> Option<&'a [u8]> {
        let inner = &self.inner;
        let accepted = (|| {
            let (&hop, packet) = datagram.split_first()?;
            if hop != 0 {
                return None;
            }
            let (src, dst) = packet_addresses(packet)?;
            let subnets = inner.subnets.borrow();
            let theirs = subnets.get(&from)?;
            let ours = subnets.get(&inner.own)?;
            (in_subnet(src, *theirs, inner.v6_prefix) && in_subnet(dst, *ours, inner.v6_prefix))
                .then_some(packet)
        })();
        if accepted.is_none() {
            inner.dropped.refused.fetch_add(1, Ordering::Relaxed);
        }
        accepted
    }

    /// Writes the packets a peer sends on `connection` to the device.
    async fn serve(&self, connection: Connection) {
        let from = connection.remote_id();
        self.inner.connected(from, &connection, false);
        while let Ok(datagram) = connection.read_datagram().await {
            self.inner.count(from, datagram.len());
            if let Some(packet) = self.accept(from, &datagram)
                && let Err(e) = self.inner.device.write(packet).await
            {
                tracing::debug!(error = %e, "could not write a packet to the overlay device");
            }
        }
    }
}

impl Inner {
    /// Adds `bytes` to the traffic of `peer`.
    fn count(&self, peer: PublicKey, bytes: usize) {
        let mut traffic = self.traffic.lock().expect("traffic lock");
        traffic.entry(peer).or_default().bytes += bytes as u64;
    }

    /// Remembers a connection to `peer`: the one this node made always,
    /// one the peer made while there is no open one.
    fn connected(&self, peer: PublicKey, connection: &Connection, outgoing: bool) {
        let mut traffic = self.traffic.lock().expect("traffic lock");
        let known = &mut traffic.entry(peer).or_default().connection;
        if outgoing
            || known
                .as_ref()
                .is_none_or(|known| known.close_reason().is_some())
        {
            *known = Some(connection.clone());
        }
    }
}

/// Sends the packets queued for `peer` on one connection, made when the
/// first packet comes and again after it closes.
async fn send_to_peer(inner: Arc<Inner>, peer: PublicKey, mut queue: mpsc::Receiver<Bytes>) {
    let mut connection: Option<Connection> = None;
    let mut failed_at: Option<Instant> = None;
    while let Some(datagram) = queue.recv().await {
        if connection
            .as_ref()
            .is_none_or(|connection| connection.close_reason().is_some())
        {
            connection = None;
            if failed_at.is_some_and(|at| at.elapsed() < RETRY_AFTER) {
                inner.dropped.unreachable.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            match tokio::time::timeout(CONNECT_TIMEOUT, inner.endpoint.connect(peer, ALPN)).await {
                Ok(Ok(made)) => {
                    failed_at = None;
                    inner.connected(peer, &made, true);
                    connection = Some(made);
                }
                Ok(Err(e)) => {
                    tracing::debug!(%peer, error = %e, "could not reach a peer on the iroh path");
                    failed_at = Some(Instant::now());
                }
                Err(_) => {
                    tracing::debug!(%peer, "timed out reaching a peer on the iroh path");
                    failed_at = Some(Instant::now());
                }
            }
        }
        let Some(open) = &connection else {
            inner.dropped.unreachable.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if open
            .max_datagram_size()
            .is_none_or(|max| datagram.len() > max)
        {
            inner.dropped.too_large.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let len = datagram.len();
        match open.send_datagram(datagram) {
            Ok(()) => inner.count(peer, len),
            Err(e) => {
                tracing::debug!(%peer, error = %e, "could not send a datagram");
                inner.dropped.unreachable.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// The overlay's protocol handler: it serves once the forwarder runs, and
/// closes connections before.
#[derive(Debug, Clone, Default)]
pub(crate) struct NetProtocol {
    pub(crate) forwarder: Arc<OnceLock<Forwarder>>,
}

impl ProtocolHandler for NetProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        match self.forwarder.get() {
            Some(forwarder) => forwarder.serve(connection).await,
            None => connection.close(1u32.into(), b"no overlay network on this node"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::address_lookup::MemoryLookup;
    use iroh::protocol::Router;

    fn key(seed: u8) -> PublicKey {
        iroh::SecretKey::from_bytes(&[seed; 32]).public()
    }

    /// The cluster's IPv6 prefix in these tests.
    const PREFIX: Ipv6Addr = Ipv6Addr::new(0xfd12, 0x3456, 0x789a, 0, 0, 0, 0, 0);

    /// An IPv6 packet from `src` to `dst` carrying `payload`.
    fn packet_v6(src: Ipv6Addr, dst: Ipv6Addr, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x60, 0, 0, 0];
        packet.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        packet.extend_from_slice(&[17, 64]);
        packet.extend_from_slice(&src.octets());
        packet.extend_from_slice(&dst.octets());
        packet.extend_from_slice(payload);
        packet
    }

    /// An IPv4 packet from `src` to `dst` carrying `payload`.
    fn packet(src: [u8; 4], dst: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x45, 0, 0, 0, 0, 0, 0, 0, 64, 17, 0, 0];
        packet.extend_from_slice(&src);
        packet.extend_from_slice(&dst);
        let length = (packet.len() + payload.len()) as u16;
        packet[2..4].copy_from_slice(&length.to_be_bytes());
        packet.extend_from_slice(payload);
        packet
    }

    #[test]
    fn routes_by_subnet_and_drops_unknown_destinations() {
        let (own, other) = (key(1), key(2));
        let subnets = BTreeMap::from([(own, [10, 213, 1]), (other, [10, 213, 2])]);

        assert_eq!(
            route(Ipv4Addr::new(10, 213, 1, 5), &subnets, own),
            Route::Local
        );
        assert_eq!(
            route(Ipv4Addr::new(10, 213, 2, 7), &subnets, own),
            Route::Node(other)
        );
        assert_eq!(
            route(Ipv4Addr::new(10, 213, 3, 7), &subnets, own),
            Route::Drop
        );
        assert_eq!(
            route(Ipv4Addr::new(192, 168, 2, 7), &subnets, own),
            Route::Drop
        );
    }

    /// A device whose kernel side is a pair of channels.
    struct FakeDevice {
        from_kernel: tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>,
        to_kernel: mpsc::Sender<Vec<u8>>,
    }

    /// The test's side of a fake device: what it sends in, what comes out.
    struct Kernel {
        send: mpsc::Sender<Vec<u8>>,
        received: mpsc::Receiver<Vec<u8>>,
    }

    fn fake_device() -> (Arc<dyn PacketDevice>, Kernel) {
        let (send, from_kernel) = mpsc::channel(16);
        let (to_kernel, received) = mpsc::channel(16);
        let device = FakeDevice {
            from_kernel: tokio::sync::Mutex::new(from_kernel),
            to_kernel,
        };
        (Arc::new(device), Kernel { send, received })
    }

    impl PacketDevice for FakeDevice {
        fn read(&self) -> BoxFuture<'_, std::io::Result<Vec<u8>>> {
            Box::pin(async move {
                self.from_kernel
                    .lock()
                    .await
                    .recv()
                    .await
                    .ok_or_else(|| std::io::Error::other("closed"))
            })
        }

        fn write<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, std::io::Result<()>> {
            Box::pin(async move {
                self.to_kernel
                    .send(packet.to_vec())
                    .await
                    .map_err(|_| std::io::Error::other("closed"))
            })
        }
    }

    /// A node of the overlay: an endpoint with a forwarder on a fake device.
    struct TestNode {
        router: Router,
        forwarder: Forwarder,
        kernel: Kernel,
    }

    async fn nodes(count: usize) -> Vec<TestNode> {
        let lookup = MemoryLookup::new();
        let mut endpoints = Vec::new();
        for _ in 0..count {
            let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal)
                .relay_mode(iroh::RelayMode::Disabled)
                .address_lookup(lookup.clone())
                .bind()
                .await
                .unwrap();
            lookup.set_endpoint_info(endpoint.addr());
            endpoints.push(endpoint);
        }
        let subnets: BTreeMap<PublicKey, [u8; 3]> = endpoints
            .iter()
            .enumerate()
            .map(|(i, endpoint)| (endpoint.id(), [10, 213, i as u8 + 1]))
            .collect();
        // The map stays readable after its sender is gone.
        let (_, subnets) = watch::channel(subnets);
        let mut nodes = Vec::new();
        for endpoint in endpoints {
            let (device, kernel) = fake_device();
            let forwarder = Forwarder::new(endpoint.clone(), device, subnets.clone(), PREFIX);
            let protocol = NetProtocol::default();
            protocol.forwarder.set(forwarder.clone()).unwrap();
            let router = Router::builder(endpoint).accept(ALPN, protocol).spawn();
            tokio::spawn(forwarder.clone().run());
            nodes.push(TestNode {
                router,
                forwarder,
                kernel,
            });
        }
        nodes
    }

    async fn next(kernel: &mut Kernel) -> Option<Vec<u8>> {
        tokio::time::timeout(Duration::from_secs(5), kernel.received.recv())
            .await
            .ok()
            .flatten()
    }

    #[tokio::test]
    async fn a_packet_crosses_two_nodes() {
        let mut nodes = nodes(2).await;
        let sent = packet([10, 213, 1, 5], [10, 213, 2, 7], b"hello");

        nodes[0].kernel.send.send(sent.clone()).await.unwrap();

        assert_eq!(next(&mut nodes[1].kernel).await, Some(sent));
        for node in nodes {
            node.router.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_spoofed_source_is_dropped() {
        let mut nodes = nodes(2).await;
        // Node 0 sends with a source in node 1's own subnet, then a
        // packet with its own source.
        let spoofed = packet([10, 213, 2, 9], [10, 213, 2, 7], b"spoofed");
        let honest = packet([10, 213, 1, 5], [10, 213, 2, 7], b"honest");

        nodes[0].kernel.send.send(spoofed).await.unwrap();
        nodes[0].kernel.send.send(honest.clone()).await.unwrap();

        assert_eq!(
            next(&mut nodes[1].kernel).await,
            Some(honest),
            "only the honest packet arrives"
        );
        // Datagrams are unordered: wait for the spoofed one too.
        let refused = || nodes[1].forwarder.dropped().refused.load(Ordering::Relaxed);
        for _ in 0..50 {
            if refused() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(refused(), 1);
        // A packet for a destination outside the receiver's subnet is
        // refused too.
        let elsewhere = packet([10, 213, 1, 5], [10, 213, 1, 7], b"elsewhere");
        let from = nodes[0].router.endpoint().id();
        let mut datagram = vec![0];
        datagram.extend_from_slice(&elsewhere);
        assert_eq!(nodes[1].forwarder.accept(from, &datagram), None);
        for node in nodes {
            node.router.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn an_ipv6_packet_crosses_two_nodes() {
        let mirror = |c: u8, d: u8| super::super::v6::mirror(PREFIX, Ipv4Addr::new(10, 213, c, d));
        let mut nodes = nodes(2).await;
        let sent = packet_v6(mirror(1, 5), mirror(2, 7), b"hello over IPv6");

        nodes[0].kernel.send.send(sent.clone()).await.unwrap();

        assert_eq!(next(&mut nodes[1].kernel).await, Some(sent));
        // The source is checked against the sender's /64, the destination
        // against ours.
        let from = nodes[0].router.endpoint().id();
        let datagram = |packet: Vec<u8>| [vec![0], packet].concat();
        let spoofed = datagram(packet_v6(mirror(2, 9), mirror(2, 7), b"spoofed"));
        assert_eq!(nodes[1].forwarder.accept(from, &spoofed), None);
        let elsewhere = datagram(packet_v6(mirror(1, 5), mirror(1, 7), b"elsewhere"));
        assert_eq!(nodes[1].forwarder.accept(from, &elsewhere), None);
        let foreign = datagram(packet_v6(
            mirror(1, 5),
            "fd99::2".parse().unwrap(),
            b"another prefix",
        ));
        assert_eq!(nodes[1].forwarder.accept(from, &foreign), None);
        for node in nodes {
            node.router.shutdown().await.unwrap();
        }
    }
}
