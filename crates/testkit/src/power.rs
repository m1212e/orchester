//! Power fakes (D14.1): a `PowerControl` and a `Waker` that do nothing but
//! remember their calls.

use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use types::{
    BoxFuture, InhibitorGuard, PowerControl, PowerError, PowerReport, SleepSignals, Waker,
};

/// What a [`FakePower`] was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerCall {
    Suspend,
    Hibernate,
    CanSuspend,
    HoldDelayInhibitor,
    ReleaseDelayInhibitor,
    SleepSignals,
}

/// A power control that records its calls; [`FakePower::signal`] sends
/// `PrepareForSleep` to the streams it handed out.
#[derive(Debug, Clone)]
pub struct FakePower {
    calls: Arc<Mutex<Vec<PowerCall>>>,
    signals: broadcast::Sender<bool>,
    can_suspend: bool,
}

impl Default for FakePower {
    fn default() -> Self {
        Self {
            calls: Arc::default(),
            signals: broadcast::channel(16).0,
            can_suspend: true,
        }
    }
}

struct Release(Arc<Mutex<Vec<PowerCall>>>);

impl Drop for Release {
    fn drop(&mut self) {
        record(&self.0, PowerCall::ReleaseDelayInhibitor);
    }
}

fn record(calls: &Mutex<Vec<PowerCall>>, call: PowerCall) {
    calls.lock().expect("calls lock is not poisoned").push(call);
}

impl FakePower {
    /// A fake whose `can_suspend` answers `can_suspend`.
    pub fn with_can_suspend(can_suspend: bool) -> Self {
        Self {
            can_suspend,
            ..Self::default()
        }
    }

    pub fn calls(&self) -> Vec<PowerCall> {
        self.calls
            .lock()
            .expect("calls lock is not poisoned")
            .clone()
    }

    /// Sends `PrepareForSleep(sleeping)`.
    pub fn signal(&self, sleeping: bool) {
        let _ = self.signals.send(sleeping);
    }
}

impl PowerControl for FakePower {
    fn suspend(&self) -> BoxFuture<'_, Result<(), PowerError>> {
        record(&self.calls, PowerCall::Suspend);
        Box::pin(async { Ok(()) })
    }

    fn hibernate(&self) -> BoxFuture<'_, Result<(), PowerError>> {
        record(&self.calls, PowerCall::Hibernate);
        Box::pin(async { Ok(()) })
    }

    fn can_suspend(&self) -> BoxFuture<'_, Result<bool, PowerError>> {
        record(&self.calls, PowerCall::CanSuspend);
        let can = self.can_suspend;
        Box::pin(async move { Ok(can) })
    }

    fn hold_delay_inhibitor(&self) -> BoxFuture<'_, Result<InhibitorGuard, PowerError>> {
        record(&self.calls, PowerCall::HoldDelayInhibitor);
        let release = Release(self.calls.clone());
        Box::pin(async move { Ok(InhibitorGuard::new(release)) })
    }

    fn sleep_signals(&self) -> BoxFuture<'_, Result<SleepSignals, PowerError>> {
        record(&self.calls, PowerCall::SleepSignals);
        let mut receiver = self.signals.subscribe();
        Box::pin(async move {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                loop {
                    match receiver.recv().await {
                        Ok(sleeping) => {
                            if tx.send(sleeping).is_err() {
                                return;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return,
                    }
                }
            });
            let signals: SleepSignals = Box::pin(Receiver(rx));
            Ok(signals)
        })
    }
}

struct Receiver(tokio::sync::mpsc::UnboundedReceiver<bool>);

impl futures_core::Stream for Receiver {
    type Item = bool;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<bool>> {
        self.0.poll_recv(cx)
    }
}

/// A waker that records the nodes it was asked to wake.
#[derive(Debug, Clone, Default)]
pub struct FakeWaker {
    woken: Arc<Mutex<Vec<PowerReport>>>,
}

impl FakeWaker {
    pub fn woken(&self) -> Vec<PowerReport> {
        self.woken
            .lock()
            .expect("woken lock is not poisoned")
            .clone()
    }
}

impl Waker for FakeWaker {
    fn wake<'a>(&'a self, target: &'a PowerReport) -> BoxFuture<'a, Result<(), PowerError>> {
        self.woken
            .lock()
            .expect("woken lock is not poisoned")
            .push(target.clone());
        Box::pin(async { Ok(()) })
    }
}
