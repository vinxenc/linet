//! linet-io: the I/O layer between protocol code and a runtime backend.
//!
//! A backend (tokio + mio today, io_uring later) implements the `IoContext` trait defined
//! here and calls a `ConnectionHandler`, which sees only that trait. Swapping the backend
//! changes nothing above it. Protocol parsers stay sans-IO and do not depend on this crate.

mod accept;
mod context;
mod handler;
mod readiness;
mod write_buf;

pub use accept::{AcceptPolicy, Admit, WorkerStats};
pub use context::{IoContext, MAX_INPUT};
pub use handler::ConnectionHandler;
pub use readiness::Readiness;
pub use write_buf::{Watermarks, WriteBuf};
