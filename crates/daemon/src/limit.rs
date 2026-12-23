//! Caps how many requests of an open protocol a node serves at once, so
//! nobody can tie it up with many slow connections.

use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// A cap on connections served at the same time, shared by every clone.
#[derive(Debug, Clone)]
pub(crate) struct ConnectionLimit(Arc<Semaphore>);

impl ConnectionLimit {
    pub(crate) fn new(max: usize) -> Self {
        Self(Arc::new(Semaphore::new(max)))
    }

    /// A permit to serve one connection, held until it is dropped, or
    /// `None` if `max` connections are being served already.
    pub(crate) fn try_enter(&self) -> Option<OwnedSemaphorePermit> {
        self.0.clone().try_acquire_owned().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_beyond_the_limit_and_frees_on_drop() {
        let limit = ConnectionLimit::new(2);

        let first = limit.try_enter();
        let second = limit.clone().try_enter();
        assert!(first.is_some());
        assert!(second.is_some());
        assert!(limit.try_enter().is_none());

        drop(first);
        assert!(limit.try_enter().is_some());
    }
}
