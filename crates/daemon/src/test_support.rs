//! In-process nodes for the daemon's unit tests: an iroh endpoint, docs and
//! blobs in memory, and a database in a temporary directory.

use db::Db;
use iroh::{PublicKey, SecretKey};
use iroh_docs::protocol::Docs;
use iroh_gossip::net::Gossip;
use ssh_key::PrivateKey;

use crate::cluster_id::ClusterId;
use crate::node_registry::NodeRegistry;

pub(crate) struct TestNode {
    pub(crate) _dir: tempfile::TempDir,
    pub(crate) db: Db,
    pub(crate) key: SecretKey,
    pub(crate) endpoint: iroh::Endpoint,
    pub(crate) blobs: iroh_blobs::store::mem::MemStore,
    pub(crate) docs: Docs,
    pub(crate) gossip: Gossip,
    pub(crate) _router: iroh::protocol::Router,
}

impl TestNode {
    pub(crate) fn id(&self) -> PublicKey {
        self.endpoint.id()
    }

    /// Initializes a cluster on this node, as `orchester init` does.
    pub(crate) fn found(&self, key: &PrivateKey) -> ClusterId {
        let cluster_id = ClusterId::founded_by(self.id());
        self.db
            .enter_cluster(key.public_key(), cluster_id.as_bytes(), None)
            .unwrap();
        cluster_id
    }

    pub(crate) async fn registry(&self) -> NodeRegistry {
        NodeRegistry::open(&self.db, &self.docs, &self.blobs, &self.key)
            .await
            .unwrap()
            .0
    }
}

pub(crate) async fn test_node() -> TestNode {
    test_node_with_lookup(None).await
}

/// A test node; with `lookup`, its endpoint finds other nodes only through
/// it (no n0 services, no relays).
pub(crate) async fn test_node_with_lookup(
    lookup: Option<iroh::address_lookup::MemoryLookup>,
) -> TestNode {
    let dir = tempfile::tempdir().unwrap();
    let config = orchester_config::AppConfig {
        data_dir: dir.path().join("data").to_string_lossy().into_owned(),
        ..Default::default()
    };
    let db = Db::open(&config).unwrap();
    let key = crate::node_identity::load_or_create(&db).unwrap();
    let builder = match lookup {
        Some(lookup) => {
            iroh::Endpoint::builder(iroh::endpoint::presets::Minimal).address_lookup(lookup)
        }
        None => iroh::Endpoint::builder(iroh::endpoint::presets::N0),
    };
    let endpoint = builder
        .secret_key(key.clone())
        .relay_mode(iroh::RelayMode::Disabled)
        .bind()
        .await
        .expect("endpoint should bind");
    let blobs = iroh_blobs::store::mem::MemStore::new();
    let gossip = Gossip::builder()
        .max_message_size(crate::gossip::MAX_GOSSIP_FRAME)
        .spawn(endpoint.clone());
    let docs = Docs::memory()
        .spawn(endpoint.clone(), (*blobs).clone(), gossip.clone())
        .await
        .expect("docs engine should spawn");
    // Serves the document, so another test node can sync with this one.
    let router = iroh::protocol::Router::builder(endpoint.clone())
        .accept(
            iroh_blobs::ALPN,
            iroh_blobs::BlobsProtocol::new(&blobs, None),
        )
        .accept(iroh_gossip::ALPN, gossip.clone())
        .accept(iroh_docs::ALPN, docs.clone())
        .spawn();

    TestNode {
        _dir: dir,
        db,
        key,
        endpoint,
        blobs,
        docs,
        gossip,
        _router: router,
    }
}
