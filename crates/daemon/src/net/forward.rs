//! The iroh path (D6.3, Q12's fallback): IP packets (IPv4, and IPv6 since
//! D6.9) that the kernel routes to `orch0` travel as QUIC datagrams to the node whose subnet holds their
//! destination, which writes them to its own `orch0`.
//!
//! A datagram is one hop byte and the packet: 0 from the packet's own
//! node, 1 from a member that passes it on for a node with no path to the
//! destination (D6.8).
//!
//! A packet larger than the connection's largest datagram (QUIC starts at
//! 1200 bytes, `orch0` has an MTU of 1280) travels in fragments: the hop
//! byte with [`FRAGMENT`] set, a u32 id, the fragment's index, how many
//! there are, and its part of the packet.

use bytes::Bytes;
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, PublicKey};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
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

/// Set in the hop byte of a fragment.
const FRAGMENT: u8 = 0x80;

/// What a fragment carries before its part of the packet.
const FRAGMENT_HEADER: usize = 7;

/// How long the fragments of a packet are waited for.
const REASSEMBLE_FOR: Duration = Duration::from_secs(5);

/// The packets of one connection that may wait for fragments at a time.
const MAX_PARTIAL: usize = 64;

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
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn open() -> std::io::Result<Self> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    #[cfg(target_os = "linux")]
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

/// Which members each member reaches directly, as they gossip it (D6.8).
pub(crate) type Reachable = BTreeMap<PublicKey, BTreeSet<PublicKey>>;

/// The member a packet from `own` for `dst_node` goes to (D6.8):
/// `dst_node` itself if `own` reaches it (or `own`'s reachable set is not
/// known), else the member with the highest rendezvous hash among those
/// `own` reaches that report reaching `dst_node`; `None` without one.
pub(crate) fn next_hop(
    dst_node: PublicKey,
    reachable: &Reachable,
    own: PublicKey,
) -> Option<PublicKey> {
    let Some(reached) = reachable.get(&own) else {
        return Some(dst_node);
    };
    if reached.contains(&dst_node) {
        return Some(dst_node);
    }
    reachable
        .iter()
        .filter(|(member, peers)| {
            **member != own
                && **member != dst_node
                && reached.contains(*member)
                && peers.contains(&dst_node)
        })
        .map(|(member, _)| *member)
        .max_by_key(|member| rendezvous(dst_node, *member))
}

/// The rendezvous hash of `member` for `dst_node`.
fn rendezvous(dst_node: PublicKey, member: PublicKey) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(dst_node.as_bytes());
    hasher.update(member.as_bytes());
    *hasher.finalize().as_bytes()
}

/// What becomes of a datagram a peer sent.
#[derive(Debug, PartialEq, Eq)]
enum Action<'a> {
    /// Its packet goes to this node's device.
    Deliver(&'a [u8]),
    /// Its packet goes on to this member, with hop byte 1.
    Forward(PublicKey, &'a [u8]),
    /// Dropped and counted.
    Refuse,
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

/// The source port of a UDP packet (of an IPv6 one without extension
/// headers), `None` for anything else.
fn udp_source_port(packet: &[u8]) -> Option<u16> {
    const UDP: u8 = 17;
    let header = match packet.first()? >> 4 {
        4 if *packet.get(9)? == UDP => usize::from(packet[0] & 0x0F) * 4,
        6 if *packet.get(6)? == UDP => 40,
        _ => return None,
    };
    let port = packet.get(header..header + 2)?;
    Some(u16::from_be_bytes([port[0], port[1]]))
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
    /// The UDP ports the endpoint itself sends from.
    own_ports: Vec<u16>,
    device: RwLock<Arc<dyn PacketDevice>>,
    subnets: watch::Receiver<BTreeMap<PublicKey, [u8; 3]>>,
    /// Which members each member reaches (D6.8).
    reachable: watch::Receiver<Reachable>,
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
    /// The connection this node dialled: the one it sends on.
    outgoing: Option<Connection>,
    /// The last connection the peer dialled: the one it sends on.
    incoming: Option<Connection>,
}

/// `connection` if it is still open.
fn open(connection: &Option<Connection>) -> Option<&Connection> {
    connection
        .as_ref()
        .filter(|connection| connection.close_reason().is_none())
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
        reachable: watch::Receiver<Reachable>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                v6_prefix,
                reachable,
                own: endpoint.id(),
                own_ports: endpoint
                    .bound_sockets()
                    .iter()
                    .map(|socket| socket.port())
                    .collect(),
                endpoint,
                device: RwLock::new(device),
                subnets,
                peers: Mutex::new(HashMap::new()),
                dropped: Dropped::default(),
                traffic: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Goes on with another device: `orch0`, made anew.
    pub(crate) fn use_device(&self, device: Arc<dyn PacketDevice>) {
        *self.inner.device.write().expect("device lock") = device;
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
                let connection = open(&traffic.outgoing).or(open(&traffic.incoming));
                let relayed = connection.is_some_and(|connection| {
                    connection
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
            match self.inner.device().read().await {
                Ok(packet) => self.send(packet),
                Err(e) => {
                    tracing::warn!(error = %e, "the overlay device failed; the iroh path stops");
                    return;
                }
            }
        }
    }

    /// Whether the node's own endpoint sent `packet`: it finds the
    /// overlay's addresses on the interfaces and tries them as paths to
    /// the other members. Such a path would carry the connection inside
    /// itself, and all of them break once iroh prefers it.
    fn is_own_transport(&self, packet: &[u8]) -> bool {
        let inner = &self.inner;
        let from_node = packet_addresses(packet).is_some_and(|(src, _)| {
            inner.subnets.borrow().get(&inner.own).is_some_and(|own| {
                let address = super::node_address(*own);
                src == address || src == super::v6::mirror(inner.v6_prefix, address)
            })
        });
        from_node && udp_source_port(packet).is_some_and(|port| inner.own_ports.contains(&port))
    }

    /// Routes one packet the kernel sent into the device.
    fn send(&self, packet: Vec<u8>) {
        let inner = &self.inner;
        if self.is_own_transport(&packet) {
            return;
        }
        let peer = match packet_addresses(&packet) {
            Some((_, dst)) => route_to(dst, &inner.subnets.borrow(), inner.own, inner.v6_prefix),
            None => Route::Drop,
        };
        let Route::Node(dst_node) = peer else {
            // `Local` cannot come from the device: the kernel delivers
            // those itself.
            inner.dropped.unroutable.fetch_add(1, Ordering::Relaxed);
            return;
        };
        // Through a member when this node has no path of its own (D6.8).
        let Some(peer) = next_hop(dst_node, &inner.reachable.borrow(), inner.own) else {
            inner.dropped.unreachable.fetch_add(1, Ordering::Relaxed);
            return;
        };
        self.enqueue(peer, 0, &packet);
    }

    /// Queues `packet` for `peer` with the hop byte `hop`.
    fn enqueue(&self, peer: PublicKey, hop: u8, packet: &[u8]) {
        let inner = &self.inner;
        let mut datagram = Vec::with_capacity(packet.len() + 1);
        datagram.push(hop);
        datagram.extend_from_slice(packet);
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
    /// delivers it to its device.
    #[cfg(test)]
    fn accept<'a>(&self, from: PublicKey, datagram: &'a [u8]) -> Option<&'a [u8]> {
        match self.decide(from, datagram) {
            Action::Deliver(packet) => Some(packet),
            _ => None,
        }
    }

    /// What becomes of a datagram `from` sent. With hop byte 0 its
    /// source must lie in the sender's subnet: a packet for this node's
    /// subnet is delivered, one for another member's (never the sender's)
    /// goes on with hop byte 1. With hop byte 1 its destination must lie
    /// in this node's subnet and the sender must be the member the
    /// packet's own node would pick as next hop to this node (D6.8); such
    /// a packet is never passed on again. Anything else is refused and
    /// counted.
    fn decide<'a>(&self, from: PublicKey, datagram: &'a [u8]) -> Action<'a> {
        let inner = &self.inner;
        let action = (|| {
            let (&hop, packet) = datagram.split_first()?;
            let (src, dst) = packet_addresses(packet)?;
            let subnets = inner.subnets.borrow();
            let prefix = inner.v6_prefix;
            let ours = subnets.get(&inner.own)?;
            let owner = |address: IpAddr| {
                subnets
                    .iter()
                    .find(|(_, subnet)| in_subnet(address, **subnet, prefix))
                    .map(|(node, _)| *node)
            };
            match hop {
                0 => {
                    let theirs = subnets.get(&from)?;
                    if !in_subnet(src, *theirs, prefix) {
                        return None;
                    }
                    if in_subnet(dst, *ours, prefix) {
                        return Some(Action::Deliver(packet));
                    }
                    let to = owner(dst)?;
                    (to != from && to != inner.own).then_some(Action::Forward(to, packet))
                }
                1 => {
                    if !in_subnet(dst, *ours, prefix) {
                        return None;
                    }
                    let origin = owner(src)?;
                    if origin == from || origin == inner.own {
                        return None;
                    }
                    let expected = next_hop(inner.own, &inner.reachable.borrow(), origin);
                    (expected == Some(from)).then_some(Action::Deliver(packet))
                }
                _ => None,
            }
        })();
        action.unwrap_or_else(|| {
            inner.dropped.refused.fetch_add(1, Ordering::Relaxed);
            Action::Refuse
        })
    }

    /// Writes the packets a peer sends on `connection` to the device.
    async fn serve(&self, connection: Connection) {
        let from = connection.remote_id();
        self.inner.connected(from, &connection, false);
        let mut partial = Reassembly::default();
        while let Ok(datagram) = connection.read_datagram().await {
            self.inner.count(from, datagram.len());
            let datagram = match datagram.first() {
                Some(hop) if hop & FRAGMENT != 0 => match partial.take(&datagram, Instant::now()) {
                    Some(whole) => Bytes::from(whole),
                    None => continue,
                },
                _ => datagram,
            };
            match self.decide(from, &datagram) {
                Action::Deliver(packet) => {
                    if let Err(e) = self.inner.device().write(packet).await {
                        tracing::debug!(error = %e, "could not write a packet to the overlay device");
                    }
                }
                Action::Forward(to, packet) => self.enqueue(to, 1, packet),
                Action::Refuse => {}
            }
        }
    }
}

impl Forwarder {
    /// The members of `members` this node reaches now (D6.8): those it has
    /// an open connection to, or makes one to within 5 s.
    pub(crate) async fn probe(&self, members: &[PublicKey]) -> BTreeSet<PublicKey> {
        let mut tries = tokio::task::JoinSet::new();
        for member in members.iter().filter(|member| **member != self.inner.own) {
            let inner = self.inner.clone();
            let member = *member;
            tries.spawn(async move {
                let reached =
                    tokio::time::timeout(PROBE_TIMEOUT, inner.connection_to(member)).await;
                matches!(reached, Ok(Ok(_))).then_some(member)
            });
        }
        let mut reached = BTreeSet::new();
        while let Some(tried) = tries.join_next().await {
            if let Ok(Some(member)) = tried {
                reached.insert(member);
            }
        }
        reached
    }
}

/// How long a probe waits for a connection.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

impl Inner {
    fn device(&self) -> Arc<dyn PacketDevice> {
        self.device.read().expect("device lock").clone()
    }

    /// An open connection this node dialled to `peer` (the peer reads
    /// datagrams only on connections it accepted): the known one, else a
    /// new one.
    async fn connection_to(&self, peer: PublicKey) -> anyhow::Result<Connection> {
        let known = self
            .traffic
            .lock()
            .expect("traffic lock")
            .get(&peer)
            .and_then(|traffic| open(&traffic.outgoing).cloned());
        if let Some(connection) = known {
            return Ok(connection);
        }
        let made = tokio::time::timeout(CONNECT_TIMEOUT, self.endpoint.connect(peer, ALPN))
            .await
            .map_err(|_| anyhow::anyhow!("timed out"))??;
        self.connected(peer, &made, true);
        Ok(made)
    }

    /// Adds `bytes` to the traffic of `peer`.
    fn count(&self, peer: PublicKey, bytes: usize) {
        let mut traffic = self.traffic.lock().expect("traffic lock");
        traffic.entry(peer).or_default().bytes += bytes as u64;
    }

    /// Remembers a connection to `peer`, one this node dialled
    /// (`outgoing`) or one the peer dialled.
    fn connected(&self, peer: PublicKey, connection: &Connection, outgoing: bool) {
        let mut traffic = self.traffic.lock().expect("traffic lock");
        let traffic = traffic.entry(peer).or_default();
        let known = if outgoing {
            &mut traffic.outgoing
        } else {
            &mut traffic.incoming
        };
        *known = Some(connection.clone());
    }
}

/// Sends the packets queued for `peer` on one connection, made when the
/// first packet comes and again after it closes.
async fn send_to_peer(inner: Arc<Inner>, peer: PublicKey, mut queue: mpsc::Receiver<Bytes>) {
    let mut connection: Option<Connection> = None;
    let mut failed_at: Option<Instant> = None;
    let mut next_id: u32 = 0;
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
            match inner.connection_to(peer).await {
                Ok(made) => {
                    failed_at = None;
                    connection = Some(made);
                }
                Err(e) => {
                    tracing::debug!(%peer, error = %e, "could not reach a peer on the iroh path");
                    failed_at = Some(Instant::now());
                }
            }
        }
        let Some(open) = &connection else {
            inner.dropped.unreachable.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let datagrams = match open.max_datagram_size() {
            Some(max) if datagram.len() <= max => vec![datagram],
            Some(max) => {
                next_id = next_id.wrapping_add(1);
                fragments(&datagram, max, next_id)
            }
            None => Vec::new(),
        };
        if datagrams.is_empty() {
            inner.dropped.too_large.fetch_add(1, Ordering::Relaxed);
        }
        for datagram in datagrams {
            let len = datagram.len();
            match open.send_datagram(datagram) {
                Ok(()) => inner.count(peer, len),
                Err(e) => {
                    tracing::debug!(%peer, error = %e, "could not send a datagram");
                    inner.dropped.unreachable.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
    }
}

/// `datagram` (hop byte and packet) in fragments of at most `max` bytes;
/// none if it does not fit into 255 of them.
fn fragments(datagram: &[u8], max: usize, id: u32) -> Vec<Bytes> {
    let Some((hop, packet)) = datagram.split_first() else {
        return Vec::new();
    };
    let Some(part) = max.checked_sub(FRAGMENT_HEADER).filter(|part| *part > 0) else {
        return Vec::new();
    };
    let Ok(count) = u8::try_from(packet.len().div_ceil(part)) else {
        return Vec::new();
    };
    packet
        .chunks(part)
        .zip(0u8..)
        .map(|(chunk, index)| {
            let mut fragment = Vec::with_capacity(FRAGMENT_HEADER + chunk.len());
            fragment.push(hop | FRAGMENT);
            fragment.extend_from_slice(&id.to_be_bytes());
            fragment.extend_from_slice(&[index, count]);
            fragment.extend_from_slice(chunk);
            Bytes::from(fragment)
        })
        .collect()
}

/// The packets of one connection whose fragments have not all come yet.
#[derive(Debug, Default)]
struct Reassembly {
    partial: HashMap<u32, Partial>,
}

#[derive(Debug)]
struct Partial {
    since: Instant,
    hop: u8,
    parts: Vec<Option<Vec<u8>>>,
}

impl Reassembly {
    /// Takes one fragment; the whole datagram (hop byte and packet) once
    /// its last one came. A fragment that does not fit the others of its
    /// id is dropped, as is everything incomplete after 5 s and the oldest
    /// packet when too many wait.
    fn take(&mut self, fragment: &[u8], now: Instant) -> Option<Vec<u8>> {
        let (header, part) = fragment.split_at_checked(FRAGMENT_HEADER)?;
        let hop = header[0] & !FRAGMENT;
        let id = u32::from_be_bytes(header[1..5].try_into().expect("4 bytes"));
        let (index, count) = (usize::from(header[5]), usize::from(header[6]));
        if index >= count {
            return None;
        }
        self.partial
            .retain(|_, partial| now.saturating_duration_since(partial.since) < REASSEMBLE_FOR);
        if self.partial.len() >= MAX_PARTIAL && !self.partial.contains_key(&id) {
            let oldest = self
                .partial
                .iter()
                .min_by_key(|(_, partial)| partial.since)
                .map(|(id, _)| *id)?;
            self.partial.remove(&oldest);
        }
        let partial = self.partial.entry(id).or_insert_with(|| Partial {
            since: now,
            hop,
            parts: vec![None; count],
        });
        if partial.hop != hop || partial.parts.len() != count {
            return None;
        }
        partial.parts[index] = Some(part.to_vec());
        let size: usize = partial.parts.iter().flatten().map(Vec::len).sum();
        if size > MAX_PACKET {
            self.partial.remove(&id);
            return None;
        }
        if partial.parts.iter().any(Option::is_none) {
            return None;
        }
        let whole = self.partial.remove(&id)?;
        let mut datagram = vec![whole.hop];
        datagram.extend(whole.parts.into_iter().flatten().flatten());
        Some(datagram)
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
            let forwarder = Forwarder::new(
                endpoint.clone(),
                device,
                subnets.clone(),
                PREFIX,
                watch::channel(Reachable::new()).1,
            );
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

    /// `orch0` takes packets up to 1280 bytes; a QUIC datagram may hold
    /// fewer.
    #[tokio::test]
    async fn a_packet_larger_than_a_datagram_crosses_in_fragments() {
        let mut nodes = nodes(2).await;
        let payload: Vec<u8> = (0..4000u32).map(|i| i as u8).collect();
        let sent = packet([10, 213, 1, 5], [10, 213, 2, 7], &payload);

        nodes[0].kernel.send.send(sent.clone()).await.unwrap();

        assert_eq!(next(&mut nodes[1].kernel).await, Some(sent));
        for node in nodes {
            node.router.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn the_endpoints_own_packets_do_not_travel_through_itself() {
        let mut nodes = nodes(2).await;
        let port = nodes[0].router.endpoint().bound_sockets()[0].port();
        let v6 = |third: u8, last| super::super::v6::mirror(PREFIX, [10, 213, third, last].into());
        let udp = |port: u16| [&port.to_be_bytes()[..], &[0, 9, 0, 9, 0, 0], b"x"].concat();
        let own = [
            packet([10, 213, 1, 1], [10, 213, 2, 1], &udp(port)),
            packet_v6(v6(1, 1), v6(2, 1), &udp(port)),
        ];
        // A container may use the same port, and the node another one.
        let others = [
            packet([10, 213, 1, 5], [10, 213, 2, 1], &udp(port)),
            packet([10, 213, 1, 1], [10, 213, 2, 1], &udp(port ^ 1)),
        ];
        for sent in own.iter().chain(&others) {
            nodes[0].kernel.send.send(sent.clone()).await.unwrap();
        }
        let mut arrived = Vec::new();
        for _ in 0..others.len() {
            arrived.push(next(&mut nodes[1].kernel).await.unwrap());
        }
        arrived.sort();
        let mut expected = others.to_vec();
        expected.sort();
        assert_eq!(arrived, expected);
        for node in nodes {
            node.router.shutdown().await.unwrap();
        }
    }

    #[test]
    fn fragments_are_put_together_in_any_order() {
        let datagram: Vec<u8> = std::iter::once(1)
            .chain((0..250).map(|i| i as u8))
            .collect();
        let now = Instant::now();
        let mut parts = fragments(&datagram, 107, 9);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|part| part.len() <= 107));
        parts.reverse();

        let mut reassembly = Reassembly::default();
        assert_eq!(reassembly.take(&parts[0], now), None);
        // The same fragment again changes nothing.
        assert_eq!(reassembly.take(&parts[0], now), None);
        assert_eq!(reassembly.take(&parts[1], now), None);
        assert_eq!(reassembly.take(&parts[2], now), Some(datagram.clone()));
        assert!(reassembly.partial.is_empty());

        // What stays incomplete is forgotten.
        assert_eq!(reassembly.take(&parts[0], now), None);
        assert_eq!(
            reassembly.take(&parts[1], now + REASSEMBLE_FOR + Duration::from_secs(1)),
            None
        );
        assert_eq!(reassembly.partial.len(), 1);
        for id in 0..200u32 {
            let part = &fragments(&[0; 250], 107, 1000 + id)[0];
            reassembly.take(part, now + REASSEMBLE_FOR);
        }
        assert!(reassembly.partial.len() <= MAX_PARTIAL);

        // Broken ones are dropped.
        assert_eq!(reassembly.take(&[FRAGMENT, 0, 0], now), None);
        assert_eq!(reassembly.take(&[FRAGMENT, 0, 0, 0, 1, 3, 3, 0], now), None);
        assert!(fragments(&datagram, FRAGMENT_HEADER, 1).is_empty());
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

    #[test]
    fn next_hop_prefers_the_destination_then_a_shared_member() {
        let (a, b) = (key(1), key(2));
        let members: Vec<PublicKey> = (3..10).map(key).collect();
        let set = |peers: &[PublicKey]| peers.iter().copied().collect::<BTreeSet<_>>();

        // A reaches B: straight there.
        let direct = Reachable::from([(a, set(&[b, members[0]]))]);
        assert_eq!(next_hop(b, &direct, a), Some(b));
        // A's own set is not known yet: straight there too.
        assert_eq!(next_hop(b, &Reachable::new(), a), Some(b));

        // A does not reach B; several members A reaches report reaching B.
        let mut through = Reachable::from([(a, set(&members)), (b, set(&members))]);
        for member in &members {
            through.insert(*member, set(&[a, b]));
        }
        let chosen = next_hop(b, &through, a).expect("a member reaches both");
        let best = members
            .iter()
            .copied()
            .max_by_key(|member| rendezvous(b, *member))
            .unwrap();
        assert_eq!(chosen, best, "the highest rendezvous hash wins");
        // Every node computes the same choice for A.
        assert_eq!(next_hop(b, &through.clone(), a), Some(chosen));

        // A member that does not reach B, or that A does not reach, is
        // no next hop.
        let mut partial = Reachable::from([(a, set(&members[..2]))]);
        partial.insert(members[0], set(&[a]));
        partial.insert(members[1], set(&[a, b]));
        partial.insert(members[2], set(&[a, b]));
        assert_eq!(next_hop(b, &partial, a), Some(members[1]));
        partial.remove(&members[1]);
        assert_eq!(next_hop(b, &partial, a), None, "no member reaches both");
    }

    /// Three nodes where `0` and `1` cannot reach each other and `2`
    /// reaches both; the reachable sets are set by the test.
    async fn three_without_a_path(reachable: watch::Receiver<Reachable>) -> Vec<TestNode> {
        let mut endpoints = Vec::new();
        let mut lookups = Vec::new();
        for _ in 0..3 {
            let lookup = MemoryLookup::new();
            let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal)
                .relay_mode(iroh::RelayMode::Disabled)
                .address_lookup(lookup.clone())
                .bind()
                .await
                .unwrap();
            endpoints.push(endpoint);
            lookups.push(lookup);
        }
        // Node 2 knows both others; 0 and 1 know only node 2.
        for (from, to) in [(0, 2), (1, 2), (2, 0), (2, 1)] {
            lookups[from].set_endpoint_info(endpoints[to].addr());
        }
        let subnets: BTreeMap<PublicKey, [u8; 3]> = endpoints
            .iter()
            .enumerate()
            .map(|(i, endpoint)| (endpoint.id(), [10, 213, i as u8 + 1]))
            .collect();
        let (_, subnets) = watch::channel(subnets);
        let mut nodes = Vec::new();
        for endpoint in endpoints {
            let (device, kernel) = fake_device();
            let forwarder = Forwarder::new(
                endpoint.clone(),
                device,
                subnets.clone(),
                PREFIX,
                reachable.clone(),
            );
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

    fn ids(nodes: &[TestNode]) -> Vec<PublicKey> {
        nodes
            .iter()
            .map(|node| node.router.endpoint().id())
            .collect()
    }

    #[tokio::test]
    async fn a_forwarded_packet_is_not_forwarded_again() {
        let (_reachable, receiver) = watch::channel(Reachable::new());
        let nodes = three_without_a_path(receiver).await;
        let [a, b, c] = ids(&nodes)[..] else {
            unreachable!()
        };
        let datagram = |hop: u8, packet: Vec<u8>| [vec![hop], packet].concat();

        // A packet from A for B's subnet goes on from C, once.
        let for_b = packet([10, 213, 1, 5], [10, 213, 2, 7], b"to b");
        assert_eq!(
            nodes[2].forwarder.decide(a, &datagram(0, for_b.clone())),
            Action::Forward(b, &for_b[..])
        );
        // C does not pass on a packet that was passed on already.
        assert_eq!(
            nodes[2].forwarder.decide(a, &datagram(1, for_b.clone())),
            Action::Refuse
        );
        // Nor one for the sender's own subnet: it never goes back.
        let back = packet([10, 213, 1, 5], [10, 213, 1, 7], b"back");
        assert_eq!(
            nodes[2].forwarder.decide(a, &datagram(0, back)),
            Action::Refuse
        );
        // A hop-1 packet for a subnet other than the receiver's is
        // refused, not passed on.
        let elsewhere = packet([10, 213, 1, 5], [10, 213, 3, 7], b"elsewhere");
        assert_eq!(
            nodes[1].forwarder.decide(c, &datagram(1, elsewhere)),
            Action::Refuse
        );
        for node in nodes {
            node.router.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_forwarded_packet_is_delivered_and_a_spoofed_one_is_not() {
        let (reachable, receiver) = watch::channel(Reachable::new());
        let mut nodes = three_without_a_path(receiver).await;
        let [a, b, c] = ids(&nodes)[..] else {
            unreachable!()
        };
        let set = |peers: &[PublicKey]| peers.iter().copied().collect::<BTreeSet<_>>();
        reachable.send_replace(Reachable::from([
            (a, set(&[c])),
            (b, set(&[c])),
            (c, set(&[a, b])),
        ]));

        // A's packet for B arrives through C.
        let sent = packet([10, 213, 1, 5], [10, 213, 2, 7], b"through c");
        nodes[0].kernel.send.send(sent.clone()).await.unwrap();
        assert_eq!(next(&mut nodes[1].kernel).await, Some(sent.clone()));
        // An IPv6 packet takes the same way.
        let mirror = |c: u8, d: u8| super::super::v6::mirror(PREFIX, Ipv4Addr::new(10, 213, c, d));
        let sent_v6 = packet_v6(mirror(1, 5), mirror(2, 7), b"through c over IPv6");
        nodes[0].kernel.send.send(sent_v6.clone()).await.unwrap();
        assert_eq!(next(&mut nodes[1].kernel).await, Some(sent_v6));

        // Once A reaches B itself, C is not A's next hop to B: a hop-1
        // datagram from C with a source in A's subnet is spoofed.
        reachable.send_replace(Reachable::from([
            (a, set(&[b, c])),
            (b, set(&[a, c])),
            (c, set(&[a, b])),
        ]));
        let refused = nodes[1].forwarder.dropped().refused.load(Ordering::Relaxed);
        let spoofed = [vec![1], sent].concat();
        assert_eq!(nodes[1].forwarder.accept(c, &spoofed), None);
        assert_eq!(
            nodes[1].forwarder.dropped().refused.load(Ordering::Relaxed),
            refused + 1,
            "the spoofed datagram is counted"
        );
        for node in nodes {
            node.router.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn packets_reach_a_peer_that_dialled_this_node_first() {
        let mut nodes = nodes(2).await;
        // Node 1 probes node 0 first: node 0 then holds a connection node
        // 1 dialled, on which node 1 reads nothing.
        let node0 = nodes[0].router.endpoint().id();
        assert_eq!(
            nodes[1].forwarder.probe(&[node0]).await,
            BTreeSet::from([node0])
        );
        for _ in 0..50 {
            let known = nodes[0]
                .forwarder
                .traffic()
                .iter()
                .any(|(peer, ..)| *peer != node0);
            if known {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let sent = packet([10, 213, 1, 5], [10, 213, 2, 7], b"after a probe");

        nodes[0].kernel.send.send(sent.clone()).await.unwrap();

        assert_eq!(next(&mut nodes[1].kernel).await, Some(sent));
        for node in nodes {
            node.router.shutdown().await.unwrap();
        }
    }
}
