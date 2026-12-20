use iroh::PublicKey;
use iroh_blobs::api::Store as BlobsStore;
use iroh_docs::api::{Doc, DocsApi};
use iroh_docs::store::Query;
use iroh_docs::AuthorId;
use n0_future::StreamExt;
use serde::{Deserialize, Serialize};

const NODES_PREFIX: &[u8] = b"nodes/";

/// Envelope described in orchester.md §3 for cluster-state mutations. This is
/// a fields-only stub — signing and verification are not implemented (see
/// PLAN.md Phase D4) and nothing in this module produces or checks one yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedOperation {
    pub schema_version: u16,
    pub payload: Vec<u8>,
    pub key_fingerprint: String,
    pub signature: Vec<u8>,
    pub timestamp: u64,
}

/// A single node's record in the node registry document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeRegistryEntry {
    pub node_id: [u8; 32],
    pub capabilities: Vec<String>,
}

/// A local iroh-docs document holding the cluster's node registry.
///
/// This does not yet sync across nodes: the namespace is created fresh each
/// time and isn't persisted or shared via a ticket/join flow. It only proves
/// out the local read/write plumbing that a future join flow will build on.
pub struct NodeRegistry {
    blobs: BlobsStore,
    doc: Doc,
    author: AuthorId,
}

impl NodeRegistry {
    pub async fn open_or_create(docs: &DocsApi, blobs: &BlobsStore) -> anyhow::Result<Self> {
        let doc = docs.create().await?;
        let author = docs.author_default().await?;
        Ok(Self {
            blobs: blobs.clone(),
            doc,
            author,
        })
    }

    pub async fn register_self(
        &self,
        node_id: PublicKey,
        capabilities: Vec<String>,
    ) -> anyhow::Result<()> {
        let entry = NodeRegistryEntry {
            node_id: *node_id.as_bytes(),
            capabilities,
        };
        let value = postcard::to_stdvec(&entry)?;
        self.doc
            .set_bytes(self.author, registry_key(&node_id), value)
            .await?;
        Ok(())
    }

    pub async fn list_nodes(&self) -> anyhow::Result<Vec<NodeRegistryEntry>> {
        let stream = self.doc.get_many(Query::key_prefix(NODES_PREFIX)).await?;
        let mut stream = std::pin::pin!(stream);
        let mut entries = Vec::new();
        while let Some(entry) = stream.next().await.transpose()? {
            let bytes = self.blobs.blobs().get_bytes(entry.content_hash()).await?;
            entries.push(postcard::from_bytes(&bytes)?);
        }
        Ok(entries)
    }
}

fn registry_key(node_id: &PublicKey) -> Vec<u8> {
    let mut key = NODES_PREFIX.to_vec();
    key.extend_from_slice(node_id.to_string().as_bytes());
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh_docs::protocol::Docs;
    use iroh_gossip::net::Gossip;

    #[tokio::test]
    async fn register_self_then_list_nodes_round_trips() {
        let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::N0)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .expect("endpoint should bind");
        let blobs = iroh_blobs::store::mem::MemStore::new();
        let gossip = Gossip::builder().spawn(endpoint.clone());
        let docs = Docs::memory()
            .spawn(endpoint.clone(), (*blobs).clone(), gossip)
            .await
            .expect("docs engine should spawn");

        let registry = NodeRegistry::open_or_create(&docs, &blobs)
            .await
            .expect("registry should open");

        let node_id = endpoint.id();
        registry
            .register_self(node_id, vec!["test".to_string()])
            .await
            .expect("register_self should succeed");

        let nodes = registry.list_nodes().await.expect("list_nodes should succeed");

        assert_eq!(
            nodes,
            vec![NodeRegistryEntry {
                node_id: *node_id.as_bytes(),
                capabilities: vec!["test".to_string()],
            }]
        );
    }
}
