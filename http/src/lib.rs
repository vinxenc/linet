//! linet-http: the HTTP server on top of the I/O layer, and its request and response types.
//!
//! [`Http1`] is the HTTP/1.1 connection loop. It sees only `IoContext`, so it runs on any
//! backend.

mod http1;

pub use http1::{Config, Http1, Request, Response};
pub use linet_core::StatusCode;
