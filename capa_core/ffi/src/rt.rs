//! Applying and reading back (`capa_core::rt`).

use crate::status::{capa_status, capa_str, owned, status, status_of, text};
use crate::types::{
    capa_finding, capa_options, capa_report, capa_thread_state, options, report, thread_state,
};
use capa_core::{Error, Finding, MAX_CPUS, Options, Report, Strictness, ThreadState, Verdict, rt};
use std::ffi::c_char;

/// A thread as the kernel reports it, in caller memory: at most `CAPA_MAX_CPUS` cpus.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_observed {
    pub policy: i32,
    pub priority: i32,
    pub reset_on_fork: bool,
    pub cpus_len: usize,
    pub cpus: [u32; MAX_CPUS as usize],
}

pub const CAPA_MAX_CPUS: u32 = MAX_CPUS;

unsafe fn put_state(out: *mut capa_observed, st: &ThreadState) {
    let mut cpus = [0u32; MAX_CPUS as usize];
    let n = st.cpus.len().min(cpus.len());
    cpus[..n].copy_from_slice(&st.cpus[..n]);
    let o = capa_observed {
        policy: st.policy,
        priority: st.priority,
        reset_on_fork: st.reset_on_fork,
        cpus_len: n,
        cpus,
    };
    // SAFETY: the caller's `out` is valid for a write.
    unsafe { out.write(o) };
}

unsafe fn opts_of(opts: *const capa_options) -> Result<Options, Error> {
    // SAFETY: `opts` is valid.
    let opts = unsafe { &*opts };
    // SAFETY: its views are valid.
    unsafe { options(opts) }
}

fn strictness(v: u32) -> Result<Strictness, Error> {
    Strictness::from_u32(v)
        .ok_or_else(|| Error::invalid(format!("capa: strictness {v} is not one capa knows")))
}

unsafe fn put_report(out: *mut *mut capa_report, r: Result<Report, Error>) -> capa_status {
    match r {
        Ok(rep) => {
            // SAFETY: the caller's `out` is valid for a write.
            unsafe { out.write(report(rep)) };
            capa_status::CAPA_OK
        }
        Err(e) => status_of(&e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_options_validate(opts: *const capa_options) -> capa_status {
    // SAFETY: `opts` is valid.
    status(unsafe { opts_of(opts) }.and_then(|o| o.validate()))
}

/// The syscalls alone on thread `tid` (0: the caller), all-or-nothing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_apply_to(tid: i32, opts: *const capa_options) -> capa_status {
    // SAFETY: `opts` is valid.
    status(unsafe { opts_of(opts) }.and_then(|o| rt::apply_to(tid, &o)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_current(out: *mut capa_observed) {
    // SAFETY: `out` is valid for a write.
    unsafe { put_state(out, &rt::current()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn capa_this_tid() -> i32 {
    rt::this_tid()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_observe(tid: i32, out: *mut capa_observed) -> capa_status {
    match rt::observe(tid) {
        Ok(st) => {
            // SAFETY: `out` is valid for a write.
            unsafe { put_state(out, &st) };
            capa_status::CAPA_OK
        }
        Err(e) => status_of(&e),
    }
}

/// preflight on thread `tid` (0: the caller), every path read under `root`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_preflight_at(
    root: capa_str,
    tid: i32,
    opts: *const capa_options,
    control_priority: i32,
    strict: u32,
    out: *mut *mut capa_report,
) -> capa_status {
    // SAFETY: `root` views valid bytes.
    let root = unsafe { text(root) };
    // SAFETY: `opts` is valid.
    let r = unsafe { opts_of(opts) }
        .and_then(|o| rt::preflight_at(&root, tid, &o, control_priority, strictness(strict)?));
    // SAFETY: `out` is valid for a write.
    unsafe { put_report(out, r) }
}

/// Why `*got` is not what `*opts` asks for, or "": free with `capa_string_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_mismatch(
    opts: *const capa_options,
    got: *const capa_thread_state,
) -> *mut c_char {
    // SAFETY: `got` is valid.
    let got = unsafe { &*got };
    // SAFETY: its views are valid.
    let got = unsafe { thread_state(got) };
    // SAFETY: `opts` is valid.
    match unsafe { opts_of(opts) } {
        Ok(o) => owned(&rt::mismatch(&o, &got)),
        Err(e) => owned(&e.what),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_apply_checked_to(
    tid: i32,
    opts: *const capa_options,
    strict: u32,
    control_priority: i32,
    out: *mut *mut capa_report,
) -> capa_status {
    // SAFETY: `opts` is valid.
    let r = unsafe { opts_of(opts) }
        .and_then(|o| rt::apply_checked_to(tid, &o, strictness(strict)?, control_priority));
    // SAFETY: `out` is valid for a write.
    unsafe { put_report(out, r) }
}

/// `Report::to_string()` of `n` findings: free with `capa_string_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_report_text(findings: *const capa_finding, n: usize) -> *mut c_char {
    // SAFETY: the caller passes `n` findings at `findings`, each viewing valid bytes.
    let all = unsafe { crate::status::items(findings, n) };
    let mut rep = Report::default();
    for f in all {
        rep.findings.push(Finding {
            // SAFETY: as above.
            id: unsafe { text(f.id) },
            // An unknown verdict cannot come from C++; it prints as unknown.
            verdict: Verdict::from_u32(f.verdict).unwrap_or(Verdict::Unknown),
            // SAFETY: as above.
            detail: unsafe { text(f.detail) },
        });
    }
    owned(&rep.to_string())
}
