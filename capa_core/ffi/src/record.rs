//! The record line and the thread start time (`capa_core::record`).

use crate::status::capa_str;
use capa_core::record;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_task {
    pub tid: i32,
    pub start: u64,
}

/// A record line. In a `capa_held`, the views live as long as it does.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_record_entry {
    pub node: capa_str,
    pub group: capa_str,
    pub name: capa_str,
    pub pid: i32,
    pub tid: i32,
    pub tid_start: u64,
    pub ask: bool,
    pub earlier: *const capa_task,
    pub earlier_len: usize,
}

/// /proc/<pid>/task/<tid>/stat field 22, 0 when unreadable.
#[unsafe(no_mangle)]
pub extern "C" fn capa_task_starttime(pid: i32, tid: i32) -> u64 {
    record::task_starttime(pid, tid)
}
