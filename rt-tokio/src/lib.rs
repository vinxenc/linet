//! linet-rt-tokio: the tokio + mio backend.
//!
//! `serve` is the event loop of one worker: a mio `Poll` watches every socket, tokio watches
//! only that `Poll`, and one future drives all connections. `Conn` moves the bytes of one
//! connection between its socket and its buffers. Several workers come next.

mod conn;
mod worker;

use conn::Conn;
pub use worker::serve;
