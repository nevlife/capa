//! The stages this process holds, the deadline scopes and the records others read
//! (`capa_core::bind`, `capa_core::verify`).

use crate::record::{capa_record_entry, capa_task};
use crate::spec::{capa_spec, spec};
use crate::status::{capa_status, capa_str, items, owned, status_of, text, view};
use crate::types::{capa_report, capa_stage, report, stage};
use capa_core::bind::{self, Binding, HeldStage, Scope};
use capa_core::{Error, Report, Stage, verify};
use std::ffi::c_char;
use std::time::Duration;

unsafe fn stage_of(st: *const capa_stage) -> Result<Stage, Error> {
    // SAFETY: `st` is valid.
    let st = unsafe { &*st };
    // SAFETY: its views are valid.
    unsafe { stage(st) }
}

unsafe fn put(out: *mut *mut capa_report, r: Result<Report, Error>) -> capa_status {
    match r {
        Ok(rep) => {
            // SAFETY: the caller's `out` is valid for a write.
            unsafe { out.write(report(rep)) };
            capa_status::CAPA_OK
        }
        Err(e) => status_of(&e),
    }
}

/// Applies `*st` to the calling thread, which then holds it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_apply_checked_stage(
    st: *const capa_stage,
    out: *mut *mut capa_report,
) -> capa_status {
    // SAFETY: `st` is valid.
    let r = unsafe { stage_of(st) }.and_then(|s| bind::apply_checked_stage(&s));
    // SAFETY: `out` is valid for a write.
    unsafe { put(out, r) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_bind(
    target: capa_str,
    group: capa_str,
    out: *mut *mut capa_report,
) -> capa_status {
    // SAFETY: the views are valid.
    let (target, group) = (unsafe { text(target) }, unsafe { text(group) });
    // SAFETY: `out` is valid for a write.
    unsafe { put(out, bind::bind(&target, &group)) }
}

/// `*out` NULL when the file declares no stage there that a thread binds itself.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_bind_declared(
    target: capa_str,
    group: capa_str,
    out: *mut *mut capa_report,
) -> capa_status {
    // SAFETY: the views are valid.
    let (target, group) = (unsafe { text(target) }, unsafe { text(group) });
    match bind::bind_declared(&target, &group) {
        Ok(found) => {
            let r = found.map_or(std::ptr::null_mut(), report);
            // SAFETY: `out` is valid for a write.
            unsafe { out.write(r) };
            capa_status::CAPA_OK
        }
        Err(e) => status_of(&e),
    }
}

/// What a deadline scope keeps between its begin and its end, in the C++ object.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_scope {
    pub outer: i32,
    pub outer_job: i64,
    pub has_outer_left: bool,
    pub outer_left: i64,
    pub has_left: bool,
    pub left: i64,
}

fn scope_view(s: &Scope) -> capa_scope {
    capa_scope {
        outer: s.outer,
        outer_job: s.outer_job,
        has_outer_left: s.outer_left.is_some(),
        outer_left: s.outer_left.unwrap_or(0),
        has_left: s.left.is_some(),
        left: s.left.unwrap_or(0),
    }
}

/// Opens a deadline scope on this thread for a frame `age_ns` old.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_scope_begin(age_ns: i64, out: *mut capa_scope) {
    let s = bind::scope_begin(age_ns);
    // SAFETY: `out` is valid for a write.
    unsafe { out.write(scope_view(&s)) };
}

/// Ends the scope `*s` began, on the thread that began it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_scope_end(s: *const capa_scope) {
    // SAFETY: `s` is valid.
    let s = unsafe { &*s };
    bind::scope_end(&Scope {
        outer: s.outer,
        outer_job: s.outer_job,
        outer_left: s.has_outer_left.then_some(s.outer_left),
        left: s.has_left.then_some(s.left),
    });
}

/// `left()` of the innermost scope open on this thread; false outside one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_deadline_left(out: *mut i64) -> bool {
    let Some(left) = bind::deadline_left() else {
        return false;
    };
    // SAFETY: `out` is valid for a write.
    unsafe { out.write(left) };
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_refused_raises(st: *const capa_stage) -> u64 {
    // SAFETY: `st` is valid.
    unsafe { stage_of(st) }.map_or(0, |s| bind::refused_raises(&s))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_unstamped(st: *const capa_stage) -> u64 {
    // SAFETY: `st` is valid.
    unsafe { stage_of(st) }.map_or(0, |s| bind::unstamped(&s))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_late(st: *const capa_stage) -> u64 {
    // SAFETY: `st` is valid.
    unsafe { stage_of(st) }.map_or(0, |s| bind::late(&s))
}

#[unsafe(no_mangle)]
pub extern "C" fn capa_deadline_order_fallbacks() -> u64 {
    bind::deadline_order_fallbacks()
}

/// The older of two stamps into `*out`; false for none.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_oldest_stamp(
    has_oldest: i32,
    oldest: u64,
    has_stamp: i32,
    stamp: u64,
    out: *mut u64,
) -> bool {
    let Some(v) = bind::oldest_stamp(
        (has_oldest != 0).then_some(oldest),
        (has_stamp != 0).then_some(stamp),
    ) else {
        return false;
    };
    // SAFETY: `out` is valid for a write.
    unsafe { out.write(v) };
    true
}

/// Whether a stamp scope opens a deadline scope, `*age_ns` old; `*first_unstamped` for the
/// stage's first callback without a stamp.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_stamp_age(
    has_stamp: i32,
    stamp_ns: u64,
    now_ns: i64,
    age_ns: *mut i64,
    first_unstamped: *mut bool,
) -> bool {
    let (age, first) = bind::stamp_age((has_stamp != 0).then_some(stamp_ns), now_ns);
    // SAFETY: both outputs are valid for writes.
    unsafe { age_ns.write(age.unwrap_or(0)) };
    // SAFETY: as above.
    unsafe { first_unstamped.write(first) };
    age.is_some()
}

/// After the scope opened: counts it late, and true for the stage's first far stamp.
#[unsafe(no_mangle)]
pub extern "C" fn capa_stamp_opened(age_ns: i64, has_left: i32, left_ns: i64) -> bool {
    bind::stamp_opened(age_ns, (has_left != 0).then_some(left_ns))
}

pub struct capa_held(Vec<HeldStage>, Vec<Vec<capa_task>>);

/// Every stage a live record says a thread holds. Free with `capa_held_free`.
#[unsafe(no_mangle)]
pub extern "C" fn capa_held_stages() -> *mut capa_held {
    let all = bind::held_stages();
    let tasks = all
        .iter()
        .map(|h| {
            h.earlier
                .iter()
                .map(|&(tid, start)| capa_task { tid, start })
                .collect()
        })
        .collect();
    Box::into_raw(Box::new(capa_held(all, tasks)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_held_free(h: *mut capa_held) {
    if !h.is_null() {
        // SAFETY: a non-NULL `h` came from capa_held_stages and is freed once.
        drop(unsafe { Box::from_raw(h) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_held_len(h: *const capa_held) -> usize {
    // SAFETY: `h` is live.
    unsafe { &*h }.0.len()
}

/// Stage `i` of `held`, viewing it; `tid_start` is 0. False past the end.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_held_get(
    held: *const capa_held,
    i: usize,
    out: *mut capa_record_entry,
) -> bool {
    // SAFETY: `held` is live.
    let held = unsafe { &*held };
    let (Some(s), Some(t)) = (held.0.get(i), held.1.get(i)) else {
        return false;
    };
    let e = capa_record_entry {
        node: view(&s.binding.node),
        group: view(&s.binding.group),
        name: view(&s.binding.name),
        pid: s.binding.pid,
        tid: s.binding.tid,
        tid_start: 0,
        ask: s.ask,
        earlier: t.as_ptr(),
        earlier_len: t.len(),
    };
    // SAFETY: `out` is valid for a write.
    unsafe { out.write(e) };
    true
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_binding {
    pub node: capa_str,
    pub group: capa_str,
    pub name: capa_str,
    pub pid: i32,
    pub tid: i32,
}

/// The daemon's record of `n` bindings. "" or why it was not written: free with
/// `capa_string_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_record_bindings(held: *const capa_binding, n: usize) -> *mut c_char {
    // SAFETY: the caller passes `n` bindings at `held`, each viewing valid bytes.
    let held: Vec<Binding> = unsafe { items(held, n) }
        .iter()
        .map(|b| Binding {
            // SAFETY: as above.
            node: unsafe { text(b.node) },
            // SAFETY: as above.
            group: unsafe { text(b.group) },
            // SAFETY: as above.
            name: unsafe { text(b.name) },
            pid: b.pid,
            tid: b.tid,
        })
        .collect();
    owned(&bind::record_bindings(&held))
}

/// `CAPA_DAEMON_DIR` (default /run/capa), created if missing, into `*out` (free with
/// `capa_string_free`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_daemon_dir(out: *mut *mut c_char) -> capa_status {
    match bind::daemon_dir() {
        Ok(d) => {
            // SAFETY: `out` is valid for a write.
            unsafe { out.write(owned(&d)) };
            capa_status::CAPA_OK
        }
        Err(e) => status_of(&e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_verify(
    st: *const capa_stage,
    tid: i32,
    window_ms: i64,
    out: *mut *mut capa_report,
) -> capa_status {
    let window = Duration::from_millis(u64::try_from(window_ms).unwrap_or(0));
    // SAFETY: `st` is valid.
    let r = unsafe { stage_of(st) }.map(|s| verify::verify(&s, tid, window));
    // SAFETY: `out` is valid for a write.
    unsafe { put(out, r) }
}

/// Process `pid`'s RT threads against the file; 0: this process, by its own claims.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_verify_process(
    s: *const capa_spec,
    pid: i32,
    self_: i32,
    out: *mut *mut capa_report,
) -> capa_status {
    // SAFETY: `s` is NULL or live.
    let spec = unsafe { spec(s) };
    let r = if self_ != 0 {
        Ok(verify::verify_process_self(spec))
    } else {
        verify::verify_process(spec, pid)
    };
    // SAFETY: `out` is valid for a write.
    unsafe { put(out, r) }
}

/// How messages spell the stage: free with `capa_string_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_stage_name(st: *const capa_stage) -> *mut c_char {
    // SAFETY: `st` is valid.
    match unsafe { stage_of(st) } {
        Ok(s) => owned(&s.spelled()),
        Err(e) => owned(&e.what),
    }
}

/// The lowest priority the stage reserves; its own without a deadline.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_stage_lowest_priority(st: *const capa_stage) -> i32 {
    // SAFETY: `st` is valid.
    unsafe { stage_of(st) }.map_or(0, |s| s.lowest_priority())
}

/// `CAPA_INVALID_ARGUMENT` for an external stage, naming `caller`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_stage_reject_external(
    st: *const capa_stage,
    caller: capa_str,
) -> capa_status {
    // SAFETY: `caller` views valid bytes.
    let caller = unsafe { text(caller) };
    // SAFETY: `st` is valid.
    match unsafe { stage_of(st) }.and_then(|s| s.reject_external(&caller)) {
        Ok(()) => capa_status::CAPA_OK,
        Err(e) => status_of(&e),
    }
}
