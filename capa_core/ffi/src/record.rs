//! The records (`capa_core::record`). Until the stage claims move to Rust, the C++ core writes its
//! own bind record through these.

use crate::status::{capa_status, capa_str, items, owned, status_of, text, view};
use capa_core::Error;
use capa_core::record::{self, Entry, Process, Writer};
use std::ffi::c_char;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_task {
    pub tid: i32,
    pub start: u64,
}

/// A record line. In a `capa_record_live`, the views live as long as it does.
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

pub const CAPA_WRITER_BIND: u32 = 0;
pub const CAPA_WRITER_DAEMON: u32 = 1;

fn writer(w: u32) -> Option<Writer> {
    match w {
        CAPA_WRITER_BIND => Some(Writer::Bind),
        CAPA_WRITER_DAEMON => Some(Writer::Daemon),
        _ => None,
    }
}

fn tasks(t: &[(i32, u64)]) -> Vec<capa_task> {
    t.iter()
        .map(|&(tid, start)| capa_task { tid, start })
        .collect()
}

/// Writes `writer`'s record of this process. `CAPA_FAILED` says why it was not written.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_record_publish(
    writer_: u32,
    entries: *const capa_record_entry,
    n: usize,
) -> capa_status {
    let Some(w) = writer(writer_) else {
        return status_of(&Error::invalid(format!("capa: no record writer {writer_}")));
    };
    // SAFETY: the caller passes `n` entries at `entries`, each viewing valid bytes and tasks.
    let entries: Vec<Entry> = unsafe { items(entries, n) }
        .iter()
        .map(|e| Entry {
            // SAFETY: as above.
            node: unsafe { text(e.node) },
            // SAFETY: as above.
            group: unsafe { text(e.group) },
            // SAFETY: as above.
            name: unsafe { text(e.name) },
            pid: e.pid,
            tid: e.tid,
            tid_start: e.tid_start,
            ask: e.ask,
            // SAFETY: as above.
            earlier: unsafe { items(e.earlier, e.earlier_len) }
                .iter()
                .map(|t| (t.tid, t.start))
                .collect(),
        })
        .collect();
    match record::publish(w, &entries) {
        Ok(()) => capa_status::CAPA_OK,
        Err(why) => status_of(&Error::failed(why)),
    }
}

/// In a forked child, from an atfork handler: drops the parent's records without touching them.
#[unsafe(no_mangle)]
pub extern "C" fn capa_record_forget_after_fork() {
    record::forget_after_fork();
}

pub struct capa_record_live {
    procs: Vec<Process>,
    earlier: Vec<Vec<Vec<capa_task>>>,
}

/// Every record a reader believes. Free with `capa_record_live_free`.
#[unsafe(no_mangle)]
pub extern "C" fn capa_record_read_live() -> *mut capa_record_live {
    let procs = record::read_live();
    let earlier = procs
        .iter()
        .map(|p| p.entries.iter().map(|e| tasks(&e.earlier)).collect())
        .collect();
    Box::into_raw(Box::new(capa_record_live { procs, earlier }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_record_live_free(live: *mut capa_record_live) {
    if !live.is_null() {
        // SAFETY: a non-NULL `live` came from capa_record_read_live and is freed once.
        drop(unsafe { Box::from_raw(live) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_record_live_len(live: *const capa_record_live) -> usize {
    // SAFETY: `live` came from capa_record_read_live and is not freed.
    unsafe { &*live }.procs.len()
}

/// The pid of record `i` and how many entries it holds; false past the end.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_record_live_process(
    live: *const capa_record_live,
    i: usize,
    pid: *mut i32,
    entries: *mut usize,
) -> bool {
    // SAFETY: `live` came from capa_record_read_live and is not freed.
    let Some(p) = unsafe { &*live }.procs.get(i) else {
        return false;
    };
    // SAFETY: `pid` and `entries` are valid for writes.
    unsafe {
        pid.write(p.pid);
    }
    // SAFETY: as above.
    unsafe {
        entries.write(p.entries.len());
    }
    true
}

/// Entry `j` of record `i`, viewing `live`; false past the end.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_record_live_entry(
    live: *const capa_record_live,
    i: usize,
    j: usize,
    out: *mut capa_record_entry,
) -> bool {
    // SAFETY: `live` came from capa_record_read_live and is not freed.
    let live = unsafe { &*live };
    let (Some(e), Some(t)) = (
        live.procs.get(i).and_then(|p| p.entries.get(j)),
        live.earlier.get(i).and_then(|p| p.get(j)),
    ) else {
        return false;
    };
    let entry = capa_record_entry {
        node: view(&e.node),
        group: view(&e.group),
        name: view(&e.name),
        pid: e.pid,
        tid: e.tid,
        tid_start: e.tid_start,
        ask: e.ask,
        earlier: t.as_ptr(),
        earlier_len: t.len(),
    };
    // SAFETY: `out` is valid for a write.
    unsafe { out.write(entry) };
    true
}

pub struct capa_tasks(Vec<capa_task>);

/// The threads of process `pid` with their start times. Free with `capa_tasks_free`.
#[unsafe(no_mangle)]
pub extern "C" fn capa_record_tasks_of(pid: i32) -> *mut capa_tasks {
    Box::into_raw(Box::new(capa_tasks(tasks(&record::tasks_of(pid)))))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_tasks_free(t: *mut capa_tasks) {
    if !t.is_null() {
        // SAFETY: a non-NULL `t` came from a capa_ function returning capa_tasks and is freed once.
        drop(unsafe { Box::from_raw(t) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_tasks_len(t: *const capa_tasks) -> usize {
    // SAFETY: `t` is a live capa_tasks.
    unsafe { &*t }.0.len()
}

/// The tasks, valid while `t` lives.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_tasks_data(t: *const capa_tasks) -> *const capa_task {
    // SAFETY: `t` is a live capa_tasks.
    unsafe { &*t }.0.as_ptr()
}

/// `CAPA_DAEMON_DIR` (default /run/capa), created if missing, into `*out` (free with
/// `capa_string_free`). `CAPA_FAILED`, saying why, when it is not this user's or others can write
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_record_daemon_dir(out: *mut *mut c_char) -> capa_status {
    match record::daemon_dir() {
        Ok(d) => {
            // SAFETY: `out` is valid for a write.
            unsafe { out.write(owned(&d)) };
            capa_status::CAPA_OK
        }
        Err(why) => status_of(&Error::failed(why)),
    }
}

/// /proc/<pid>/task/<tid>/stat field 22, 0 when unreadable.
#[unsafe(no_mangle)]
pub extern "C" fn capa_task_starttime(pid: i32, tid: i32) -> u64 {
    record::task_starttime(pid, tid)
}
