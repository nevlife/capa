//! C ABI over `capa_core`, for the C++ headers in `capa_core/include/capa/`. The header is
//! `include/capa_ffi.h`, written by hand; `tests/header.rs` keeps it in step with these functions.
//! The contracts every function shares are stated once, at the top of the header.
#![allow(non_camel_case_types)]
#![allow(clippy::missing_safety_doc)]

mod record;
mod status;

pub use record::*;
pub use status::*;
