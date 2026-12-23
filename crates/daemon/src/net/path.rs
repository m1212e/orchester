//! Choosing the path per peer (D6.7, Q12): WireGuard once a handshake
//! proved it, iroh when it went stale; and a warning when much traffic to
//! one peer goes through a relay.

use helper::protocol::PeerPath;
use iroh::PublicKey;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

/// A handshake younger than this switches a peer to WireGuard.
const FRESH_SECS: u64 = 30;

/// A last handshake older than this sends a peer back to iroh.
const STALE_SECS: u64 = 180;

/// A peer configured less recently than this keeps its path.
const SETTLE_SECS: u64 = 10;

/// The path a peer's subnet takes now, given the path it took, its last
/// WireGuard handshake and when it was configured (all in seconds since
/// the epoch).
pub(crate) fn choose(
    previous: PeerPath,
    last_handshake: Option<u64>,
    configured_at: u64,
    now: u64,
) -> PeerPath {
    if now.saturating_sub(configured_at) < SETTLE_SECS {
        return previous;
    }
    match last_handshake.map(|at| now.saturating_sub(at)) {
        Some(age) if age < FRESH_SECS => PeerPath::WireGuard,
        Some(age) if age <= STALE_SECS => previous,
        _ => PeerPath::Iroh,
    }
}

/// One measurement of the traffic to a peer on the iroh path.
pub(crate) type Sample = (
    u64,  /* s */
    u64,  /* bytes */
    bool, /* relayed */
);

/// More relayed bytes than this in the last minute warn (1 MB/s).
const MINUTE_BYTES: u64 = 60 * 1_000_000;

/// More relayed bytes than this in a day warn (1 GB).
const DAY_BYTES: u64 = 1_000_000_000;

const MINUTE_SECS: u64 = 60;
pub(crate) const DAY_SECS: u64 = 24 * 60 * 60;

/// A warning when relayed traffic to one peer averaged more than 1 MB/s
/// over the last 60 s, or exceeded 1 GB within 24 h.
pub(crate) fn relay_warning(samples: &[Sample], now: u64) -> Option<String> {
    let relayed_within = |secs: u64| -> u64 {
        samples
            .iter()
            .filter(|(at, _, relayed)| *relayed && *at <= now && now - at < secs)
            .map(|(_, bytes, _)| bytes)
            .sum()
    };
    const HINT: &str = "open UDP 51820 between these nodes, or run your own relay";
    let minute = relayed_within(MINUTE_SECS);
    if minute > MINUTE_BYTES {
        return Some(format!(
            "relayed traffic to this peer averaged {:.1} MB/s over the last minute; {HINT}",
            minute as f64 / MINUTE_SECS as f64 / 1e6
        ));
    }
    let day = relayed_within(DAY_SECS);
    if day > DAY_BYTES {
        return Some(format!(
            "{:.1} GB of traffic to this peer went through a relay within 24 h; {HINT}",
            day as f64 / 1e9
        ));
    }
    None
}

/// Whether a peer's iroh connection goes through a relay now, and whether
/// the relay warning holds for it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RelayState {
    pub(crate) relayed: bool,
    pub(crate) warning: bool,
}

/// Each peer's [`RelayState`], as the last measurement left it.
pub(crate) type RelayStates = Arc<Mutex<BTreeMap<PublicKey, RelayState>>>;

/// How often the iroh path's traffic is measured.
const SAMPLE_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// A warning is logged at most this often per peer.
const WARN_EVERY_SECS: u64 = 10 * 60;

/// Measures the traffic of the iroh path every 5 s (D6.7): keeps each
/// peer's relayed samples of the last 24 h, logs [`relay_warning`] at
/// most once per peer per 10 min, and publishes each peer's state in
/// `Node::net_relay` for `orchester nodes`.
pub(crate) async fn watch_relays(node: crate::node::Node) {
    let mut samples: HashMap<PublicKey, VecDeque<Sample>> = HashMap::new();
    let mut totals: HashMap<PublicKey, u64> = HashMap::new();
    let mut warned_at: HashMap<PublicKey, u64> = HashMap::new();
    loop {
        tokio::time::sleep(SAMPLE_EVERY).await;
        let Some(forwarder) = node.forwarder.get() else {
            continue;
        };
        let now = super::wireguard::now_secs();
        let mut states = BTreeMap::new();
        for (peer, total, relayed) in forwarder.traffic() {
            let previous = totals.insert(peer, total).unwrap_or(0);
            let bytes = total.saturating_sub(previous);
            let kept = samples.entry(peer).or_default();
            // Only relayed traffic counts, so only it is kept.
            if relayed && bytes > 0 {
                kept.push_back((now, bytes, relayed));
            }
            while kept
                .front()
                .is_some_and(|(at, ..)| now.saturating_sub(*at) >= DAY_SECS)
            {
                kept.pop_front();
            }
            let warning = relay_warning(kept.make_contiguous(), now);
            if let Some(warning) = &warning
                && warned_at
                    .get(&peer)
                    .is_none_or(|at| now.saturating_sub(*at) >= WARN_EVERY_SECS)
            {
                tracing::warn!(%peer, "{warning}");
                warned_at.insert(peer, now);
            }
            states.insert(
                peer,
                RelayState {
                    relayed,
                    warning: warning.is_some(),
                },
            );
        }
        *node.net_relay.lock().expect("relay lock") = states;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    #[test]
    fn a_fresh_handshake_switches_to_wireguard() {
        let configured = NOW - 60;
        assert_eq!(
            choose(PeerPath::Iroh, Some(NOW - 5), configured, NOW),
            PeerPath::WireGuard
        );
        assert_eq!(
            choose(PeerPath::Iroh, Some(NOW - 29), configured, NOW),
            PeerPath::WireGuard
        );
        // Between fresh and stale, a peer keeps its path.
        assert_eq!(
            choose(PeerPath::Iroh, Some(NOW - 60), configured, NOW),
            PeerPath::Iroh
        );
        assert_eq!(
            choose(PeerPath::WireGuard, Some(NOW - 60), configured, NOW),
            PeerPath::WireGuard
        );
        assert_eq!(
            choose(PeerPath::Iroh, None, configured, NOW),
            PeerPath::Iroh
        );
    }

    #[test]
    fn a_stale_handshake_falls_back_to_iroh() {
        let configured = NOW - 3600;
        assert_eq!(
            choose(PeerPath::WireGuard, Some(NOW - 181), configured, NOW),
            PeerPath::Iroh
        );
        assert_eq!(
            choose(PeerPath::WireGuard, Some(NOW - 179), configured, NOW),
            PeerPath::WireGuard,
            "WireGuard renews every 120 s; a handshake up to 180 s old is fine"
        );
        assert_eq!(
            choose(PeerPath::WireGuard, None, configured, NOW),
            PeerPath::Iroh
        );
    }

    #[test]
    fn a_new_peer_waits_before_switching() {
        let configured = NOW - 5;
        assert_eq!(
            choose(PeerPath::Iroh, Some(NOW - 1), configured, NOW),
            PeerPath::Iroh,
            "configured 5 s ago: stays on iroh"
        );
        assert_eq!(
            choose(PeerPath::WireGuard, None, configured, NOW),
            PeerPath::WireGuard,
            "configured 5 s ago: stays where it is"
        );
        assert_eq!(
            choose(PeerPath::Iroh, Some(NOW - 1), NOW - 10, NOW),
            PeerPath::WireGuard,
            "after 10 s it switches"
        );
    }

    /// A sample every 5 s over the last `secs` seconds, `bytes` each.
    fn steady(secs: u64, bytes: u64, relayed: bool) -> Vec<Sample> {
        (0..secs / 5)
            .map(|i| (NOW - i * 5, bytes, relayed))
            .collect()
    }

    #[test]
    fn heavy_relayed_traffic_warns_and_direct_traffic_does_not() {
        // 2 MB/s for a minute.
        let heavy = steady(60, 10_000_000, true);
        let warning = relay_warning(&heavy, NOW).expect("heavy relayed traffic warns");
        assert!(warning.contains("51820"), "{warning}");
        assert!(warning.contains("relay"), "{warning}");

        assert_eq!(
            relay_warning(&steady(60, 10_000_000, false), NOW),
            None,
            "the same traffic on a direct path does not warn"
        );
        assert_eq!(
            relay_warning(&steady(60, 1_000_000, true), NOW),
            None,
            "0.2 MB/s relayed does not warn"
        );
        // Heavy traffic that ended ten minutes ago no longer counts for
        // the minute.
        let past: Vec<Sample> = steady(60, 10_000_000, true)
            .into_iter()
            .map(|(at, bytes, relayed)| (at - 600, bytes, relayed))
            .collect();
        assert_eq!(relay_warning(&past, NOW), None);

        // 0.02 MB/s for 20 h: 1.44 GB in a day.
        let day = steady(20 * 3600, 100_000, true);
        assert!(
            relay_warning(&day, NOW).is_some(),
            "more than 1 GB a day warns"
        );
        let older: Vec<Sample> = day
            .iter()
            .map(|(at, bytes, relayed)| (at - DAY_SECS, *bytes, *relayed))
            .collect();
        assert_eq!(relay_warning(&older, NOW), None, "only the last 24 h count");
    }
}
