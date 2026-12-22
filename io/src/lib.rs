//! linet-io: the I/O layer between protocol code and a runtime backend.
//!
//! A backend (tokio + mio today, io_uring later) implements the `IoContext` trait defined
//! here, and the connection loop in `server` talks only to that trait. Swapping the backend
//! changes nothing above it. Protocol parsers stay sans-IO and do not depend on this crate.

mod context;
mod readiness;
mod write_buf;

pub use context::IoContext;
pub use readiness::Readiness;
pub use write_buf::{Watermarks, WriteBuf};
