//! The process that serves one volume to its machine. The helper starts it
//! as the daemon's user, with an open `/dev/fuse` and a socket to itself;
//! it ends once the disk is unmounted and the volume let go of, whether the
//! helper or the daemon still run or not.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UnixStream;

use crate::local::{Daemon, Serving, VolumeId};
use crate::primary::{Cluster, Patience, Primary};
use crate::store::Store;
use crate::{Change, disk, wire};

/// What the helper tells the process first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub volume: VolumeId,
    /// Where this node's daemon listens.
    pub socket: PathBuf,
    /// Where this node's copy lies.
    pub dir: PathBuf,
    pub size_bytes: u64,
}

/// What the process answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Progress {
    /// The disk can be used. With `formatted` false it is empty, and the
    /// process waits for a `()` once it has a file system.
    Ready {
        formatted: bool,
    },
    /// The file system is known to the cluster.
    Formatted,
    Failed {
        message: String,
    },
}

/// How long an earlier process for the volume may take to end.
const EARLIER: Duration = Duration::from_secs(30);

/// Runs until the disk is unmounted. An error is only for the log.
pub async fn run(helper: std::os::unix::net::UnixStream, fuse: OwnedFd) -> anyhow::Result<()> {
    helper.set_nonblocking(true)?;
    let mut helper = UnixStream::from_std(helper)?;
    let task: Task = wire::receive(&mut helper).await?;
    let (primary, formatted) = match start(&task).await {
        Ok(started) => started,
        Err(e) => {
            let message = format!("{e:#}");
            wire::send(&mut helper, &Progress::Failed { message }).await?;
            return Ok(());
        }
    };
    let served = tokio::task::spawn_blocking({
        let primary = primary.clone();
        move || disk::serve(primary, fuse)
    });
    // Nobody can use the disk any more once there is another primary. The
    // kernel answers whoever waits when this process is gone.
    let watch = tokio::spawn({
        let primary = primary.clone();
        async move {
            primary.ended().await;
            if let Some(reason) = primary.copies().failed {
                tracing::error!("the volume ends here: {reason}");
            }
            std::process::exit(1);
        }
    });
    wire::send(&mut helper, &Progress::Ready { formatted }).await?;
    if !formatted {
        // If the helper goes away before, the next one starts over.
        let () = wire::receive(&mut helper).await?;
        primary.formatted().await?;
        wire::send(&mut helper, &Progress::Formatted).await?;
    }
    drop(helper);
    served.await?.context("Serving the disk failed")?;
    watch.abort();
    // Without a majority this waits: no other node may take the volume
    // either.
    loop {
        match primary.release().await {
            Ok(()) => std::process::exit(0),
            Err(e) => tracing::warn!("cannot let go of the volume yet: {e:#}"),
        }
        if primary.copies().failed.is_some() {
            std::process::exit(1);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Takes the volume over.
async fn start(task: &Task) -> anyhow::Result<(Arc<Primary<Daemon>>, bool)> {
    let daemon = Arc::new(Daemon {
        socket: task.socket.clone(),
        volume: task.volume.clone(),
    });
    // From here on the daemon lets no other node write to the copy.
    let serving = daemon.serving().await?;
    let store = open(&task.dir).await?;
    let attach = Change::Attach {
        node: serving.node,
        previous_gone: false,
        size_bytes: task.size_bytes,
    };
    let state = daemon
        .change(attach)
        .await?
        .map_err(|refusal| anyhow::anyhow!("The volume cannot be used here: {refusal}"))?;
    let primary = Primary::start(
        store,
        daemon.clone(),
        &state,
        serving.wanted.clone(),
        Patience::default(),
    )?;
    tokio::spawn(keep_daemon(daemon, primary.clone(), serving));
    Ok((primary, state.formatted))
}

async fn open(dir: &Path) -> anyhow::Result<Store> {
    let begin = Instant::now();
    loop {
        match Store::open(dir) {
            Err(e) if begin.elapsed() > EARLIER => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            Ok(store) => return Ok(store),
        }
    }
}

/// Stays connected with the daemon, which may be restarted.
async fn keep_daemon(daemon: Arc<Daemon>, primary: Arc<Primary<Daemon>>, first: Serving) {
    let mut serving = Some(first);
    loop {
        if let Some(serving) = serving.take() {
            let wanted = |nodes: BTreeSet<_>| primary.set_wanted(nodes);
            if let Err(e) = serving.run(wanted, || primary.copies()).await {
                tracing::debug!("lost the daemon: {e:#}");
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        serving = daemon.serving().await.ok();
    }
}
