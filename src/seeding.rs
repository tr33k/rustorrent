//! When to stop seeding: share ratio, seeding time, idle time.
//!
//! The rules are a pure function of a progress snapshot, so they are testable without a network; the
//! engine measures the snapshot and applies the answer (see `Engine`'s seeding task).

use std::time::Duration;

/// Why a torrent stopped seeding by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// [`SeedPolicy::ratio`] was reached.
    Ratio,
    /// It has been seeding for [`SeedPolicy::time`].
    Time,
    /// Nothing was uploaded for [`SeedPolicy::idle`].
    Idle,
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StopReason::Ratio => "share ratio reached",
            StopReason::Time => "seeding time reached",
            StopReason::Idle => "idle for too long",
        })
    }
}

/// Conditions that end seeding once a torrent is complete. Any set condition that holds stops it;
/// `None` means "no such limit". The default stops never.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SeedPolicy {
    /// Stop once `uploaded >= ratio * size`: how many times the whole torrent has been uploaded. (Size,
    /// not downloaded bytes, so it means the same for a torrent that was complete when added.)
    /// `Some(0.0)` stops as soon as the torrent is complete; NaN never stops.
    pub ratio: Option<f64>,
    /// Stop after seeding for this long, counted from completion and only while the torrent is running.
    pub time: Option<Duration>,
    /// Stop when nothing has been uploaded for this long (while running).
    pub idle: Option<Duration>,
}

/// What the policy is judged on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SeedProgress {
    /// Payload bytes uploaded for this torrent.
    pub uploaded: u64,
    /// Size of the torrent's content.
    pub size: u64,
    /// Running time since completion.
    pub seeded: Duration,
    /// Running time since anything was last uploaded (or since completion).
    pub idle: Duration,
}

impl SeedPolicy {
    /// Never stop.
    pub const NONE: SeedPolicy = SeedPolicy { ratio: None, time: None, idle: None };

    /// No limit is set at all.
    pub fn is_none(&self) -> bool {
        self.ratio.is_none() && self.time.is_none() && self.idle.is_none()
    }

    /// The first condition that holds, checked in the order ratio, time, idle.
    pub fn check(&self, p: &SeedProgress) -> Option<StopReason> {
        if let Some(r) = self.ratio {
            // a size of zero has no ratio; compare in f64 so huge byte counts cannot overflow
            if p.size > 0 && p.uploaded as f64 >= r * p.size as f64 {
                return Some(StopReason::Ratio);
            }
        }
        if self.time.is_some_and(|t| p.seeded >= t) {
            return Some(StopReason::Time);
        }
        if self.idle.is_some_and(|t| p.idle >= t) {
            return Some(StopReason::Idle);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: u64 = 1000;
    fn at(uploaded: u64, seeded: u64, idle: u64) -> SeedProgress {
        SeedProgress { uploaded, size: SIZE, seeded: Duration::from_secs(seeded), idle: Duration::from_secs(idle) }
    }

    #[test]
    fn the_default_never_stops() {
        assert!(SeedPolicy::default().is_none());
        assert_eq!(SeedPolicy::NONE.check(&at(u64::MAX, u64::MAX / 2, u64::MAX / 2)), None);
    }

    #[test]
    fn ratio_is_uploaded_over_size_and_the_boundary_stops() {
        let p = SeedPolicy { ratio: Some(1.5), ..SeedPolicy::NONE };
        assert_eq!(p.check(&at(0, 0, 0)), None);
        assert_eq!(p.check(&at(1499, 0, 0)), None);
        assert_eq!(p.check(&at(1500, 0, 0)), Some(StopReason::Ratio));
        assert_eq!(p.check(&at(9999, 0, 0)), Some(StopReason::Ratio));
    }

    #[test]
    fn ratio_edge_values() {
        let zero = SeedPolicy { ratio: Some(0.0), ..SeedPolicy::NONE };
        assert_eq!(zero.check(&at(0, 0, 0)), Some(StopReason::Ratio), "0.0 means stop as soon as complete");
        let nan = SeedPolicy { ratio: Some(f64::NAN), ..SeedPolicy::NONE };
        assert_eq!(nan.check(&at(u64::MAX, 0, 0)), None);
        let inf = SeedPolicy { ratio: Some(f64::INFINITY), ..SeedPolicy::NONE };
        assert_eq!(inf.check(&at(u64::MAX, 0, 0)), None, "an infinite ratio is never reached");
        let neg = SeedPolicy { ratio: Some(-1.0), ..SeedPolicy::NONE };
        assert_eq!(neg.check(&at(0, 0, 0)), Some(StopReason::Ratio), "a negative ratio is already met");
        let p = SeedPolicy { ratio: Some(1.0), ..SeedPolicy::NONE };
        let empty = SeedProgress { uploaded: 5, size: 0, seeded: Duration::ZERO, idle: Duration::ZERO };
        assert_eq!(p.check(&empty), None, "a torrent of size zero has no ratio");
        // no overflow with a huge torrent
        let big = SeedProgress { uploaded: u64::MAX, size: u64::MAX, seeded: Duration::ZERO, idle: Duration::ZERO };
        assert_eq!(p.check(&big), Some(StopReason::Ratio));
    }

    #[test]
    fn time_and_idle_stop_at_their_boundaries() {
        let t = SeedPolicy { time: Some(Duration::from_secs(60)), ..SeedPolicy::NONE };
        assert_eq!(t.check(&at(0, 59, 59)), None);
        assert_eq!(t.check(&at(0, 60, 0)), Some(StopReason::Time));
        let i = SeedPolicy { idle: Some(Duration::from_secs(30)), ..SeedPolicy::NONE };
        assert_eq!(i.check(&at(0, 1000, 29)), None, "being old is not being idle");
        assert_eq!(i.check(&at(0, 0, 30)), Some(StopReason::Idle));
    }

    #[test]
    fn the_first_condition_in_order_wins_and_each_is_independent() {
        let all =
            SeedPolicy { ratio: Some(1.0), time: Some(Duration::from_secs(10)), idle: Some(Duration::from_secs(10)) };
        assert_eq!(all.check(&at(1000, 10, 10)), Some(StopReason::Ratio));
        assert_eq!(all.check(&at(1, 10, 10)), Some(StopReason::Time));
        assert_eq!(all.check(&at(1, 1, 10)), Some(StopReason::Idle));
        assert_eq!(all.check(&at(1, 1, 1)), None);
        assert!(!all.is_none());
    }

    #[test]
    fn reasons_read_as_sentences() {
        assert_eq!(StopReason::Ratio.to_string(), "share ratio reached");
        assert_eq!(StopReason::Time.to_string(), "seeding time reached");
        assert_eq!(StopReason::Idle.to_string(), "idle for too long");
    }
}
