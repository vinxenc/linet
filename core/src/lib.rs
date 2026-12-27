//! linet-core: what several crates share: slab + generation handles, HTTP status codes.

mod gen_slab;
mod handle;

pub use gen_slab::GenSlab;
pub use handle::Handle;
pub use http::StatusCode;
