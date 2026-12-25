//! capa's logic. The C++ headers (`capa_core/include/capa/`) and the Python module reach it through
//! the C ABI of `capa_ffi`; `capa_daemon` uses it directly. ROS and flux stay outside.

mod error;
pub mod record;
mod sys;

pub use error::{Error, ErrorKind, Result};
