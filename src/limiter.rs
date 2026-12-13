//! Token-bucket rate limiting, shared between sessions.
//!
//! The bucket may go into *debt*: taking `n` bytes while the balance is positive always succeeds,
//! and the caller then waits until the balance recovers. That keeps the long-run average exact
//! without requiring the burst size to be at least as large as the biggest transfer unit.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Limits below this are raised to it; a limit of zero would stall a transfer forever.
pub const MIN_RATE: u64 = 1024;
const MIN_BURST: f64 = 16.0 * 1024.0;

struct State {
    rate: Option<f64>,
    tokens: f64,
    last: Instant,
}

impl State {
    fn capacity(rate: f64) -> f64 {
        (rate * 0.1).max(MIN_BURST) // 100 ms of traffic, at least one block
    }
    fn refill(&mut self, now: Instant) {
        let Some(rate) = self.rate else { return };
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = self.last.max(now);
        self.tokens = (self.tokens + dt * rate).min(Self::capacity(rate));
    }
    /// How long until the balance is positive again (zero if it already is).
    fn wait(&self) -> Duration {
        match self.rate {
            Some(rate) if self.tokens <= 0.0 => Duration::from_secs_f64((-self.tokens / rate).max(0.0) + 0.001),
            _ => Duration::ZERO,
        }
    }
}

pub struct RateLimiter {
    limited: AtomicBool,
    st: Mutex<State>,
}

impl RateLimiter {
    /// `None` = unlimited.
    pub fn new(rate: Option<u64>) -> Self {
        let l = RateLimiter {
            limited: AtomicBool::new(false),
            st: Mutex::new(State { rate: None, tokens: 0.0, last: Instant::now() }),
        };
        l.set_rate(rate);
        l
    }

    /// Change the limit at any time; takes effect for the next transfer.
    pub fn set_rate(&self, rate: Option<u64>) {
        let mut s = self.st.lock().unwrap();
        s.refill(Instant::now());
        let was_unlimited = s.rate.is_none();
        s.rate = rate.map(|r| r.max(MIN_RATE) as f64);
        s.tokens = match s.rate {
            Some(r) if was_unlimited => State::capacity(r), // start with a full burst
            Some(r) => s.tokens.min(State::capacity(r)),
            None => 0.0,
        };
        s.last = Instant::now();
        self.limited.store(s.rate.is_some(), Ordering::Relaxed);
    }
    pub fn rate(&self) -> Option<u64> {
        self.st.lock().unwrap().rate.map(|r| r as u64)
    }
    /// Cheap check (no lock) used on hot paths.
    #[inline]
    pub fn is_limited(&self) -> bool {
        self.limited.load(Ordering::Relaxed)
    }

    /// How long a caller should wait before it may take anything (zero = go ahead).
    pub fn wait_at(&self, now: Instant) -> Duration {
        if !self.is_limited() {
            return Duration::ZERO;
        }
        let mut s = self.st.lock().unwrap();
        s.refill(now);
        s.wait()
    }

    /// Take `n` bytes now if the balance allows (it may go negative). `Err` = retry after that long.
    pub fn try_take_at(&self, now: Instant, n: u64) -> Result<(), Duration> {
        if !self.is_limited() {
            return Ok(());
        }
        let mut s = self.st.lock().unwrap();
        s.refill(now);
        if s.rate.is_none() {
            return Ok(());
        }
        let w = s.wait();
        if w.is_zero() {
            s.tokens -= n as f64;
            Ok(())
        } else {
            Err(w)
        }
    }

    /// Always take `n` bytes; returns how long the caller should pause so the average rate holds.
    pub fn take_at(&self, now: Instant, n: u64) -> Duration {
        if !self.is_limited() {
            return Duration::ZERO;
        }
        let mut s = self.st.lock().unwrap();
        s.refill(now);
        if s.rate.is_none() {
            return Duration::ZERO;
        }
        s.tokens -= n as f64;
        s.wait()
    }

    pub fn try_take(&self, n: u64) -> Result<(), Duration> {
        self.try_take_at(Instant::now(), n)
    }
    pub fn take(&self, n: u64) -> Duration {
        self.take_at(Instant::now(), n)
    }
}

impl std::fmt::Debug for RateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimiter").field("rate", &self.rate()).finish()
    }
}

/// Take from every limiter or none: `Err(wait)` when any of them has no balance.
pub fn try_take_all(limiters: &[&RateLimiter], n: u64, now: Instant) -> Result<(), Duration> {
    let wait = limiters.iter().map(|l| l.wait_at(now)).max().unwrap_or(Duration::ZERO);
    if !wait.is_zero() {
        return Err(wait);
    }
    for l in limiters {
        let _ = l.try_take_at(now, n);
    }
    Ok(())
}

/// Take from every limiter; returns the longest pause any of them asks for.
pub fn take_all(limiters: &[&RateLimiter], n: u64, now: Instant) -> Duration {
    limiters.iter().map(|l| l.take_at(now, n)).max().unwrap_or(Duration::ZERO)
}

/// The tightest limit among `limiters`, if any is set.
pub fn min_rate(limiters: &[&RateLimiter]) -> Option<u64> {
    limiters.iter().filter_map(|l| l.rate()).min()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn unlimited_never_waits() {
        let l = RateLimiter::new(None);
        assert!(!l.is_limited());
        assert_eq!(l.take_at(t0(), u64::MAX / 2), Duration::ZERO);
        assert!(l.try_take_at(t0(), 1 << 40).is_ok());
        assert_eq!(l.rate(), None);
    }

    #[test]
    fn long_run_average_equals_the_rate() {
        // 100 KB/s, taking 16 KiB blocks whenever allowed, simulated for 60 s
        let l = RateLimiter::new(Some(100_000));
        let start = t0();
        let (mut now, mut sent) = (start, 0u64);
        while now.duration_since(start) < Duration::from_secs(60) {
            match l.try_take_at(now, 16_384) {
                Ok(()) => sent += 16_384,
                Err(w) => now += w,
            }
        }
        let avg = sent as f64 / 60.0;
        assert!((avg - 100_000.0).abs() < 2_000.0, "average {avg}");
    }

    #[test]
    fn take_returns_the_pause_that_restores_the_rate() {
        let l = RateLimiter::new(Some(10_000));
        let now = t0();
        assert_eq!(l.take_at(now, 100), Duration::ZERO, "within the burst");
        // 50_000 bytes at 10 KB/s, of which the 16 KiB burst (minus the 100 already taken) is free:
        // debt = 50_000 + 100 - 16_384 = 33_716 bytes = 3.37 s
        let w = l.take_at(now, 50_000);
        assert!(w > Duration::from_millis(3_350) && w < Duration::from_millis(3_420), "{w:?}");
        // after waiting that long the next take is free again
        assert_eq!(l.take_at(now + w + ms(5), 0), Duration::ZERO);
    }

    #[test]
    fn burst_is_capped() {
        let l = RateLimiter::new(Some(1_000_000));
        let now = t0();
        // a long idle period must not bank unlimited credit: 100 ms worth at most
        let later = now + Duration::from_secs(3600);
        assert!(l.try_take_at(later, 100_000).is_ok());
        assert!(l.try_take_at(later, 1).is_err(), "an hour of idling banked only 100 ms of credit");
    }

    #[test]
    fn rate_changes_apply_and_clamp() {
        let l = RateLimiter::new(Some(5));
        assert_eq!(l.rate(), Some(MIN_RATE), "tiny limits are raised, zero would deadlock");
        l.set_rate(Some(50_000));
        assert_eq!(l.rate(), Some(50_000));
        l.set_rate(None);
        assert!(!l.is_limited());
        assert!(l.try_take_at(t0(), 1 << 30).is_ok());
    }

    #[test]
    fn all_or_nothing_across_limiters() {
        let (a, b) = (RateLimiter::new(Some(1_000_000)), RateLimiter::new(Some(2_000)));
        let now = t0();
        assert!(b.try_take_at(now, 100_000).is_ok());
        assert!(b.try_take_at(now, 1).is_err());
        let r = try_take_all(&[&a, &b], 5_000_000, now);
        assert!(r.is_err(), "b has no balance");
        // a must not have been charged for the refused attempt (5 MB would put it deep in debt)
        assert_eq!(a.wait_at(now), Duration::ZERO);
        assert!(try_take_all(&[&a], 10, now).is_ok());
        assert_eq!(min_rate(&[&a, &b]), Some(2_000));
        assert_eq!(min_rate(&[&RateLimiter::new(None)]), None);
        assert!(take_all(&[&a, &b], 10_000, now) > Duration::from_secs(1));
    }

    #[test]
    fn clock_going_backwards_is_harmless() {
        let l = RateLimiter::new(Some(10_000));
        let now = t0();
        l.take_at(now + ms(500), 1000);
        let _ = l.take_at(now, 1000); // earlier instant: must not panic or credit time
    }
}
