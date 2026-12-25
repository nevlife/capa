//! Preflight, the counters and the host's layers (`capa_core::preflight`, `capa_core::counters`).

use crate::spec::{capa_spec, spec};
use crate::status::{capa_status, capa_str, text};
use crate::types::{capa_report, capa_thread_state, report, thread_state};
use capa_core::host::Fs;
use capa_core::{Report, preflight};

unsafe fn put(out: *mut *mut capa_report, r: Report) -> capa_status {
    // SAFETY: `out` is valid for a write.
    unsafe { out.write(report(r)) };
    capa_status::CAPA_OK
}

/// preflight(spec) under `root`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_host_preflight_spec(
    root: capa_str,
    s: *const capa_spec,
    out: *mut *mut capa_report,
) -> capa_status {
    // SAFETY: `root` views valid bytes.
    let fs = Fs::new(&unsafe { text(root) });
    // SAFETY: `s` is NULL or live.
    let spec = unsafe { spec(s) };
    // SAFETY: `out` is valid for a write.
    unsafe { put(out, preflight::preflight_spec(&fs, spec)) }
}

/// What `verify()` reads from /proc about thread `tid` in state `*st`, under `root`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_host_verify_now(
    root: capa_str,
    tid: i32,
    st: *const capa_thread_state,
    out: *mut *mut capa_report,
) -> capa_status {
    let mut rep = Report::default();
    // SAFETY: `root` views valid bytes.
    let fs = Fs::new(&unsafe { text(root) });
    // SAFETY: `st` is valid.
    let st = unsafe { &*st };
    // SAFETY: its views are valid.
    let st = unsafe { thread_state(st) };
    capa_core::verify_now(&mut rep, &fs, tid, &st);
    // SAFETY: `out` is valid for a write.
    unsafe { put(out, rep) }
}
