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
