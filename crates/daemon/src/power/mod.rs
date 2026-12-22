//! Power management (§19, D14): suspend through logind, wake through the
//! magic packet.

pub(crate) mod fake;
pub(crate) mod logind;
pub(crate) mod magic;

use std::sync::Arc;
use types::{BoxFuture, InhibitorGuard, PowerControl, PowerError, SleepSignals, Waker};

/// Power control on a machine without logind over D-Bus: every request
/// fails, and the node never suspends.
#[derive(Debug, Clone)]
pub(crate) struct NoPower {
    reason: String,
}

impl NoPower {
    fn error<T: Send + 'static>(&self) -> BoxFuture<'_, Result<T, PowerError>> {
        let error = PowerError::Unavailable(self.reason.clone());
        Box::pin(async move { Err(error) })
    }
}

impl PowerControl for NoPower {
    fn suspend(&self) -> BoxFuture<'_, Result<(), PowerError>> {
        self.error()
    }

    fn hibernate(&self) -> BoxFuture<'_, Result<(), PowerError>> {
        self.error()
    }

    fn can_suspend(&self) -> BoxFuture<'_, Result<bool, PowerError>> {
        self.error()
    }

    fn hold_delay_inhibitor(&self) -> BoxFuture<'_, Result<InhibitorGuard, PowerError>> {
        self.error()
    }

    fn sleep_signals(&self) -> BoxFuture<'_, Result<SleepSignals, PowerError>> {
        self.error()
    }
}

/// The power control and waker this node runs with: the fake when
/// `ORCHESTER_FAKE_POWER` names a directory, else logind, else none.
pub(crate) async fn select(mac: Option<[u8; 6]>) -> (Arc<dyn PowerControl>, Arc<dyn Waker>) {
    let waker: Arc<dyn Waker> = Arc::new(magic::MagicPacketWaker);
    if let Some(dir) = std::env::var_os(fake::ENV).filter(|dir| !dir.is_empty()) {
        tracing::info!(dir = %std::path::Path::new(&dir).display(), "using the fake power control");
        return (Arc::new(fake::MarkerPower::new(dir.into(), mac)), waker);
    }
    match logind::LogindPower::connect().await {
        Ok(power) => (Arc::new(power), waker),
        Err(e) => {
            tracing::info!(error = %e, "logind is not reachable; this node cannot suspend");
            (
                Arc::new(NoPower {
                    reason: e.to_string(),
                }),
                waker,
            )
        }
    }
}
