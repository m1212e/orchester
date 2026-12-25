//! Asks who answers at an address. After a power cut a cluster's nodes can
//! come back with each other's addresses, and two sites can use the same
//! private ones. iroh sends to every address it knows of a member at once
//! and fails for good if another node answers first, so the daemon gives it
//! only addresses where it has just met that member.

use anyhow::Context;
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{PublicKey, SecretKey};
use noq::crypto::rustls::QuicClientConfig;
use rustls::client::AlwaysResolvesClientRawPublicKeys;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{
    CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::sign::CertifiedKey;
use rustls::{DigitallySignedStruct, SignatureScheme};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Open to everyone: the answer is the handshake itself.
pub(crate) const ALPN: &[u8] = b"orchester/who/1";
/// How long an address has to answer: a few round trips around the world,
/// and one packet that is lost.
const ANSWER: Duration = Duration::from_secs(3);
/// What an ed25519 key begins with in DER (RFC 8410): a public one, as
/// iroh's certificates are, and a private one.
const PUBLIC: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];
const PRIVATE: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// The other end: the handshake proved who this node is.
#[derive(Debug, Clone)]
pub(crate) struct Here;

impl ProtocolHandler for Here {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        connection.close(0u32.into(), b"here");
        Ok(())
    }
}

/// Asks from sockets and with a key of its own, so nothing it learns
/// reaches the node's endpoint.
#[derive(Debug, Clone)]
pub(crate) struct Asker {
    v4: noq::Endpoint,
    /// Missing on hosts without IPv6.
    v6: Option<noq::Endpoint>,
    provider: Arc<CryptoProvider>,
    /// iroh wants a key of whoever connects.
    key: Arc<CertifiedKey>,
}

impl Asker {
    pub(crate) fn new() -> anyhow::Result<Self> {
        let bind = |ip: IpAddr| noq::Endpoint::client(SocketAddr::new(ip, 0));
        let secret = SecretKey::generate();
        let public = [&PUBLIC[..], secret.public().as_bytes()].concat();
        let private = [&PRIVATE[..], &secret.to_bytes()].concat();
        let private =
            rustls::crypto::ring::sign::any_eddsa_type(&PrivatePkcs8KeyDer::from(private))?;
        Ok(Self {
            v4: bind(Ipv4Addr::UNSPECIFIED.into())?,
            v6: bind(Ipv6Addr::UNSPECIFIED.into()).ok(),
            provider: iroh_relay::tls::default_provider(),
            key: Arc::new(CertifiedKey::new(vec![public.into()], private)),
        })
    }

    /// The node that answers at `addr` and proved that it has its key.
    pub(crate) async fn who_is_at(&self, addr: SocketAddr) -> Option<PublicKey> {
        tokio::time::timeout(ANSWER, self.ask(addr))
            .await
            .ok()?
            .inspect_err(|e| tracing::debug!(%addr, "no node answers: {e:#}"))
            .ok()?
    }

    async fn ask(&self, addr: SocketAddr) -> anyhow::Result<Option<PublicKey>> {
        let endpoint = match addr {
            SocketAddr::V4(_) => &self.v4,
            SocketAddr::V6(_) => self.v6.as_ref().context("this host has no IPv6")?,
        };
        let shown = Arc::new(Shown {
            key: OnceLock::new(),
            provider: self.provider.clone(),
        });
        // The name says nothing: whoever is there answers.
        let connection = endpoint
            .connect_with(self.config(shown.clone())?, addr, "who.invalid")?
            .await?;
        // Leaving earlier would look like a failure to the other end.
        connection.closed().await;
        Ok(shown.key.get().copied())
    }

    fn config(&self, shown: Arc<Shown>) -> anyhow::Result<noq::ClientConfig> {
        let own_key = AlwaysResolvesClientRawPublicKeys::new(self.key.clone());
        let mut tls = rustls::ClientConfig::builder_with_provider(self.provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(shown)
            .with_client_cert_resolver(Arc::new(own_key));
        tls.alpn_protocols = vec![ALPN.to_vec()];
        // A resumed session would show no key.
        tls.resumption = rustls::client::Resumption::disabled();
        let quic = QuicClientConfig::try_from(tls)?;
        let mut config = noq::ClientConfig::new(Arc::new(quic));
        // iroh warns about connections without its extensions.
        let mut transport = noq::TransportConfig::default();
        transport.max_concurrent_multipath_paths(8);
        transport.max_remote_nat_traversal_addresses(32);
        config.transport_config(Arc::new(transport));
        Ok(config)
    }
}

/// Accepts every node's key and remembers it. The handshake fails unless
/// the node signs with it.
#[derive(Debug)]
struct Shown {
    key: OnceLock<PublicKey>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Shown {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let key = end_entity
            .strip_prefix(&PUBLIC)
            .and_then(|key| key.try_into().ok())
            .and_then(|key| PublicKey::from_bytes(key).ok())
            .ok_or(rustls::CertificateError::BadEncoding)?;
        let _ = self.key.set(key);
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::PeerIncompatible::Tls12NotOffered.into())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(cert.as_ref()),
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::endpoint::presets;
    use iroh::protocol::Router;

    #[tokio::test]
    async fn a_node_says_who_it_is() {
        let endpoint = iroh::Endpoint::bind(presets::Minimal).await.unwrap();
        let port = endpoint.bound_sockets()[0].port();
        let node = Router::builder(endpoint).accept(ALPN, Here).spawn();
        let asker = Asker::new().unwrap();

        let answer = asker.who_is_at((Ipv4Addr::LOCALHOST, port).into()).await;

        assert_eq!(answer, Some(node.endpoint().id()));
    }

    #[tokio::test]
    async fn nobody_is_where_nothing_answers() {
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let asker = Asker::new().unwrap();

        assert_eq!(asker.who_is_at(silent.local_addr().unwrap()).await, None);
    }
}
