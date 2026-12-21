//! Spike S4: an iroh relay inside the node, for the members of the cluster
//! only, with a self-signed certificate that clients pin.
//!
//! Modes:
//!
//! - `local`: in-process proofs (questions 1, 2 and 5), no Docker needed.
//! - `relay <shared dir> <public ip>`: runs a relay as a gateway node does,
//!   with an iroh endpoint next to it; writes its URL and certificate
//!   fingerprint to the shared directory and admits the node ids listed in
//!   `<shared dir>/allow`.
//! - `node <shared dir> <name> [<peer name>] [--relay-only] [--mb-per-s N]`:
//!   a node that knows nothing but the member relay. It publishes its id,
//!   asks to be admitted, and with a peer dials it by node id and relay URL
//!   only, then reports the paths it uses and the throughput.

use anyhow::Context;
use iroh::endpoint::{Connection, presets};
use iroh::{Endpoint, EndpointAddr, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey};
use iroh_relay::server::{
    Access, AccessControl, CertConfig, ClientRequest, QuicConfig, RelayConfig as ServerRelay,
    Server, ServerConfig, TlsConfig,
};
use iroh_relay::tls::CaTlsConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ALPN: &[u8] = b"spike-s4/0";

// ---------------------------------------------------------------- relay side

/// A self-signed certificate (no domain needed) and its SHA-256 fingerprint.
#[allow(deprecated)] // ring without post-quantum: what iroh-relay itself uses in its tests
fn self_signed(ip: IpAddr) -> anyhow::Result<(rustls::ServerConfig, String)> {
    let cert = rcgen::generate_simple_self_signed(vec![ip.to_string()])?;
    let der = cert.cert.der().clone();
    let fingerprint = data_encoding::HEXLOWER.encode(&Sha256::digest(&der));
    let key = rustls::pki_types::PrivateKeyDer::from(
        rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()),
    );
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![der], key)?;
    Ok((config, fingerprint))
}

/// Admits only the node ids in the set (the cluster's members).
#[derive(Debug, Clone, Default)]
struct MembersOnly(Arc<Mutex<BTreeSet<iroh::PublicKey>>>, Option<PathBuf>);

impl MembersOnly {
    fn allow(&self, id: iroh::PublicKey) {
        self.0.lock().unwrap().insert(id);
    }

    fn is_member(&self, id: iroh::PublicKey) -> bool {
        if let Some(path) = &self.1
            && let Ok(text) = std::fs::read_to_string(path)
        {
            for line in text.lines() {
                if let Ok(id) = line.trim().parse() {
                    self.allow(id);
                }
            }
        }
        self.0.lock().unwrap().contains(&id)
    }
}

impl AccessControl for MembersOnly {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let id = request.endpoint_id();
        if self.is_member(id) {
            println!("relay: admitted {}", id.fmt_short());
            Access::Allow
        } else {
            println!("relay: refused {}", id.fmt_short());
            Access::Deny {
                reason: Some("not a member of the cluster".into()),
            }
        }
    }

    fn on_disconnect(&self, _: iroh::PublicKey, _: iroh_relay::server::ConnectionId) {}
}

struct Relay {
    server: Server,
    url: RelayUrl,
    fingerprint: Option<String>,
}

/// Spawns a relay: HTTPS with a self-signed certificate on `https`, plain
/// HTTP (captive portal probe, or the relay itself without TLS) on `http`,
/// QUIC address discovery on `quic`.
async fn spawn_relay(
    ip: IpAddr,
    http: u16,
    https: Option<u16>,
    quic: Option<u16>,
    access: MembersOnly,
) -> anyhow::Result<Relay> {
    let mut relay = ServerRelay::new(SocketAddr::new(ip, http));
    relay.key_cache_capacity = Some(1024);
    relay.access = Arc::new(access);
    let mut fingerprint = None;
    if let Some(https) = https {
        let (server_config, print) = self_signed(ip)?;
        relay.tls = Some(TlsConfig::new(
            SocketAddr::new(ip, https),
            CertConfig::Manual { server_config },
        ));
        fingerprint = Some(print);
    }
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    config.quic = quic.map(|port| QuicConfig::new(SocketAddr::new(ip, port)));
    let server = Server::spawn(config).await?;
    let url = match server.https_addr() {
        Some(addr) => format!("https://{addr}"),
        None => format!("http://{}", server.http_addr().context("no http addr")?),
    }
    .parse()?;
    Ok(Relay {
        server,
        url,
        fingerprint,
    })
}

// --------------------------------------------------------------- client side

/// Accepts a server certificate only if its SHA-256 fingerprint is pinned:
/// the fingerprints the member relays published in their reports.
#[derive(Debug)]
struct PinnedRelays {
    pins: BTreeSet<String>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedRelays {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fingerprint = data_encoding::HEXLOWER.encode(&Sha256::digest(end_entity));
        if self.pins.contains(&fingerprint) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "certificate {fingerprint} is not a member relay's"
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

fn pinned(pins: impl IntoIterator<Item = String>) -> CaTlsConfig {
    let pins: BTreeSet<String> = pins.into_iter().collect();
    CaTlsConfig::custom_server_cert_verifier(Arc::new(move |provider| {
        Ok(Arc::new(PinnedRelays {
            pins: pins.clone(),
            provider,
        }) as Arc<dyn ServerCertVerifier>)
    }))
}

/// An endpoint like a node's with `--n0-services false`, whose relay map
/// holds only member relays. `relay_only` turns direct paths off.
async fn node_endpoint(
    key: SecretKey,
    relays: Vec<RelayUrl>,
    quic_port: Option<u16>,
    pins: Vec<String>,
    relay_only: bool,
    bind: Option<SocketAddr>,
) -> anyhow::Result<Endpoint> {
    let map = RelayMap::from_iter(relays.into_iter().map(|url| {
        RelayConfig::new(url, quic_port.map(iroh_relay::RelayQuicConfig::new))
    }));
    let mut builder = Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(vec![ALPN.to_vec()])
        .relay_mode(RelayMode::Custom(map))
        .ca_tls_config(pinned(pins));
    if relay_only {
        builder = builder.clear_ip_transports();
    } else if let Some(bind) = bind {
        builder = builder.bind_addr(bind)?;
    }
    Ok(builder.bind().await?)
}

fn describe_paths(connection: &Connection) -> String {
    let paths = connection.paths();
    let mut parts: Vec<String> = paths
        .iter()
        .map(|path| {
            format!(
                "{} {:?}{}",
                if path.is_relay() { "relay" } else { "direct" },
                path.remote_addr(),
                if path.is_selected() { " (selected)" } else { "" }
            )
        })
        .collect();
    parts.sort();
    parts.join(", ")
}

/// Echoes every bi stream; counts bytes of every uni stream.
async fn serve(endpoint: Endpoint) {
    while let Some(incoming) = endpoint.accept().await {
        tokio::spawn(async move {
            let Ok(connection) = incoming.await else {
                return;
            };
            println!("accepted {}", connection.remote_id().fmt_short());
            loop {
                tokio::select! {
                    bi = connection.accept_bi() => {
                        let Ok((mut send, mut recv)) = bi else { return };
                        let data = recv.read_to_end(1 << 20).await.unwrap_or_default();
                        let _ = send.write_all(&data).await;
                        let _ = send.finish();
                    }
                    uni = connection.accept_uni() => {
                        let Ok(mut recv) = uni else { return };
                        let mut total = 0usize;
                        let mut buf = vec![0; 64 * 1024];
                        while let Ok(Some(n)) = recv.read(&mut buf).await {
                            total += n;
                        }
                        println!("received {} MB", total / 1_000_000);
                    }
                }
            }
        });
    }
}

async fn echo(connection: &Connection, text: &[u8]) -> anyhow::Result<Vec<u8>> {
    let (mut send, mut recv) = connection.open_bi().await?;
    send.write_all(text).await?;
    send.finish()?;
    Ok(recv.read_to_end(1 << 20).await?)
}

// ------------------------------------------------------------------- local

async fn local() -> anyhow::Result<()> {
    let ip: IpAddr = Ipv4Addr::LOCALHOST.into();
    // Q1: the relay runs in this process next to an endpoint. The endpoint
    // takes UDP port P; the relay's HTTPS server takes TCP port P too.
    let gateway_key = SecretKey::generate();
    let a_key = SecretKey::generate();
    let b_key = SecretKey::generate();
    let access = MembersOnly::default();
    for key in [&gateway_key, &a_key, &b_key] {
        access.allow(key.public());
    }
    let gateway = Endpoint::builder(presets::Minimal)
        .secret_key(gateway_key)
        .alpns(vec![ALPN.to_vec()])
        .bind_addr(SocketAddr::new(ip, 0))?
        .bind()
        .await?;
    let port = gateway.bound_sockets()[0].port();
    let relay = spawn_relay(ip, 0, Some(port), Some(0), access.clone()).await?;
    let quic_port = relay.server.quic_addr().map(|addr| addr.port());
    let fingerprint = relay.fingerprint.clone().unwrap();
    println!(
        "Q1: endpoint on udp/{port}, relay {} (https on tcp/{port}), QUIC address discovery on udp/{}",
        relay.url,
        quic_port.unwrap()
    );
    println!("Q2: relay certificate sha256 {fingerprint}");

    // Q2 + relayed traffic: A and B have no direct transports at all, so
    // the only way between them is the member relay, TLS pinned.
    let a = node_endpoint(
        a_key,
        vec![relay.url.clone()],
        quic_port,
        vec![fingerprint.clone()],
        true,
        None,
    )
    .await?;
    let b = node_endpoint(
        b_key,
        vec![relay.url.clone()],
        quic_port,
        vec![fingerprint.clone()],
        true,
        None,
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(10), a.online())
        .await
        .context("A never got online with the pinned member relay")?;
    tokio::spawn(serve(a.clone()));
    let a_addr = EndpointAddr::new(a.id()).with_relay_url(relay.url.clone());
    let connection = tokio::time::timeout(Duration::from_secs(10), b.connect(a_addr.clone(), ALPN))
        .await
        .context("B could not reach A through the relay in 10 s")??;
    let answer = echo(&connection, b"hello through the member relay").await?;
    println!(
        "Q2: pinned certificate: B reached A, echo {:?}, paths {}",
        String::from_utf8_lossy(&answer),
        describe_paths(&connection)
    );

    // Q2: a client pinning another fingerprint never gets the relay.
    let wrong = node_endpoint(
        SecretKey::generate(),
        vec![relay.url.clone()],
        quic_port,
        vec!["00".repeat(32)],
        true,
        None,
    )
    .await?;
    access.allow(wrong.id());
    let refused = tokio::time::timeout(Duration::from_secs(5), wrong.connect(a_addr.clone(), ALPN))
        .await;
    println!(
        "Q2: wrong pin: {}",
        match refused {
            Ok(Ok(_)) => "CONNECTED (unexpected)".to_owned(),
            Ok(Err(e)) => format!("refused: {e}"),
            Err(_) => "no connection within 5 s".to_owned(),
        }
    );

    // Q5: a client that is not a member is refused by the relay.
    let stranger = node_endpoint(
        SecretKey::generate(),
        vec![relay.url.clone()],
        quic_port,
        vec![fingerprint.clone()],
        true,
        None,
    )
    .await?;
    let refused =
        tokio::time::timeout(Duration::from_secs(5), stranger.connect(a_addr.clone(), ALPN)).await;
    println!(
        "Q5: non-member: {}",
        match refused {
            Ok(Ok(_)) => "CONNECTED (unexpected)".to_owned(),
            Ok(Err(e)) => format!("refused: {e}"),
            Err(_) => "no connection within 5 s".to_owned(),
        }
    );

    // Q2: plain HTTP works too, no certificate at all.
    let http_access = MembersOnly::default();
    let c_key = SecretKey::generate();
    let d_key = SecretKey::generate();
    http_access.allow(c_key.public());
    http_access.allow(d_key.public());
    let plain = spawn_relay(ip, 0, None, None, http_access).await?;
    let c = node_endpoint(c_key, vec![plain.url.clone()], None, vec![], true, None).await?;
    let d = node_endpoint(d_key, vec![plain.url.clone()], None, vec![], true, None).await?;
    tokio::spawn(serve(c.clone()));
    tokio::time::timeout(Duration::from_secs(10), c.online()).await?;
    let c_addr = EndpointAddr::new(c.id()).with_relay_url(plain.url.clone());
    let connection = tokio::time::timeout(Duration::from_secs(10), d.connect(c_addr, ALPN)).await??;
    let answer = echo(&connection, b"hello over plain http").await?;
    println!(
        "Q2: plain http relay {}: echo {:?}",
        plain.url,
        String::from_utf8_lossy(&answer)
    );

    for endpoint in [a, b, c, d, wrong, stranger, gateway] {
        endpoint.close().await;
    }
    relay.server.shutdown().await?;
    plain.server.shutdown().await?;
    Ok(())
}

// ----------------------------------------------------------------- docker

fn wait_for(path: &Path) -> String {
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && !text.trim().is_empty()
        {
            return text.trim().to_owned();
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// CPU seconds (user + system) this process used so far, and its RSS.
fn usage() -> (f64, u64) {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest.split_whitespace().collect())
        .unwrap_or_default();
    let ticks = |i: usize| fields.get(i).and_then(|f| f.parse::<f64>().ok()).unwrap_or(0.0);
    // Fields after the command: state is 0, utime 11, stime 12, rss 21.
    let cpu = (ticks(11) + ticks(12)) / 100.0;
    let rss_pages = ticks(21) as u64;
    (cpu, rss_pages * 4096)
}

async fn run_relay(shared: PathBuf, ip: IpAddr) -> anyhow::Result<()> {
    let access = MembersOnly(Default::default(), Some(shared.join("allow")));
    // The gateway's own endpoint, as in the daemon.
    let gateway = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .alpns(vec![ALPN.to_vec()])
        .bind_addr(SocketAddr::new(ip, 11204))?
        .bind()
        .await?;
    let relay = spawn_relay(ip, 80, Some(11204), Some(7842), access).await?;
    std::fs::write(shared.join("fingerprint"), relay.fingerprint.clone().unwrap())?;
    std::fs::write(shared.join("relay-url"), relay.url.to_string())?;
    println!(
        "relay {} next to endpoint {} on udp/11204",
        relay.url,
        gateway.id().fmt_short()
    );
    let (cpu0, _) = usage();
    let started = Instant::now();
    let mut last = (cpu0, started);
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let (cpu, rss) = usage();
        let now = Instant::now();
        println!(
            "relay usage: cpu {:.1}% over the last 5 s, rss {:.1} MiB",
            100.0 * (cpu - last.0) / now.duration_since(last.1).as_secs_f64(),
            rss as f64 / (1024.0 * 1024.0)
        );
        last = (cpu, now);
    }
}

async fn run_node(
    shared: PathBuf,
    name: String,
    peer: Option<String>,
    relay_only: bool,
    mb_per_s: u64,
) -> anyhow::Result<()> {
    let fingerprint = wait_for(&shared.join("fingerprint"));
    let url: RelayUrl = wait_for(&shared.join("relay-url")).parse()?;
    let key = SecretKey::generate();
    // Ask to be admitted, as a join does.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(shared.join("allow"))
        .and_then(|mut file| {
            use std::io::Write;
            writeln!(file, "{}", key.public())
        })?;
    // QAD=off: the relay's QUIC address discovery is not used.
    let qad = (std::env::var("QAD").as_deref() != Ok("off")).then_some(7842);
    let endpoint = node_endpoint(
        key,
        vec![url.clone()],
        qad,
        vec![fingerprint],
        relay_only,
        Some(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 11204)),
    )
    .await?;
    if tokio::time::timeout(Duration::from_secs(20), endpoint.online())
        .await
        .is_err()
    {
        println!("{name}: not online after 20 s (no address discovery?); going on");
    }
    println!("{name}: id {} addr {:?}", endpoint.id().fmt_short(), endpoint.addr());
    std::fs::write(shared.join(format!("{name}.id")), endpoint.id().to_string())?;
    let Some(peer) = peer else {
        serve(endpoint).await;
        return Ok(());
    };

    let peer_id: iroh::PublicKey = wait_for(&shared.join(format!("{peer}.id"))).parse()?;
    // Only the node id and the member relay: no address of the peer.
    let addr = EndpointAddr::new(peer_id).with_relay_url(url);
    let started = Instant::now();
    let connection = tokio::time::timeout(Duration::from_secs(20), endpoint.connect(addr, ALPN))
        .await
        .context("no connection within 20 s")??;
    let answer = echo(&connection, b"ping").await?;
    println!(
        "{name}: connected to {peer} in {:?}, echo {:?}, paths {}",
        started.elapsed(),
        String::from_utf8_lossy(&answer),
        describe_paths(&connection)
    );
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        println!(
            "{name}: after {:>2} s paths {}",
            started.elapsed().as_secs(),
            describe_paths(&connection)
        );
    }
    if mb_per_s > 0 {
        let mut send = connection.open_uni().await?;
        let chunk = vec![7u8; 100_000];
        let begin = Instant::now();
        let seconds = 10;
        for i in 0..(mb_per_s * 10 * seconds) {
            send.write_all(&chunk).await?;
            // Pace to mb_per_s.
            let due = Duration::from_millis(i * 100 / mb_per_s);
            if let Some(wait) = due.checked_sub(begin.elapsed()) {
                tokio::time::sleep(wait).await;
            }
        }
        send.finish()?;
        let elapsed = begin.elapsed().as_secs_f64();
        println!(
            "{name}: sent {} MB in {elapsed:.1} s = {:.1} MB/s, paths {}",
            mb_per_s * seconds,
            (mb_per_s * seconds) as f64 / elapsed,
            describe_paths(&connection)
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    connection.close(0u32.into(), b"done");
    endpoint.close().await;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().any(|arg| arg == name);
    let value = |name: &str| {
        args.iter()
            .position(|arg| arg == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let positional: Vec<&String> = args
        .iter()
        .enumerate()
        .filter(|(i, arg)| {
            !arg.starts_with("--") && (*i == 0 || args[i - 1] != "--mb-per-s")
        })
        .map(|(_, arg)| arg)
        .collect();
    match positional.first().map(|s| s.as_str()) {
        Some("local") => local().await,
        Some("relay") => {
            run_relay(
                PathBuf::from(positional[1]),
                positional[2].parse().context("relay <shared dir> <ip>")?,
            )
            .await
        }
        Some("node") => {
            run_node(
                PathBuf::from(positional[1]),
                positional[2].clone(),
                positional.get(3).map(|s| (*s).clone()),
                flag("--relay-only"),
                value("--mb-per-s").map_or(Ok(0), |v| v.parse())?,
            )
            .await
        }
        _ => anyhow::bail!("usage: spike-s4 local | relay <dir> <ip> | node <dir> <name> [<peer>]"),
    }
}
