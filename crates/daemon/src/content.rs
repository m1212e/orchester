//! Fetches the content of document entries that iroh-docs synced without
//! it.
//!
//! iroh-docs downloads an entry's content from the peer it got the entry
//! from, or later when a neighbour announces that it has it. A node that
//! receives an entry from a peer still downloading its content, after that
//! peer's announcement went out, never gets the content: the entry stays
//! unreadable, and a member whose report it is stays unknown. So every node
//! looks for such entries now and then and fetches their content from the
//! members.

use iroh::PublicKey;
use iroh_blobs::api::Store as BlobsStore;
use iroh_blobs::api::blobs::BlobStatus;
use iroh_blobs::api::downloader::Downloader;
use iroh_docs::api::Doc;
use iroh_docs::store::Query;
use n0_future::StreamExt;
use std::collections::BTreeSet;

/// How often a node looks for entries without content.
const EVERY: std::time::Duration = std::time::Duration::from_secs(3);

/// Fetches the registry's missing content from the other members every few
/// seconds.
pub(crate) async fn keep_registry_complete(
    registry: crate::node_registry::NodeRegistry,
    endpoint: iroh::Endpoint,
) {
    let downloader = registry.blobs().downloader(&endpoint);
    let own_id = endpoint.id();
    let mut every = tokio::time::interval(EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let fetched = async {
            let providers = registry
                .peers(own_id)
                .await?
                .into_iter()
                .map(|peer| peer.id)
                .collect();
            fetch_missing(registry.doc(), registry.blobs(), &downloader, providers).await
        }
        .await;
        match fetched {
            Ok(0) => {}
            Ok(fetched) => tracing::info!(fetched, "fetched registry content a sync left out"),
            Err(e) => tracing::debug!(error = %e, "could not look for missing registry content"),
        }
    }
}

/// Fetches from `providers` the content of every entry of `doc` that is not
/// in `blobs`; returns how many it fetched.
pub(crate) async fn fetch_missing(
    doc: &Doc,
    blobs: &BlobsStore,
    downloader: &Downloader,
    providers: Vec<PublicKey>,
) -> anyhow::Result<usize> {
    let stream = doc.get_many(Query::all().build()).await?;
    let mut stream = std::pin::pin!(stream);
    let mut missing = BTreeSet::new();
    while let Some(entry) = stream.next().await.transpose()? {
        // An empty entry (a deletion) has no content to fetch.
        if entry.content_len() == 0 {
            continue;
        }
        let hash = entry.content_hash();
        if !matches!(
            blobs.blobs().status(hash).await?,
            BlobStatus::Complete { .. }
        ) {
            missing.insert(hash);
        }
    }
    if missing.is_empty() || providers.is_empty() {
        return Ok(0);
    }
    let mut fetched = 0;
    for hash in missing {
        match downloader.download(hash, providers.clone()).await {
            Ok(()) => fetched += 1,
            Err(e) => tracing::debug!(%hash, error = %e, "could not fetch an entry's content"),
        }
    }
    Ok(fetched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_node, test_node_with_lookup};

    #[tokio::test]
    async fn content_missing_after_a_sync_is_fetched_from_a_provider() {
        let provider = test_node().await;
        let lookup = iroh::address_lookup::MemoryLookup::new();
        lookup.add_endpoint_info(provider.endpoint.addr());
        let node = test_node_with_lookup(Some(lookup)).await;
        let content = b"a node report".to_vec();
        let tag = provider.blobs.add_bytes(content.clone()).await.unwrap();
        // An entry whose content this node does not have, as a sync leaves it.
        let doc = node.docs.create().await.unwrap();
        let author = node.docs.author_default().await.unwrap();
        doc.set_hash(author, b"nodes/x".to_vec(), tag.hash, content.len() as u64)
            .await
            .unwrap();
        let downloader = node.blobs.downloader(&node.endpoint);

        let fetched = fetch_missing(&doc, &node.blobs, &downloader, vec![provider.id()])
            .await
            .unwrap();

        assert_eq!(fetched, 1);
        let here = node.blobs.blobs().get_bytes(tag.hash).await.unwrap();
        assert_eq!(here.as_ref(), content.as_slice());
        assert_eq!(
            fetch_missing(&doc, &node.blobs, &downloader, vec![provider.id()])
                .await
                .unwrap(),
            0
        );
    }
}
