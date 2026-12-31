//! linet-rt-tokio: the tokio + mio backend.
//!
//! `serve` is the event loop of one worker: a mio `Poll` watches every socket, tokio watches
//! only that `Poll`, and one future drives all connections. `Conn` moves the bytes of one
//! connection between its socket and its buffers. `serve_until` is `serve` with an end: it stops
//! accepting when told to, and gives the open connections some time to finish. `serve_with` also
//! asks an `AcceptPolicy` about each new client.
//!
//! `bind` and `run` start several workers: one thread, runtime and listener each, with nothing
//! shared between them.

mod conn;
mod worker;
mod workers;

use conn::Conn;
pub use worker::{serve, serve_until, serve_with};
pub use workers::{bind, bind_with, run};
