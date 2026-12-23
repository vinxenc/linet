//! linet-h1: sans-IO HTTP/1.1 protocol code.
//!
//! Works on byte slices only: no socket, no runtime, no dependency on the I/O layer.

mod request_line;

pub use request_line::{ParseError, RequestLine, Version, parse_request_line};
