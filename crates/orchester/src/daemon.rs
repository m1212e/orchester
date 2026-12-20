use clap::{Args, ValueEnum};
use config::AppConfig;
use db::Db;
use iroh::{
    SecretKey,
    endpoint::{Connection, presets},
    protocol::{AcceptError, ProtocolHandler, Router},
};
use iroh_blobs::{BlobsProtocol, ALPN as BLOBS_ALPN, store::mem::MemStore};
use iroh_docs::{ALPN as DOCS_ALPN, protocol::Docs};
use iroh_gossip::{ALPN as GOSSIP_ALPN, net::Gossip};

use crate::node_registry::NodeRegistry;

/// ALPN identifying the orchester peer protocol. Bumping the version breaks
/// compatibility with nodes running an older/newer daemon.
const ALPN: &[u8] = b"orchester/peer/0";

#[derive(ValueEnum, Clone, Debug)]
pub enum WgBackend {
    Boringtun,
    Kernel,
}

#[derive(Args, Debug)]
pub struct DaemonArgs {
    #[arg(long, value_enum, default_value_t = WgBackend::Boringtun, help = "The WireGuard backend to use")]
    pub wg_backend: WgBackend,
}

pub async fn handle(_args: &DaemonArgs, db: &Db, config: &AppConfig) -> anyhow::Result<()> {
    let secret_key = load_or_create_secret_key(db)?;

    let endpoint = iroh::Endpoint::builder(presets::N0)
        .secret_key(secret_key)
        .bind_addr(std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            config.iroh_port,
        ))?
        .bind()
        .await?;

    tracing::info!(node_id = %endpoint.id(), "starting orchester daemon");

    // The blob store backs iroh-docs' content-addressed values; it isn't
    // persisted yet since the registry's doc namespace itself isn't
    // persisted across restarts (see NodeRegistry's doc comment).
    let blobs = MemStore::new();
    let gossip = Gossip::builder().spawn(endpoint.clone());
    std::fs::create_dir_all(config.iroh_docs_path())?;
    let docs = Docs::persistent(config.iroh_docs_path())
        .spawn(endpoint.clone(), (*blobs).clone(), gossip.clone())
        .await?;

    let node_registry = NodeRegistry::open_or_create(&docs, &blobs).await?;
    node_registry.register_self(endpoint.id(), Vec::new()).await?;

    let router = Router::builder(endpoint)
        .accept(ALPN, PeerProtocol)
        .accept(BLOBS_ALPN, BlobsProtocol::new(&blobs, None))
        .accept(GOSSIP_ALPN, gossip)
        .accept(DOCS_ALPN, docs)
        .spawn();

    tracing::info!(
        nodes = ?node_registry.list_nodes().await?,
        "registered self in the local node registry"
    );

    tracing::info!("listening, press ctrl-c to stop");
    tokio::signal::ctrl_c().await?;

    tracing::info!("shutting down");
    router.shutdown().await?;

    Ok(())
}

fn load_or_create_secret_key(db: &Db) -> anyhow::Result<SecretKey> {
    let store = db.node_key();

    if let Some(bytes) = store.get()? {
        return Ok(SecretKey::from_bytes(&bytes));
    }

    let secret_key = SecretKey::generate();
    store.set(&secret_key.to_bytes())?;
    Ok(secret_key)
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

        router.shutdown().await.expect("router should shut down cleanly");
    }
}
