//! The C views of the C++ structs, and the report handle.

use crate::status::{capa_str, items, text, view};
use capa_core::{
    Children, Error, Holds, Kind, Match, Options, Policy, Report, Stage, Strictness, ThreadState,
};

/// C++ `capa::Options`. The enums are their C++ numbers.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_options {
    pub policy: u32,
    pub priority: i32,
    pub cpus: *const u32,
    pub cpus_len: usize,
    pub children: u32,
}

/// C++ `capa::Stage`, viewing the caller's strings and arrays.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_stage {
    pub node: capa_str,
    pub group: capa_str,
    pub holds_subscription: capa_str,
    pub holds_service: capa_str,
    pub name: capa_str,
    pub kind: u32,
    pub external: bool,
    pub expect_priority: i32,
    pub match_irq: capa_str,
    pub match_process: capa_str,
    pub match_arg: capa_str,
    pub match_thread: capa_str,
    pub children_cpus: *const u32,
    pub children_cpus_len: usize,
    pub opts: capa_options,
    pub strict: u32,
    pub deadline_ms: i64,
    pub deadline_step_ns: i64,
    pub deadline_group: i32,
    pub deadline_group_cpus: i32,
    pub chain: capa_str,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_thread_state {
    pub policy: i32,
    pub priority: i32,
    pub cpus: *const u32,
    pub cpus_len: usize,
    pub reset_on_fork: bool,
}

/// A finding of a `capa_report`, viewing it.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_finding {
    pub id: capa_str,
    pub verdict: u32,
    pub detail: capa_str,
}

fn out_of_range(what: &str, v: u32) -> Error {
    Error::invalid(format!("capa: {what} {v} is not one capa knows"))
}

pub(crate) unsafe fn options(o: &capa_options) -> Result<Options, Error> {
    Ok(Options {
        policy: Policy::from_u32(o.policy).ok_or_else(|| out_of_range("policy", o.policy))?,
        priority: o.priority,
        // SAFETY: the caller passes `cpus_len` cpus at `cpus`.
        cpus: unsafe { items(o.cpus, o.cpus_len) }.to_vec(),
        children: Children::from_u32(o.children)
            .ok_or_else(|| out_of_range("children", o.children))?,
    })
}

pub(crate) unsafe fn stage(s: &capa_stage) -> Result<Stage, Error> {
    // SAFETY: every view of `s` is valid, as the caller promises for a capa_stage.
    let t = |v: capa_str| unsafe { text(v) };
    Ok(Stage {
        node: t(s.node),
        group: t(s.group),
        holds: Holds {
            subscription: t(s.holds_subscription),
            service: t(s.holds_service),
        },
        name: t(s.name),
        kind: Kind::from_u32(s.kind).ok_or_else(|| out_of_range("kind", s.kind))?,
        external: s.external,
        expect_priority: s.expect_priority,
        matcher: Match {
            irq: t(s.match_irq),
            process: t(s.match_process),
            arg: t(s.match_arg),
            thread: t(s.match_thread),
        },
        // SAFETY: as above.
        children_cpus: unsafe { items(s.children_cpus, s.children_cpus_len) }.to_vec(),
        // SAFETY: as above.
        opts: unsafe { options(&s.opts) }?,
        strict: Strictness::from_u32(s.strict)
            .ok_or_else(|| out_of_range("strictness", s.strict))?,
        deadline_ms: s.deadline_ms,
        deadline_step_ns: s.deadline_step_ns,
        deadline_group: s.deadline_group,
        deadline_group_cpus: s.deadline_group_cpus,
        chain: t(s.chain),
    })
}

pub(crate) unsafe fn thread_state(s: &capa_thread_state) -> ThreadState {
    ThreadState {
        policy: s.policy,
        priority: s.priority,
        // SAFETY: the caller passes `cpus_len` cpus at `cpus`.
        cpus: unsafe { items(s.cpus, s.cpus_len) }.to_vec(),
        reset_on_fork: s.reset_on_fork,
    }
}

pub struct capa_report(pub(crate) Report);

pub(crate) fn report(r: Report) -> *mut capa_report {
    Box::into_raw(Box::new(capa_report(r)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_report_free(r: *mut capa_report) {
    if !r.is_null() {
        // SAFETY: a non-NULL `r` came from a capa_ function returning a report, freed once.
        drop(unsafe { Box::from_raw(r) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_report_len(r: *const capa_report) -> usize {
    // SAFETY: `r` is a live report.
    unsafe { &*r }.0.findings.len()
}

/// Finding `i`, viewing `r`; false past the end.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_report_finding(
    r: *const capa_report,
    i: usize,
    out: *mut capa_finding,
) -> bool {
    // SAFETY: `r` is a live report.
    let Some(f) = unsafe { &*r }.0.findings.get(i) else {
        return false;
    };
    let finding = capa_finding {
        id: view(&f.id),
        verdict: f.verdict as u32,
        detail: view(&f.detail),
    };
    // SAFETY: `out` is valid for a write.
    unsafe { out.write(finding) };
    true
}
