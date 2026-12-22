//! Fetches the content of document entries that iroh-docs synced without
//! it.
//!
//! iroh-docs downloads an entry's content from the peer it got the entry
//! from, or later when a neighbour announces that it has it. A node that
//! receives an entry from a peer still downloading its content, after that
//! peer's announcement went out, never gets the content: the entry stays
//! unreadable, and a member whose report it is stays unknown. The same
//! happens when a download fails: iroh-docs gives a provider 1 s to connect,
//! which a busy machine misses, and does not try again. So every node looks
//! for such entries in the registry and the state document now and then
//! and fetches their content from the members, the nodes it joined through
//! and the peers it synced the document with: a node whose sync left out
//! every member's report lists no member to ask.

use iroh::PublicKey;
use iroh_blobs::Hash;
use iroh_blobs::api::Store as BlobsStore;
use iroh_blobs::api::blobs::BlobStatus;
use iroh_blobs::api::downloader::Downloader;
use iroh_docs::api::Doc;
use iroh_docs::store::Query;
use n0_future::StreamExt;
use std::collections::BTreeSet;

/// How often a node looks for entries without content.
const EVERY: std::time::Duration = std::time::Duration::from_secs(3);

/// How long a download may take to connect to a provider. iroh-blobs'
/// default of 1 s is what fails the downloads of a first sync on a busy
/// machine.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A downloader that gives providers [`CONNECT_TIMEOUT`] to answer.
pub(crate) fn downloader(blobs: &BlobsStore, endpoint: &iroh::Endpoint) -> Downloader {
    Downloader::new_with_opts(
        blobs,
        endpoint,
        iroh_blobs::util::connection_pool::Options {
            connect_timeout: CONNECT_TIMEOUT,
            ..Default::default()
        },
    )
}

/// How long a download waits after a failed attempt before it asks the
/// providers again.
const RETRY_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// Downloads `hash` from the peers `providers` lists, listing them again and
/// retrying every [`RETRY_EVERY`] after a failed attempt (a provider may be
/// restarting, or not connect in time) until `within` passed; then fails
/// with the last attempt's error.
pub(crate) async fn download_within<F>(
    downloader: &Downloader,
    hash: Hash,
    mut providers: impl FnMut() -> F,
    within: std::time::Duration,
) -> anyhow::Result<()>
where
    F: std::future::Future<Output = anyhow::Result<Vec<PublicKey>>>,
{
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let failed = match providers().await {
            Ok(providers) if providers.is_empty() => anyhow::anyhow!("no peer to download from"),
            Ok(providers) => {
                match tokio::time::timeout_at(deadline, downloader.download(hash, providers)).await
                {
                    Ok(Ok(())) => return Ok(()),
                    Ok(Err(e)) => anyhow::anyhow!("{e:#}"),
                    Err(_) => anyhow::anyhow!("the download did not finish in time"),
                }
            }
            Err(e) => e,
        };
        if tokio::time::Instant::now() + RETRY_EVERY >= deadline {
            return Err(failed);
        }
        tracing::debug!(%hash, error = %failed, "a download failed; trying again");
        tokio::time::sleep(RETRY_EVERY).await;
    }
}

/// Fetches the registry's missing content every few seconds from the
/// members, the peers the node joined through and the peers it synced the
/// registry with; tells the registry's watchers when content arrived.
pub(crate) async fn keep_registry_complete(
    registry: crate::node_registry::NodeRegistry,
    endpoint: iroh::Endpoint,
) {
    let downloader = downloader(registry.blobs(), &endpoint);
    let own_id = endpoint.id();
    let mut every = tokio::time::interval(EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let fetched = async {
            let providers = registry.content_providers(own_id).await?;
            fetch_missing(registry.doc(), registry.blobs(), &downloader, providers).await
        }
        .await;
        match fetched {
            Ok(0) => {}
            Ok(fetched) => {
                tracing::info!(fetched, "fetched registry content a sync left out");
                registry.content_fetched();
            }
            Err(e) => tracing::debug!(error = %e, "could not look for missing registry content"),
        }
    }
}

/// Fetches the state document's missing content every few seconds from the
/// registry's providers and the peers the node synced the document with,
/// and folds what arrived.
pub(crate) async fn keep_state_complete(
    state: crate::cluster_state::ClusterState,
    registry: crate::node_registry::NodeRegistry,
    endpoint: iroh::Endpoint,
) {
    let downloader = downloader(registry.blobs(), &endpoint);
    let own_id = endpoint.id();
    let mut every = tokio::time::interval(EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let fetched = async {
            let mut providers = registry.content_providers(own_id).await?;
            if let Some(doc) = state.doc() {
                for peer in sync_peers(doc).await {
                    if peer != own_id && !providers.contains(&peer) {
                        providers.push(peer);
                    }
                }
            }
            state.fetch_missing(&downloader, providers).await
        }
        .await;
        match fetched {
            Ok(0) => {}
            Ok(fetched) => tracing::info!(fetched, "fetched operations a sync left out"),
            Err(e) => tracing::debug!(error = %e, "could not look for missing operations"),
        }
    }
}

/// How often a node syncs both documents with every member again.
const RESYNC_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// Syncs the registry and the state document with every listed member
/// every [`RESYNC_EVERY`]. iroh-docs syncs only when a document's gossip
/// swarm brings a neighbour up; a node cut off from every member (a
/// partition, a network outage) has no neighbour left to bring it back.
pub(crate) async fn keep_synced(
    state: crate::cluster_state::ClusterState,
    registry: crate::node_registry::NodeRegistry,
    own_id: PublicKey,
) {
    let mut every = tokio::time::interval(RESYNC_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick is now, right after the start's own sync.
    every.tick().await;
    loop {
        every.tick().await;
        let synced = async {
            let peers = registry.peers(own_id).await?;
            if peers.is_empty() {
                return Ok(());
            }
            registry.doc().start_sync(peers.clone()).await?;
            if let Some(doc) = state.doc() {
                doc.start_sync(peers).await?;
            }
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = synced {
            tracing::debug!(error = %e, "could not sync the documents again");
        }
    }
}

/// The peers `doc` synced with, as iroh-docs remembers them.
pub(crate) async fn sync_peers(doc: &Doc) -> Vec<PublicKey> {
    match doc.get_sync_peers().await {
        Ok(peers) => peers
            .unwrap_or_default()
            .iter()
            .filter_map(|peer| PublicKey::from_bytes(peer).ok())
            .collect(),
        Err(e) => {
            tracing::debug!(error = %e, "could not read a document's sync peers");
            Vec::new()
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
    let missing = missing(doc, blobs).await?;
    Ok(fetch(downloader, missing, providers).await)
}

/// The content hashes of the entries of `doc` that are not in `blobs`.
pub(crate) async fn missing(doc: &Doc, blobs: &BlobsStore) -> anyhow::Result<BTreeSet<Hash>> {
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
    Ok(missing)
}

/// Fetches each of `missing` from `providers`; returns how many it fetched.
pub(crate) async fn fetch(
    downloader: &Downloader,
    missing: BTreeSet<Hash>,
    providers: Vec<PublicKey>,
) -> usize {
    if providers.is_empty() {
        return 0;
    }
    let mut fetched = 0;
    for hash in missing {
        match downloader.download(hash, providers.clone()).await {
            Ok(()) => fetched += 1,
            Err(e) => tracing::debug!(%hash, error = %e, "could not fetch an entry's content"),
        }
    }
    fetched
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_node, test_node_with_lookup};

    #[tokio::test]
    async fn a_download_is_retried_until_the_provider_serves_it() {
        let (provider, serving) = crate::test_support::test_node_serving_blobs_later().await;
        let lookup = iroh::address_lookup::MemoryLookup::new();
        lookup.add_endpoint_info(provider.endpoint.addr());
        let node = test_node_with_lookup(Some(lookup)).await;
        let content = b"a new binary".to_vec();
        let tag = provider.blobs.add_bytes(content.clone()).await.unwrap();
        let downloader = downloader(&node.blobs, &node.endpoint);
        // The provider is restarting: it serves nothing for a while.
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            serving.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let id = provider.id();

        download_within(
            &downloader,
            tag.hash,
            || async move { Ok(vec![id]) },
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap();

        let here = node.blobs.blobs().get_bytes(tag.hash).await.unwrap();
        assert_eq!(here.as_ref(), content.as_slice());
    }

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
        let downloader = downloader(&node.blobs, &node.endpoint);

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
