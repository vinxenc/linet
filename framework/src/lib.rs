//! linet: a fast HTTP/1.1 server with an API in the style of Express. An application needs only
//! this crate.
//!
//! ```no_run
//! use linet::App;
//!
//! fn main() -> std::io::Result<()> {
//!     linet::listen(8080, async || {
//!         let mut app = App::new();
//!         app.get("/", async |_, res| res.send("Hello, World!"));
//!         app
//!     })
//! }
//! ```
//!
//! [`listen`] has defaults for everything, and [`Server`] has settings. For anything else, such as
//! an [`AcceptPolicy`] or two ports, use what they are made of: [`bind`], [`run`] and [`serve_with`].

mod server;

pub use linet_http::*;
pub use linet_io::{
    AcceptPolicy, Admit, ConnectionHandler, IoContext, Readiness, Watermarks, WorkerStats,
};
pub use linet_rt_tokio::{bind, bind_with, run, serve, serve_until, serve_with};
pub use server::{Server, listen};

/// Compiles and runs the examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../../README.md")]
struct Readme;
