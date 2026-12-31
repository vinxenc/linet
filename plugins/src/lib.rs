//! linet-plugins: optional middleware for `linet-http`, and limits for new clients, a module for each.
//! They use only the public API, so an application can have its own in the same way.
//!
//! - [`AcceptLimits`]: how many clients a worker has, and takes per second.
//! - [`cors`]: lets pages of other sites use the server.
//! - [`logger`]: one line, or whatever you like, for each request.
//! - [`slow_polls`]: finds handlers that hold up the event loop.
//! - [`valid`]: the rules of `#[derive(Validate)]` for what a client sends.
//!
//! `examples/auth.rs` of the repository has a guard that checks a JWT, and `examples/metrics.rs` numbers
//! for Prometheus.

mod accept;
mod cors;
mod logger;
mod slow_polls;
mod validate;

pub use accept::AcceptLimits;
pub use cors::{Cors, Origins, cors};
pub use logger::{Entry, logger};
pub use slow_polls::{SlowPoll, slow_polls};
pub use validate::valid;

/// Compiles and runs the examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

/// Runs an app without a connection.
#[cfg(test)]
mod testing;
