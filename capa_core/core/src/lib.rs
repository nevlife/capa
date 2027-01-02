//! capa's logic. The C++ headers (`capa_core/include/capa/`) and the Python module reach it through
//! the C ABI of `capa_ffi`; `capa_daemon` uses it directly. ROS and flux stay outside.

pub mod bind;
mod counters;
mod error;
pub mod host;
mod order;
pub mod preflight;
pub mod record;
pub mod rt;
pub mod spec;
mod sys;
mod table;
mod types;
pub mod verify;
mod yaml;

pub use counters::{verify_now, verify_window};
pub use error::{Error, ErrorKind, Result};
pub use spec::GroupContent;
pub use types::*;
