//! linet-http: the HTTP server on top of the I/O layer, its request and response types, the
//! router, and the API in the style of Express.
//!
//! [`Http1`] is the HTTP/1.1 connection loop. It sees only `IoContext`, so it runs on any
//! backend. [`RouteTable`] knows nothing of it: it only gets a method and a path. [`App`] puts the two
//! together.

mod app;
mod body;
mod error;
mod http1;
mod message;
mod middleware;
mod route_table;
#[cfg(feature = "tls")]
mod tls;

pub use app::{App, Req, Res, Responding, Router, Sent};
pub use body::{Body, BodyStream, BodyWriter};
pub use error::HttpError;
pub use http1::{Config, Http1};
pub use linet_core::StatusCode;
pub use message::{Request, Response};
pub use middleware::{Flow, Locals, Next};
pub use route_table::{Params, RouteTable};
/// The version that [`Tls::new`] takes its config from.
#[cfg(feature = "tls")]
pub use rustls;
#[cfg(feature = "tls")]
pub use tls::Tls;

/// Compiles and runs the examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../../README.md")]
struct Readme;
