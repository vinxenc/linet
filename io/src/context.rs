use std::io;
use std::net::IpAddr;
use std::task::Waker;
use std::time::Duration;

use crate::{ConnectionHandler, Readiness};

/// A backend stops reading while this many bytes wait for the handler to consume them.
///
/// A handler that needs more than this to make progress is not called again, so its own
/// limits (request head size, for example) must not be higher.
pub const MAX_INPUT: usize = 64 * 1024;

/// What a connection handler may do with its connection's I/O.
///
/// A backend (`rt-tokio`, later `rt-uring`) implements this and lends it as
/// `&mut dyn IoContext` to the active `ConnectionHandler`, which never sees the socket.
pub trait IoContext {
    /// Bytes received and not consumed yet, oldest first.
    fn read_buf(&self) -> &[u8];

    /// Marks the first `n` bytes of `read_buf` as handled. The backend keeps the rest
    /// (an incomplete request) for the next call.
    fn consume(&mut self, n: usize);

    /// Sends bytes. The backend writes what the socket accepts and queues the rest.
    fn write(&mut self, bytes: &[u8]);

    /// Sends `head`, then `body`. The same as two calls of [`write`](Self::write), but a backend can
    /// do it with one system call: so a large `body` need not be copied behind its head for that.
    fn write_both(&mut self, head: &[u8], body: &[u8]) {
        self.write(head);
        self.write(body);
    }

    /// The address of the client, or of the proxy that has connected for it. One of IPv4 is always
    /// written as such, never as `::ffff:1.2.3.4`.
    ///
    /// Asks the system each time, so that a connection need not keep what few handlers use: if yours
    /// does for every request, ask in `on_open`. An error if the connection is gone already.
    fn peer_ip(&self) -> io::Result<IpAddr>;

    /// Last readiness reported for the socket, e.g. `READ_CLOSED` once the peer is done.
    fn readiness(&self) -> Readiness;

    /// Asks for one call of `on_timeout` when `after` is over, in place of the one asked for
    /// before.
    ///
    /// While output is queued, the time starts again whenever the peer takes some of it: a slow
    /// reader is fine, one that stopped is not.
    fn set_timeout(&mut self, after: Duration);

    /// A waker for this connection: waking it, on any thread, makes the backend call `on_wake`.
    /// It may outlive the connection and then does nothing.
    ///
    /// Makes a new one each time, so ask for it only when there is something to wait for.
    fn waker(&self) -> Waker;

    /// Gives the connection to another handler, for a client that switches to another protocol.
    /// It happens once the current call returns, and that was the last one for the old handler:
    /// it is dropped, without `on_close`.
    ///
    /// The new one gets `on_open`, then the bytes that were not consumed. Output that is queued is
    /// still sent first. The timeout of the old one is off. Nothing happens if the connection ends
    /// in the same call.
    fn upgrade(&mut self, handler: Box<dyn ConnectionHandler>);

    /// Graceful close: stop reading, send everything already written, then close.
    ///
    /// A peer that only reads slowly still gets everything. A peer that keeps sending may
    /// lose the end of the output: the backend waits for it to finish, but not forever.
    fn shutdown(&mut self);

    /// Abort: close now and drop any queued output.
    fn stop(&mut self);
}

// Compile-time check, no runtime code: fails to build unless the trait can be used as
// `dyn IoContext` (the slab stores handlers behind `dyn`, so they receive it the same way).
const _: Option<&dyn IoContext> = None;
