//! A hybrid logical clock, set by whoever signs an operation.

use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

/// Wall-clock milliseconds plus a counter for operations signed within the
/// same millisecond (or while the wall clock went back). Ordered by both
/// fields.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct Hlc {
    pub wall_ms: u64,
    pub logical: u32,
}

impl Hlc {
    /// A clock after `last` (if any) and not before `now_ms`.
    pub fn next(now_ms: u64, last: Option<Hlc>) -> Hlc {
        match last {
            Some(last) if now_ms <= last.wall_ms => Hlc {
                wall_ms: last.wall_ms,
                logical: last.logical.saturating_add(1),
            },
            _ => Hlc {
                wall_ms: now_ms,
                logical: 0,
            },
        }
    }

    /// [`Hlc::next`] with the system clock.
    pub fn now(last: Option<Hlc>) -> Hlc {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        Self::next(now_ms, last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hlc(wall_ms: u64, logical: u32) -> Hlc {
        Hlc { wall_ms, logical }
    }

    #[test]
    fn next_is_after_the_last_clock_even_if_the_wall_clock_went_back() {
        assert_eq!(Hlc::next(5, Some(hlc(10, 3))), hlc(10, 4));
        assert_eq!(Hlc::next(10, Some(hlc(10, 3))), hlc(10, 4));
        assert_eq!(Hlc::next(11, Some(hlc(10, 3))), hlc(11, 0));
        assert_eq!(Hlc::next(7, None), hlc(7, 0));
        assert_eq!(Hlc::next(1, Some(hlc(10, u32::MAX))), hlc(10, u32::MAX));

        assert!(hlc(10, 4) > hlc(10, 3));
        assert!(hlc(11, 0) > hlc(10, 4));
        assert!(hlc(9, 100) < hlc(10, 0));
    }
}
