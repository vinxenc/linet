use crate::Readiness;

/// What a connection handler may do with its connection's I/O.
///
/// A backend (`rt-tokio`, later `rt-uring`) implements this; the connection loop in
/// `server` hands `&mut dyn IoContext` to the active handler, which never sees the socket.
pub trait IoContext {
    /// Bytes received and not consumed yet, oldest first.
    fn read_buf(&self) -> &[u8];

    /// Marks the first `n` bytes of `read_buf` as handled. The backend keeps the rest
    /// (an incomplete request) for the next call.
    fn consume(&mut self, n: usize);

    /// Sends bytes. The backend writes what the socket accepts and queues the rest.
    fn write(&mut self, bytes: &[u8]);

    /// Last readiness reported for the socket, e.g. `READ_CLOSED` once the peer is done.
    fn readiness(&self) -> Readiness;

    /// Graceful close: stop reading, send everything already written, then close.
    fn shutdown(&mut self);

    /// Abort: close now and drop any queued output.
    fn stop(&mut self);
}

// Compile-time check, no runtime code: fails to build unless the trait can be used as
// `dyn IoContext` (the slab stores handlers behind `dyn`, so they receive it the same way).
const _: Option<&dyn IoContext> = None;
