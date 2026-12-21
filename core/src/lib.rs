//! linet-core: errors, config, slab + generation handles, timer wheel.

mod gen_slab;
mod handle;

pub use gen_slab::GenSlab;
pub use handle::Handle;
