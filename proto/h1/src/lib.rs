//! linet-h1: sans-IO HTTP/1.1 protocol code.
//!
//! Works on byte slices only: no socket, no runtime, no clock, no dependency on the I/O layer.

mod chunked;
mod head;
mod response;

pub use chunked::{Chunked, ChunkedError};
pub use head::{Body, Head, parse_head};
pub use httparse::{Error, Header};
pub use response::{CONTINUE, Framing, LAST_CHUNK, ResponseHead, write_chunk};
