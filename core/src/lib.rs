//! linet-core: what several crates share: slab + generation handles, HTTP types.

mod gen_slab;
mod handle;

pub use gen_slab::GenSlab;
pub use handle::Handle;
pub use http::{HeaderName, HeaderValue, StatusCode, header};
