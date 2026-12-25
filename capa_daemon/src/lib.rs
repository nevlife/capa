// The bridge's unsafe blocks are the ones cxx generates.
#[allow(unsafe_code, clippy::multiple_unsafe_ops_per_block)]
pub mod ffi;
// Linked for capa_core's archive, which calls the Rust core through its C ABI.
use capa_ffi as _;
pub mod procevents;
pub mod reconcile;
pub mod signals;
pub mod state;
