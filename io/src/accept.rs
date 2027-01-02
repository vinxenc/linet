use std::net::SocketAddr;
use std::time::Duration;

/// Decides about each new client of one worker, before anything is read from it. The backend only
/// carries out the decision.
///
/// `()` accepts everyone, and costs nothing. Called in the event loop, so it must not wait.
pub trait AcceptPolicy {
    /// A client has connected. `stats` counts it as accepted, but not as open yet. The address of one of
    /// IPv4 is always written as such, never as `::ffff:1.2.3.4`.
    fn on_accept(&mut self, _peer: SocketAddr, _stats: &WorkerStats) -> Admit {
        Admit::Accept
    }

    /// A connection is gone, and `stats` no longer counts it. Not called for [`Admit::Close`], nor
    /// for what is still open when the event loop ends.
    fn on_close(&mut self, _stats: &WorkerStats) {}
}

impl AcceptPolicy for () {}

/// Asks them in turn. The first that refuses the client decides: the others are not asked, and there is no
/// pause, even if one before it wanted that. Of several pauses, the longest counts. Each hears of every
/// connection that is gone.
impl AcceptPolicy for Vec<Box<dyn AcceptPolicy>> {
    fn on_accept(&mut self, peer: SocketAddr, stats: &WorkerStats) -> Admit {
        let mut longest = None;
        for policy in self {
            match policy.on_accept(peer, stats) {
                Admit::Accept => {}
                Admit::Pause(time) => longest = longest.max(Some(time)),
                refused => return refused,
            }
        }
        longest.map_or(Admit::Accept, Admit::Pause)
    }

    fn on_close(&mut self, stats: &WorkerStats) {
        for policy in self {
            policy.on_close(stats);
        }
    }
}

/// What happens to a new client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    Accept,
    /// Close it at once, without an answer.
    Close,
    /// Send these bytes, e.g. a whole 503, and close it. It is open until the client closes too,
    /// or for a few seconds. Not with TLS: the client expects a handshake.
    Respond(&'static [u8]),
    /// Accept this one, but no others for this long. The kernel lets them wait, up to the backlog.
    Pause(Duration),
}

/// The connections of one worker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkerStats {
    /// Open now, also those that are only waiting for the client to close.
    pub open: usize,
    /// Taken from the kernel since the start, also those that were refused.
    pub accepted: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Always(Admit);

    impl AcceptPolicy for Always {
        fn on_accept(&mut self, _peer: SocketAddr, _stats: &WorkerStats) -> Admit {
            self.0
        }
    }

    #[test]
    fn the_first_refusal_or_the_longest_pause_counts() {
        let pause = |seconds| Admit::Pause(Duration::from_secs(seconds));
        for (all, expected) in [
            (&[][..], Admit::Accept),
            (&[Admit::Accept, Admit::Accept], Admit::Accept),
            (&[pause(1), pause(3), pause(2), Admit::Accept], pause(3)),
            (&[pause(1), Admit::Close, Admit::Accept], Admit::Close),
            (&[Admit::Respond(b"a"), Admit::Close], Admit::Respond(b"a")),
        ] {
            let boxed = |&admit| Box::new(Always(admit)) as Box<dyn AcceptPolicy>;
            let mut policies: Vec<_> = all.iter().map(boxed).collect();
            let admit = policies.on_accept(([127, 0, 0, 1], 0).into(), &WorkerStats::default());
            assert_eq!(admit, expected, "{all:?}");
        }
    }
}
