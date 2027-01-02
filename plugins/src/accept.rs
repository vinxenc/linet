use std::net::SocketAddr;
use std::time::{Duration, Instant};

use linet_http::{App, Plugin};
use linet_io::{AcceptPolicy, Admit, WorkerStats};

const WINDOW: Duration = Duration::from_secs(1);
const FULL: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\n\
    Content-Length: 0\r\nConnection: close\r\nRetry-After: 1\r\n\r\n";

/// Limits the clients of one worker. So divide a limit for the whole server by the number of workers.
///
/// ```
/// use linet_http::App;
/// use linet_plugins::AcceptLimits;
///
/// let mut app = App::new();
/// app.use_plugin(AcceptLimits::new(10_000, 500));
/// ```
#[derive(Clone, Debug)]
pub struct AcceptLimits {
    max_open: usize,
    per_second: u32,
    start: Option<Instant>,
    /// Since `start`.
    count: u32,
}

impl AcceptLimits {
    /// With `max_open` connections, the next client gets a 503 and is closed. It is not encrypted:
    /// with TLS, the client only sees a handshake that fails. Those with a 503 count too, until
    /// they have closed. After `per_second` clients
    /// in a second, the others wait in the kernel for the rest of it.
    pub fn new(max_open: usize, per_second: u32) -> Self {
        Self {
            max_open,
            per_second,
            start: None,
            count: 0,
        }
    }
}

impl AcceptPolicy for AcceptLimits {
    fn on_accept(&mut self, _peer: SocketAddr, stats: &WorkerStats) -> Admit {
        if stats.open >= self.max_open {
            return Admit::Respond(FULL);
        }
        // ponytail: fixed windows, so up to twice as many around the end of one. A token bucket if
        // that matters.
        let gone = self.start.map_or(WINDOW, |start| start.elapsed());
        if gone >= WINDOW {
            (self.start, self.count) = (Some(Instant::now()), 0);
        }
        self.count += 1;
        if self.count < self.per_second {
            return Admit::Accept;
        }
        let rest = if gone >= WINDOW {
            WINDOW
        } else {
            WINDOW - gone
        };
        // `start` stays: if another policy refuses this client, there is no pause.
        Admit::Pause(rest)
    }
}

impl<S: 'static> Plugin<S> for AcceptLimits {
    fn install(self, app: &mut App<S>) {
        app.accept_policy(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accept(limits: &mut AcceptLimits, open: usize) -> Admit {
        let stats = WorkerStats { open, accepted: 0 };
        limits.on_accept(([127, 0, 0, 1], 0).into(), &stats)
    }

    #[test]
    fn a_full_worker_answers_503() {
        let mut limits = AcceptLimits::new(2, u32::MAX);
        assert_eq!(accept(&mut limits, 1), Admit::Accept);
        assert_eq!(accept(&mut limits, 2), Admit::Respond(FULL));
        assert_eq!(accept(&mut limits, 1), Admit::Accept);
    }

    #[test]
    fn the_last_client_of_a_second_starts_a_pause() {
        let mut limits = AcceptLimits::new(usize::MAX, 3);
        for _ in 0..2 {
            assert_eq!(accept(&mut limits, 0), Admit::Accept);
            assert_eq!(accept(&mut limits, 0), Admit::Accept);
            let Admit::Pause(rest) = accept(&mut limits, 0) else {
                panic!("no pause");
            };
            assert!(rest > Duration::ZERO && rest <= WINDOW);
            limits.start = limits.start.and_then(|start| start.checked_sub(rest)); // the pause
        }
    }

    #[test]
    fn without_the_pause_the_limit_still_counts() {
        let mut limits = AcceptLimits::new(usize::MAX, 2);
        assert_eq!(accept(&mut limits, 0), Admit::Accept);
        for _ in 0..3 {
            assert!(matches!(accept(&mut limits, 0), Admit::Pause(_)));
        }
    }

    #[test]
    fn an_old_window_does_not_count() {
        let mut limits = AcceptLimits::new(usize::MAX, 2);
        assert_eq!(accept(&mut limits, 0), Admit::Accept);
        limits.start = limits.start.and_then(|start| start.checked_sub(WINDOW));
        assert_eq!(accept(&mut limits, 0), Admit::Accept);
    }
}
