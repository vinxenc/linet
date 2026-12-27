//! linet-http: the HTTP server on top of the I/O layer, its request and response types, and
//! the router.
//!
//! [`Http1`] is the HTTP/1.1 connection loop. It sees only `IoContext`, so it runs on any
//! backend. [`Router`] knows nothing of it: it only gets a method and a path.

mod http1;
mod message;
mod router;

pub use http1::{Config, Http1};
pub use linet_core::StatusCode;
pub use message::{Request, Response};
pub use router::{Params, Router};
