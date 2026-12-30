//! linet-plugins: optional middleware for `linet-http`, a module for each. They use only its public
//! API, so an application can have its own in the same way.
//!
//! - [`cors`]: lets pages of other sites use the server.
//! - [`logger`]: one line, or whatever you like, for each request.
//! - [`valid`]: the rules of `#[derive(Validate)]` for what a client sends.
//!
//! `examples/auth.rs` of the repository has all of them, and a guard that checks a JWT.

mod cors;
mod logger;
mod validate;

pub use cors::{Cors, Origins, cors};
pub use logger::{Entry, logger};
pub use validate::valid;

/// Compiles and runs the examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

/// Runs an app without a connection.
#[cfg(test)]
mod testing;
