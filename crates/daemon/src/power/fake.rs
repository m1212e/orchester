//! The fake power control the e2e daemons run with (D14.1): e2e containers
//! cannot suspend, so `ORCHESTER_FAKE_POWER=<dir>` selects this instead of
//! logind. It writes marker files into the directory and behaves like a
//! real machine would: it "sleeps" until a magic packet for its MAC arrives
//! on UDP port 9, then resumes.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use tokio::sync::broadcast;
use types::{BoxFuture, InhibitorGuard, PowerControl, PowerError, SleepSignals};

/// The environment variable that selects the fake.
pub(crate) const ENV: &str = "ORCHESTER_FAKE_POWER";

/// Suspends by writing `<dir>/suspended` (`hibernated` for hibernate) and
/// sending `PrepareForSleep(true)`; a magic packet for `mac` (any MAC when
/// `None`) then writes `<dir>/woken`, removes the sleep marker and sends
/// `PrepareForSleep(false)`.
#[derive(Debug, Clone)]
pub(crate) struct MarkerPower {
    dir: PathBuf,
    mac: Option<[u8; 6]>,
    signals: broadcast::Sender<bool>,
}

impl MarkerPower {
    pub(crate) fn new(dir: PathBuf, mac: Option<[u8; 6]>) -> Self {
        Self {
            dir,
            mac,
            signals: broadcast::channel(16).0,
        }
    }

    fn sleep(&self, marker: &'static str) -> BoxFuture<'_, Result<(), PowerError>> {
        Box::pin(async move {
            let socket = tokio::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 9))
                .await
                .map_err(|e| PowerError::Other(format!("cannot listen for a magic packet: {e}")))?;
            std::fs::create_dir_all(&self.dir)
                .and_then(|()| {
                    let _ = std::fs::remove_file(self.dir.join("woken"));
                    std::fs::write(self.dir.join(marker), b"")
                })
                .map_err(|e| PowerError::Other(format!("cannot write the {marker} marker: {e}")))?;
            let _ = self.signals.send(true);
            let fake = self.clone();
            tokio::spawn(async move {
                let mut packet = [0u8; 256];
                loop {
                    let Ok((len, _)) = socket.recv_from(&mut packet).await else {
                        return;
                    };
                    if is_magic_packet(&packet[..len], fake.mac) {
                        break;
                    }
                }
                drop(socket);
                let _ = std::fs::write(fake.dir.join("woken"), b"");
                let _ = std::fs::remove_file(fake.dir.join(marker));
                let _ = fake.signals.send(false);
            });
            Ok(())
        })
    }
}

/// Whether `packet` is a magic packet for `mac` (for any MAC when `None`).
fn is_magic_packet(packet: &[u8], mac: Option<[u8; 6]>) -> bool {
    if packet.len() < 102 || packet[..6] != [0xFF; 6] {
        return false;
    }
    let first: [u8; 6] = packet[6..12].try_into().expect("six bytes");
    mac.is_none_or(|mac| mac == first)
        && packet[6..102]
            .as_chunks::<6>()
            .0
            .iter()
            .all(|chunk| *chunk == first)
}

impl PowerControl for MarkerPower {
    fn suspend(&self) -> BoxFuture<'_, Result<(), PowerError>> {
        self.sleep("suspended")
    }

    fn hibernate(&self) -> BoxFuture<'_, Result<(), PowerError>> {
        self.sleep("hibernated")
    }

    fn can_suspend(&self) -> BoxFuture<'_, Result<bool, PowerError>> {
        Box::pin(async { Ok(true) })
    }

    fn hold_delay_inhibitor(&self) -> BoxFuture<'_, Result<InhibitorGuard, PowerError>> {
        Box::pin(async { Ok(InhibitorGuard::none()) })
    }

    fn sleep_signals(&self) -> BoxFuture<'_, Result<SleepSignals, PowerError>> {
        let receiver = self.signals.subscribe();
        Box::pin(async move {
            let signals: SleepSignals = Box::pin(n0_future::stream::unfold(
                receiver,
                |mut receiver| async move {
                    loop {
                        match receiver.recv().await {
                            Ok(sleeping) => return Some((sleeping, receiver)),
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                },
            ));
            Ok(signals)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_magic_packet_for_its_mac_wakes_it() {
        let mac = [1, 2, 3, 4, 5, 6];
        let packet = crate::power::magic::magic_packet(mac);
        assert!(is_magic_packet(&packet, Some(mac)));
        assert!(is_magic_packet(&packet, None));
        assert!(!is_magic_packet(&packet, Some([9; 6])));
        assert!(!is_magic_packet(&packet[..101], Some(mac)));
        let mut broken = packet;
        broken[50] ^= 1;
        assert!(!is_magic_packet(&broken, Some(mac)));
    }
}
