use crate::IoContext;

/// Protocol logic of one connection (HTTP/1.1 now; WebSocket, HTTP/2 later).
///
/// The backend calls these methods and lends the connection's I/O for the duration of the
/// call. It lives here, not in `server`, so a backend can call a handler without depending
/// on any crate above it. The slab entry holds a `Box<dyn ConnectionHandler>`: switching
/// protocol on a live connection means swapping that box.
pub trait ConnectionHandler {
    /// The connection was accepted. Called once, first; `read_buf` is still empty. The place
    /// to limit how long the client may stay silent, since `on_data` may never be called.
    fn on_open(&mut self, _io: &mut dyn IoContext) {}

    /// New bytes are in `read_buf`, or the peer finished sending (`READ_CLOSED`, possibly
    /// with no new bytes). Bytes not consumed are offered again, with more after them.
    fn on_data(&mut self, io: &mut dyn IoContext);

    /// Queued output was sent and the backpressure limit is not in force: a handler that
    /// held back output can write more. Handlers that never hold back can ignore it.
    ///
    /// Not called if everything was sent directly, so hold back only when `readiness()`
    /// lacks `WRITABLE` after a `write`; otherwise keep writing.
    fn on_writable(&mut self, _io: &mut dyn IoContext) {}

    /// The time given to `set_timeout` is over. No default: ignoring it would keep a dead
    /// connection open forever.
    fn on_timeout(&mut self, io: &mut dyn IoContext);

    /// The connection is gone, whichever side closed it. Called exactly once, last;
    /// there is no I/O left to do. Skipped only if the whole event loop is dropped.
    fn on_close(&mut self) {}
}
