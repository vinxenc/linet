//! linet-h1: sans-IO HTTP/1.1 protocol code.
//!
//! Works on byte slices only: no socket, no runtime, no clock, no dependency on the I/O layer.

mod head;
mod request_line;
mod response;

pub use head::{Head, Header, parse_head};
pub use request_line::{ParseError, RequestLine, Version, parse_request_line};
pub use response::ResponseHead;
