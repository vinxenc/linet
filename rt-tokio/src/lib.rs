//! linet-rt-tokio: the tokio + mio backend.
//!
//! `serve` is the event loop of one worker: a mio `Poll` watches every socket, tokio watches
//! only that `Poll`, and one future drives all connections. `Conn` moves the bytes of one
//! connection between its socket and its buffers.
//!
//! `bind` and `run` start several workers: one thread, runtime and listener each, with nothing
//! shared between them.

mod conn;
mod worker;
mod workers;

use conn::Conn;
pub use worker::serve;
pub use workers::{bind, run};
