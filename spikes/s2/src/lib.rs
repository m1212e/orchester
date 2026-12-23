//! Spike S2: can iroh-docs refuse remote entries during sync?
//!
//! Two in-process nodes, each with its own endpoint, blobs store and docs
//! engine, like the orchester daemon (`crates/daemon/src/lib.rs`). Node A
//! plays a compromised member that writes junk; node B syncs from A's ticket.
//!
//! Run: `cargo test --release -- --nocapture --test-threads 1`

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use iroh::endpoint::presets;
    use iroh::protocol::Router;
    use iroh_blobs::store::fs::FsStore;
    use iroh_docs::api::Doc;
    use iroh_docs::api::protocol::{AddrInfoOptions, ShareMode};
    use iroh_docs::engine::LiveEvent;
    use iroh_docs::protocol::Docs;
    use iroh_docs::store::{DownloadPolicy, FilterKind, Query};
    use iroh_docs::{AuthorId, DocTicket};
    use iroh_gossip::net::Gossip;
    use n0_future::StreamExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    struct Node {
        dir: tempfile::TempDir,
        blobs: FsStore,
        docs: Docs,
        _router: Router,
    }

    impl Node {
        /// A node with persistent stores, as the daemon runs them.
        async fn new() -> Node {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = iroh::Endpoint::builder(presets::Minimal)
                .bind()
                .await
                .unwrap();
            let blobs = FsStore::load(dir.path().join("blobs")).await.unwrap();
            let gossip = Gossip::builder().spawn(endpoint.clone());
            std::fs::create_dir_all(dir.path().join("docs")).unwrap();
            let docs = Docs::persistent(dir.path().join("docs"))
                .spawn(endpoint.clone(), (*blobs).clone(), gossip.clone())
                .await
                .unwrap();
            let router = Router::builder(endpoint.clone())
                .accept(
                    iroh_blobs::ALPN,
                    iroh_blobs::BlobsProtocol::new(&blobs, None),
                )
                .accept(iroh_gossip::ALPN, gossip)
                .accept(iroh_docs::ALPN, docs.clone())
                .spawn();
            Node {
                dir,
                blobs,
                docs,
                _router: router,
            }
        }

        fn disk(&self) -> (u64, u64) {
            (
                dir_size(&self.dir.path().join("docs")),
                dir_size(&self.dir.path().join("blobs")),
            )
        }
    }

    fn dir_size(path: &Path) -> u64 {
        let mut total = 0;
        let mut stack: Vec<PathBuf> = vec![path.to_owned()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let meta = entry.metadata().unwrap();
                if meta.is_dir() {
                    stack.push(entry.path());
                } else {
                    total += meta.len();
                }
            }
        }
        total
    }

    async fn count(doc: &Doc, query: impl Into<Query>) -> usize {
        let stream = doc.get_many(query).await.unwrap();
        let mut stream = std::pin::pin!(stream);
        let mut n = 0;
        while let Some(entry) = stream.next().await {
            entry.unwrap();
            n += 1;
        }
        n
    }

    /// Imports the ticket on `node` (after setting `policy`, if any) and
    /// waits until the first sync and its content downloads are done.
    async fn sync_from(node: &Node, ticket: DocTicket, policy: Option<DownloadPolicy>) -> Doc {
        let doc = node
            .docs
            .import_namespace(ticket.capability.clone())
            .await
            .unwrap();
        if let Some(policy) = policy {
            doc.set_download_policy(policy).await.unwrap();
        }
        resync(&doc, ticket).await;
        doc
    }

    async fn resync(doc: &Doc, ticket: DocTicket) {
        let mut events = doc.subscribe().await.unwrap();
        doc.start_sync(ticket.nodes).await.unwrap();
        let mut synced = false;
        while let Some(event) = events.next().await {
            match event.unwrap() {
                LiveEvent::SyncFinished(sync) => {
                    sync.result.unwrap();
                    synced = true;
                }
                LiveEvent::PendingContentReady if synced => return,
                _ => {}
            }
        }
        panic!("events ended before the sync finished");
    }

    async fn share(doc: &Doc) -> DocTicket {
        doc.share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
            .await
            .unwrap()
    }

    /// Q1: nothing in the insert path asks the application. Any key, any
    /// author, any size goes in; the only checks are signatures, namespace
    /// and a timestamp at most 10 minutes ahead.
    #[tokio::test]
    async fn remote_entries_of_any_author_key_and_size_are_inserted() {
        let a = Node::new().await;
        let b = Node::new().await;
        let doc_a = a.docs.create().await.unwrap();
        let junk: AuthorId = a.docs.author_create().await.unwrap();

        let big = vec![7u8; 8 * 1024 * 1024];
        doc_a
            .set_bytes(junk, Bytes::from_static(b"members/x"), b"garbage".to_vec())
            .await
            .unwrap();
        doc_a
            .set_bytes(junk, vec![b'k'; 4096], b"long key".to_vec())
            .await
            .unwrap();
        doc_a
            .set_bytes(junk, Bytes::from_static(b"big"), big.clone())
            .await
            .unwrap();
        // An entry claiming 1 TiB of content that nobody has.
        let phantom = iroh_blobs::Hash::new(b"nobody has this");
        doc_a
            .set_hash(junk, Bytes::from_static(b"phantom"), phantom, 1 << 40)
            .await
            .unwrap();

        let doc_b = sync_from(&b, share(&doc_a).await, None).await;

        assert_eq!(count(&doc_b, Query::author(junk)).await, 4);
        let big_entry = doc_b
            .get_exact(junk, Bytes::from_static(b"big"), false)
            .await
            .unwrap()
            .unwrap();
        let got = b
            .blobs
            .blobs()
            .get_bytes(big_entry.content_hash())
            .await
            .unwrap();
        assert_eq!(
            got.len(),
            big.len(),
            "8 MiB of content downloaded without a limit"
        );
        let phantom_entry = doc_b
            .get_exact(junk, Bytes::from_static(b"phantom"), false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(phantom_entry.content_len(), 1 << 40);
        assert!(b.blobs.blobs().get_bytes(phantom).await.is_err());
        println!("Q1: B inserted all 4 junk entries (4 KiB key, 8 MiB content, 1 TiB phantom)");
    }

    /// Q1 (partial): a download policy keeps B from downloading content of
    /// keys outside a prefix. The entries themselves are still inserted.
    #[tokio::test]
    async fn a_download_policy_skips_content_but_not_entries() {
        let a = Node::new().await;
        let b = Node::new().await;
        let doc_a = a.docs.create().await.unwrap();
        let junk = a.docs.author_create().await.unwrap();
        doc_a
            .set_bytes(junk, Bytes::from_static(b"nodes/x"), b"report".to_vec())
            .await
            .unwrap();
        doc_a
            .set_bytes(junk, Bytes::from_static(b"junk/1"), vec![1u8; 1024 * 1024])
            .await
            .unwrap();

        let policy =
            DownloadPolicy::NothingExcept(vec![FilterKind::Prefix(Bytes::from_static(b"nodes/"))]);
        let doc_b = sync_from(&b, share(&doc_a).await, Some(policy)).await;

        assert_eq!(count(&doc_b, Query::all()).await, 2);
        let junk_entry = doc_b
            .get_exact(junk, Bytes::from_static(b"junk/1"), false)
            .await
            .unwrap()
            .unwrap();
        assert!(
            b.blobs
                .blobs()
                .get_bytes(junk_entry.content_hash())
                .await
                .is_err()
        );
        let report = doc_b
            .get_exact(junk, Bytes::from_static(b"nodes/x"), false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            &b.blobs
                .blobs()
                .get_bytes(report.content_hash())
                .await
                .unwrap()[..],
            b"report"
        );
        println!(
            "Q1: with NothingExcept([nodes/]) B holds both entries but only the nodes/ content"
        );
    }

    /// Q2: B cannot delete A's entries. `del` writes an empty entry as B's
    /// own author, which removes only B's entries under the prefix (the
    /// record id includes the author) and syncs like any entry. Dropping
    /// the whole document is local, but the next sync brings everything back.
    #[tokio::test]
    async fn another_authors_entries_cannot_be_deleted_and_come_back() {
        let a = Node::new().await;
        let b = Node::new().await;
        let doc_a = a.docs.create().await.unwrap();
        let junk = a.docs.author_create().await.unwrap();
        for i in 0..3 {
            doc_a
                .set_bytes(junk, format!("junk/{i}"), vec![i as u8])
                .await
                .unwrap();
        }
        let ticket = share(&doc_a).await;
        let doc_b = sync_from(&b, ticket.clone(), None).await;
        let own = b.docs.author_create().await.unwrap();

        let removed = doc_b.del(own, Bytes::from_static(b"junk/")).await.unwrap();
        assert_eq!(removed, 0);
        assert_eq!(count(&doc_b, Query::author(junk)).await, 3);
        println!("Q2: del(own author, junk/) removed {removed}; A's 3 entries stay");

        // The deletion marker is an entry of B's author and syncs to A.
        resync(&doc_b, ticket.clone()).await;
        assert_eq!(count(&doc_a, Query::author(own).include_empty()).await, 1);
        println!("Q2: B's deletion marker (an empty entry of B's author) synced to A");

        // Drop B's replica entirely, import it again, sync: all back.
        let id = doc_b.id();
        doc_b.close().await.unwrap();
        b.docs.drop_doc(id).await.unwrap();
        let doc_b = sync_from(&b, ticket, None).await;
        assert_eq!(count(&doc_b, Query::author(junk)).await, 3);
        println!("Q2: after drop_doc and a new sync, B holds A's 3 entries again");
    }

    /// Q4: the cost of syncing a peer that holds 100,000 junk entries.
    #[tokio::test]
    async fn sync_with_100k_junk_entries() {
        const N: usize = 100_000;
        let a = Node::new().await;
        let doc_a = a.docs.create().await.unwrap();
        let junk = a.docs.author_create().await.unwrap();

        let started = Instant::now();
        for i in 0..N {
            // 32 bytes of distinct content per entry.
            let value = format!("{i:032}");
            doc_a
                .set_bytes(junk, format!("junk/{i:08}"), value.into_bytes())
                .await
                .unwrap();
        }
        println!(
            "Q4: A wrote {N} entries in {:?}; A's disk (docs, blobs) = {:?}",
            started.elapsed(),
            a.disk()
        );
        let ticket = share(&doc_a).await;

        for (label, policy) in [
            ("default policy", None),
            (
                "NothingExcept([nodes/])",
                Some(DownloadPolicy::NothingExcept(vec![FilterKind::Prefix(
                    Bytes::from_static(b"nodes/"),
                )])),
            ),
        ] {
            let b = Node::new().await;
            let before = b.disk();
            let started = Instant::now();
            let doc_b = sync_from(&b, ticket.clone(), policy).await;
            let took = started.elapsed();
            // Let the stores flush (redb commits are batched, MAX_COMMIT_DELAY 500 ms).
            tokio::time::sleep(Duration::from_secs(2)).await;
            let entries = count(&doc_b, Query::all()).await;
            let after = b.disk();
            println!(
                "Q4 ({label}): B synced {entries} entries in {took:?}; B's disk (docs, blobs) {before:?} -> {after:?}"
            );
            assert_eq!(entries, N);

            // A second sync with nothing new.
            let started = Instant::now();
            resync(&doc_b, ticket.clone()).await;
            println!(
                "Q4 ({label}): a second sync with nothing new took {:?}",
                started.elapsed()
            );
        }
    }
}
