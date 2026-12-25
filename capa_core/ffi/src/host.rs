//! Preflight, the counters and the host's layers (`capa_core::preflight`, `capa_core::counters`).

use crate::status::{capa_status, capa_str, items, owned, status_of, text};
use crate::types::{
    capa_options, capa_report, capa_stage, capa_thread_state, options, report, stage, thread_state,
};
use capa_core::host::Fs;
use capa_core::{Error, Report, Spec, Strictness, preflight};
use std::ffi::c_char;
use std::time::Duration;

unsafe fn put(out: *mut *mut capa_report, r: Report) -> capa_status {
    // SAFETY: `out` is valid for a write.
    unsafe { out.write(report(r)) };
    capa_status::CAPA_OK
}

/// The host's findings for thread `tid` (0: the caller) asking for `*opts`, every path read under
/// `root`. No validation of `*opts`: the caller has done it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_host_preflight(
    root: capa_str,
    tid: i32,
    opts: *const capa_options,
    control_priority: i32,
    strict: u32,
    out: *mut *mut capa_report,
) -> capa_status {
    // SAFETY: `opts` is valid.
    let opts = unsafe { &*opts };
    // SAFETY: its views are valid.
    let opts = match unsafe { options(opts) } {
        Ok(o) => o,
        Err(e) => return status_of(&e),
    };
    let Some(strict) = Strictness::from_u32(strict) else {
        return status_of(&Error::invalid(format!(
            "capa: strictness {strict} is not one capa knows"
        )));
    };
    let mut rep = Report::default();
    // SAFETY: `root` views valid bytes.
    let fs = Fs::new(&unsafe { text(root) });
    preflight::preflight_into(&mut rep, &fs, tid, &opts, control_priority, strict);
    // SAFETY: `out` is valid for a write.
    unsafe { put(out, rep) }
}

/// preflight(spec) under `root`. Chain `c` is `chain_lens[c]` indices into `stages`, the chains
/// one after another in `chain_items`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_host_preflight_spec(
    root: capa_str,
    stages: *const capa_stage,
    n: usize,
    chain_items: *const usize,
    chain_lens: *const usize,
    nchains: usize,
    out: *mut *mut capa_report,
) -> capa_status {
    let mut spec = Spec::default();
    // SAFETY: the caller passes `n` valid stages at `stages`.
    for s in unsafe { items(stages, n) } {
        // SAFETY: as above.
        match unsafe { stage(s) } {
            Ok(st) => spec.stages.push(st),
            Err(e) => return status_of(&e),
        }
    }
    // SAFETY: the caller passes `nchains` lengths, and as many indices as they add up to.
    let lens = unsafe { items(chain_lens, nchains) };
    let total = lens.iter().sum();
    // SAFETY: as above.
    let mut rest = unsafe { items(chain_items, total) };
    for &len in lens {
        let (chain, after) = rest.split_at(len);
        spec.chains.push(chain.to_vec());
        rest = after;
    }
    // SAFETY: `root` views valid bytes.
    let fs = Fs::new(&unsafe { text(root) });
    // SAFETY: `out` is valid for a write.
    unsafe { put(out, preflight::preflight_spec(&fs, &spec)) }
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

/// Thread `tid`'s and its cpus' counters, read `window_ms` apart, judged for `*stage`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_host_verify_window(
    st: *const capa_stage,
    tid: i32,
    window_ms: i64,
    out: *mut *mut capa_report,
) -> capa_status {
    // SAFETY: `st` is valid.
    let st = unsafe { &*st };
    // SAFETY: its views are valid.
    let st = match unsafe { stage(st) } {
        Ok(s) => s,
        Err(e) => return status_of(&e),
    };
    let mut rep = Report::default();
    let window = Duration::from_millis(u64::try_from(window_ms).unwrap_or(0));
    capa_core::verify_window(&mut rep, &st, tid, window);
    // SAFETY: `out` is valid for a write.
    unsafe { put(out, rep) }
}

/// Seccomp, LSM label and hidepid of this process, or "": free with `capa_string_free`.
#[unsafe(no_mangle)]
pub extern "C" fn capa_host_blocking_layers() -> *mut c_char {
    owned(&preflight::blocking_layers(&Fs::new("")))
}
