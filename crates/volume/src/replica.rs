//! A node with a copy: it applies what the primary writes, in order.

use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::Position;
use crate::store::Store;
use crate::wire::{self, CHUNK, FromReplica, ToReplica};

/// A copy that primaries can connect to.
#[derive(Clone)]
pub struct Replica {
    store: Arc<Store>,
    /// Held by the connection that is served, and by each piece of its work
    /// on the disk: what was begun for one connection must not come after
    /// something of the next.
    turn: Arc<Mutex<()>>,
}

impl Replica {
    pub fn new(store: Store) -> Self {
        Self {
            store: Arc::new(store),
            turn: Arc::default(),
        }
    }

    /// Serves one connection of a primary until it ends. The caller checked
    /// who is at the other end, and ends the connection before this one.
    pub async fn serve(
        &self,
        from: impl AsyncRead + Unpin,
        to: impl AsyncWrite + Unpin,
    ) -> anyhow::Result<()> {
        let turn = Turn {
            store: self.store.clone(),
            _held: Arc::new(self.turn.clone().lock_owned().await),
        };
        serve(turn, from, to).await
    }
}

#[derive(Clone)]
struct Turn {
    store: Arc<Store>,
    _held: Arc<OwnedMutexGuard<()>>,
}

async fn serve(
    turn: Turn,
    from: impl AsyncRead + Unpin,
    to: impl AsyncWrite + Unpin,
) -> anyhow::Result<()> {
    let mut from = BufReader::with_capacity(1 << 18, from);
    let mut to = BufWriter::new(to);
    let ToReplica::Hello { epoch, size_bytes } = wire::receive(&mut from).await? else {
        anyhow::bail!("the primary did not say hello");
    };
    let fenced = blocking(&turn, move |store| store.fence(epoch)).await?;
    if !fenced {
        let epoch = turn.store.epoch()?;
        wire::send(&mut to, &FromReplica::Refused { epoch }).await?;
        to.flush().await?;
        return Ok(());
    }
    blocking(&turn, move |store| Ok(store.grow(size_bytes)?)).await?;
    let position = turn.store.position();
    wire::send(&mut to, &FromReplica::Welcome { position }).await?;
    to.flush().await?;
    match wire::receive(&mut from).await? {
        ToReplica::Continue => {}
        // Until the first flush, which comes when all was compared, the
        // copy is a mix.
        ToReplica::Fill => blocking(&turn, |store| Ok(store.forget_position()?)).await?,
        other => anyhow::bail!("unexpected before the copy starts: {other:?}"),
    }
    loop {
        let message = wire::receive(&mut from).await?;
        let answer = blocking(&turn, move |store| apply(store, epoch, message)).await?;
        if let Some(answer) = answer {
            wire::send(&mut to, &answer).await?;
            to.flush().await?;
        }
    }
}

fn apply(store: &Store, epoch: u64, message: ToReplica) -> anyhow::Result<Option<FromReplica>> {
    match message {
        ToReplica::Write { offset, data, .. } | ToReplica::Data { offset, data } => {
            store.write(offset, &data)?;
            Ok(None)
        }
        ToReplica::Zero { offset, len } => {
            store.clear(offset, len)?;
            Ok(None)
        }
        ToReplica::Compare { offset, len, hash } => {
            anyhow::ensure!(len <= CHUNK, "a part of {len} bytes is too long");
            let own = store.read(offset, len as usize)?;
            Ok(Some(match *blake3::hash(&own).as_bytes() == hash {
                true => FromReplica::Same { offset },
                false => FromReplica::Want { offset },
            }))
        }
        ToReplica::Flush { seq } => {
            store.flush()?;
            let position = Position { epoch, seq };
            match store.position() {
                Some(before) if before.epoch == epoch => store.set_position(position)?,
                // The copy counts from now on, also after a crash.
                _ => store.finish(position)?,
            }
            Ok(Some(FromReplica::Flushed { seq }))
        }
        ToReplica::Hello { .. } | ToReplica::Continue | ToReplica::Fill => {
            anyhow::bail!("unexpected while the copy runs: {message:?}")
        }
    }
}

async fn blocking<T: Send + 'static>(
    turn: &Turn,
    work: impl FnOnce(&Store) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let turn = turn.clone();
    tokio::task::spawn_blocking(move || work(&turn.store)).await?
}
