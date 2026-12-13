//! Optional hot-path counters. Compiled to nothing unless the `stats` feature is on.
#[cfg(feature = "stats")]
mod on {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    macro_rules! counters { ($($n:ident),*) => { $( pub static $n: AtomicU64 = AtomicU64::new(0); )* } }
    counters!(
        SERVE_CALLS,
        SERVE_REQS,
        SOCK_READS,
        SOCK_READ_BYTES,
        SOCK_WRITES,
        SOCK_WRITE_BYTES,
        PIECES_FINISHED,
        REQ_MSGS_SENT
    );
    pub fn add(c: &AtomicU64, n: u64) {
        c.fetch_add(n, Relaxed);
    }
    pub fn get(c: &AtomicU64) -> u64 {
        c.load(Relaxed)
    }
}
#[cfg(feature = "stats")]
pub use on::*;

/// Bump a counter: `stat!(SERVE_CALLS)` or `stat!(SOCK_READ_BYTES, n)`.
#[macro_export]
macro_rules! stat {
    ($c:ident) => {
        $crate::stat!($c, 1)
    };
    ($c:ident, $n:expr) => {
        #[cfg(feature = "stats")]
        {
            $crate::stats::add(&$crate::stats::$c, $n as u64);
        }
    };
}
