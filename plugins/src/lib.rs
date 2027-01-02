//! linet-plugins: optional parts for an app, a module for each. All are added with
//! [`App::use_plugin`](linet_http::App::use_plugin). They use only the public API, so an application can
//! have its own in the same way.
//!
//! - [`AcceptLimits`]: how many clients a worker has, and takes per second.
//! - [`ClientIp`]: the address of the client, for handlers.
//! - [`Cors`]: lets pages of other sites use the server.
//! - [`Logger`]: one line, or whatever you like, for each request.
//! - [`SlowPolls`]: finds handlers that hold up the event loop.
//!
//! Not a plugin but a function for handlers is [`valid`]: the rules of `#[derive(Validate)]` for what a client
//! sends.
//!
//! `examples/auth.rs` of the repository has a guard that checks a JWT, and `examples/metrics.rs` numbers
//! for Prometheus.

mod accept;
mod client_ip;
mod cors;
mod logger;
mod slow_polls;
mod validate;

pub use accept::AcceptLimits;
pub use client_ip::ClientIp;
pub use cors::{Cors, Origins};
pub use logger::{Entry, Logger};
pub use slow_polls::{SlowPoll, SlowPolls};
pub use validate::valid;

/// Compiles and runs the examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
