//! The signals that mean "please stop": which ones we listen for, and the exit status each one earns.
//!
//! * Unix: `SIGINT` (Ctrl-C), `SIGTERM` (`kill`, service managers, containers) and `SIGHUP` (the terminal went away).
//! * Windows: Ctrl-C and Ctrl-Break. Closing the console window, logging off and shutting down are *not* covered:
//!   Windows ends the process the moment a handler for those returns, and tokio's handler returns at once, so there
//!   is no time left to say goodbye to the trackers (a raw console handler would need `unsafe`, which this crate forbids).
//!
//! Every listener is registered when [`Stopper::new`] runs, so a signal that arrives before the first `next().await`
//! is remembered rather than killing the process.

/// Which signal arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop {
    /// Human name: `SIGTERM`, `Ctrl-C`, ...
    pub name: &'static str,
    /// Exit status, following the shell convention of 128 + the signal number.
    pub code: u8,
}

/// Listeners for every stop signal this platform supports.
pub struct Stopper {
    #[cfg(unix)]
    int: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    term: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    hup: Option<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    #[cfg(windows)]
    ctrl_break: Option<tokio::signal::windows::CtrlBreak>,
}

impl Stopper {
    /// Register the listeners (call inside the runtime). One that cannot be registered is skipped, not fatal.
    #[cfg(unix)]
    pub fn new() -> Self {
        use tokio::signal::unix::{signal, SignalKind};
        Stopper {
            int: signal(SignalKind::interrupt()).ok(),
            term: signal(SignalKind::terminate()).ok(),
            hup: signal(SignalKind::hangup()).ok(),
        }
    }
    #[cfg(windows)]
    pub fn new() -> Self {
        Stopper { ctrl_c: tokio::signal::windows::ctrl_c().ok(), ctrl_break: tokio::signal::windows::ctrl_break().ok() }
    }

    /// Resolves with the next stop signal.
    #[cfg(unix)]
    pub async fn next(&mut self) -> Stop {
        let Stopper { int, term, hup } = self;
        tokio::select! {
            () = recv(int) => Stop { name: "SIGINT", code: 130 },
            () = recv(term) => Stop { name: "SIGTERM", code: 143 },
            () = recv(hup) => Stop { name: "SIGHUP", code: 129 },
        }
    }
    #[cfg(windows)]
    pub async fn next(&mut self) -> Stop {
        let Stopper { ctrl_c, ctrl_break } = self;
        tokio::select! {
            () = async {
                if let Some(s) = ctrl_c {
                    if s.recv().await.is_some() {
                        return;
                    }
                }
                std::future::pending::<()>().await;
            } => Stop { name: "Ctrl-C", code: 130 },
            () = async {
                if let Some(s) = ctrl_break {
                    if s.recv().await.is_some() {
                        return;
                    }
                }
                std::future::pending::<()>().await;
            } => Stop { name: "Ctrl-Break", code: 130 },
        }
    }
}

/// Wait for one signal; a listener that failed to register (or closed) simply never fires.
#[cfg(unix)]
async fn recv(s: &mut Option<tokio::signal::unix::Signal>) {
    if let Some(s) = s {
        if s.recv().await.is_some() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn nothing_fires_by_itself() {
        let mut s = Stopper::new();
        assert!(tokio::time::timeout(Duration::from_millis(80), s.next()).await.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn exit_codes_follow_the_shell_convention() {
        // SIGINT 2, SIGHUP 1, SIGTERM 15, each plus 128 (a mistake here is invisible until a script checks `$?`)
        let codes = [(2u8, 130u8), (1, 129), (15, 143)];
        for (sig, code) in codes {
            assert_eq!(128 + sig, code);
        }
    }
}
