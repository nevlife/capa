//! The chain file (`capa_core::spec`). A `capa_spec` is immutable once loaded; NULL is the empty
//! spec of a process with no file.

use crate::status::{capa_status, capa_str, items, status_of, text, view};
use crate::types::capa_stage;
use capa_core::{GroupContent, Spec, Stage};

pub struct capa_spec(pub(crate) Spec);

/// None in a `size_t` answer.
pub const CAPA_NONE: usize = usize::MAX;

static EMPTY: Spec = Spec {
    stages: Vec::new(),
    chains: Vec::new(),
};

/// The spec `s` points to; NULL is the empty one.
pub(crate) unsafe fn spec<'a>(s: *const capa_spec) -> &'a Spec {
    if s.is_null() {
        return &EMPTY;
    }
    // SAFETY: a non-NULL `s` is a live capa_spec.
    &unsafe { &*s }.0
}

/// The file at `path`, or with `from_env` the one `CAPA_SPEC` names (an empty spec, `*out` NULL,
/// when it names none). Free with `capa_spec_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_spec_load(
    path: capa_str,
    from_env: i32,
    out: *mut *mut capa_spec,
) -> capa_status {
    let loaded = if from_env != 0 {
        Spec::load_env()
    } else {
        // SAFETY: `path` views valid bytes.
        Spec::load(&unsafe { text(path) })
    };
    match loaded {
        Ok(s) => {
            let handle = if s.stages.is_empty() && s.chains.is_empty() {
                std::ptr::null_mut()
            } else {
                Box::into_raw(Box::new(capa_spec(s)))
            };
            // SAFETY: `out` is valid for a write.
            unsafe { out.write(handle) };
            capa_status::CAPA_OK
        }
        Err(e) => status_of(&e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_spec_free(s: *mut capa_spec) {
    if !s.is_null() {
        // SAFETY: a non-NULL `s` came from capa_spec_load and is freed once.
        drop(unsafe { Box::from_raw(s) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_spec_len(s: *const capa_spec) -> usize {
    // SAFETY: `s` is NULL or live.
    unsafe { spec(s) }.stages.len()
}

pub(crate) fn stage_view(st: &Stage) -> capa_stage {
    use crate::types::capa_options;
    capa_stage {
        node: view(&st.node),
        group: view(&st.group),
        holds_subscription: view(&st.holds.subscription),
        holds_service: view(&st.holds.service),
        name: view(&st.name),
        kind: st.kind as u32,
        external: st.external,
        expect_priority: st.expect_priority,
        match_irq: view(&st.matcher.irq),
        match_process: view(&st.matcher.process),
        match_arg: view(&st.matcher.arg),
        match_thread: view(&st.matcher.thread),
        children_cpus: st.children_cpus.as_ptr(),
        children_cpus_len: st.children_cpus.len(),
        opts: capa_options {
            policy: st.opts.policy as u32,
            priority: st.opts.priority,
            cpus: st.opts.cpus.as_ptr(),
            cpus_len: st.opts.cpus.len(),
            children: st.opts.children as u32,
        },
        strict: st.strict as u32,
        deadline_ms: st.deadline_ms,
        deadline_step_ns: st.deadline_step_ns,
        deadline_group: st.deadline_group,
        deadline_group_cpus: st.deadline_group_cpus,
        chain: view(&st.chain),
    }
}

/// Stage `i`, viewing `s`; false past the end.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_spec_stage(
    s: *const capa_spec,
    i: usize,
    out: *mut capa_stage,
) -> bool {
    // SAFETY: `s` is NULL or live.
    let Some(st) = unsafe { spec(s) }.stages.get(i) else {
        return false;
    };
    // SAFETY: `out` is valid for a write.
    unsafe { out.write(stage_view(st)) };
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_spec_chains(s: *const capa_spec) -> usize {
    // SAFETY: `s` is NULL or live.
    unsafe { spec(s) }.chains.len()
}

/// Chain `c`'s stages as indices in flow order, viewing `s`; false past the end.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_spec_chain(
    s: *const capa_spec,
    c: usize,
    stages: *mut *const usize,
    len: *mut usize,
) -> bool {
    // SAFETY: `s` is NULL or live.
    let Some(chain) = unsafe { spec(s) }.chains.get(c) else {
        return false;
    };
    // SAFETY: `stages` and `len` are valid for writes.
    unsafe { stages.write(chain.as_ptr()) };
    // SAFETY: as above.
    unsafe { len.write(chain.len()) };
    true
}

/// The stage `target` (and `group`) names, or `CAPA_NONE`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_spec_find(
    s: *const capa_spec,
    target: capa_str,
    group: capa_str,
) -> usize {
    // SAFETY: `s` is NULL or live.
    let spec = unsafe { spec(s) };
    // SAFETY: the views are valid.
    let (target, group) = (unsafe { text(target) }, unsafe { text(group) });
    spec.find(&target, &group).unwrap_or(CAPA_NONE)
}

/// `capa_spec_find`, with a stage the file does not name `CAPA_FAILED`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_spec_stage_index(
    s: *const capa_spec,
    target: capa_str,
    group: capa_str,
    out: *mut usize,
) -> capa_status {
    // SAFETY: `s` is NULL or live.
    let spec = unsafe { spec(s) };
    // SAFETY: the views are valid.
    let (target, group) = (unsafe { text(target) }, unsafe { text(group) });
    match spec.stage(&target, &group) {
        Ok(i) => {
            // SAFETY: `out` is valid for a write.
            unsafe { out.write(i) };
            capa_status::CAPA_OK
        }
        Err(e) => status_of(&e),
    }
}

/// The external stages' indices into `out`, which holds `capa_spec_len` of them; returns how many.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_spec_external(s: *const capa_spec, out: *mut usize) -> usize {
    // SAFETY: `s` is NULL or live.
    let spec = unsafe { spec(s) };
    let all = spec.external();
    if all.is_empty() {
        return 0;
    }
    // SAFETY: `out` holds as many entries as the spec has stages, and these are no more.
    let out = unsafe { std::slice::from_raw_parts_mut(out, spec.stages.len()) };
    out[..all.len()].copy_from_slice(&all);
    all.len()
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct capa_group_content {
    pub is_default: bool,
    pub subscriptions: *const capa_str,
    pub subscriptions_len: usize,
    pub services: *const capa_str,
    pub services_len: usize,
}

/// For each of the `n` groups of `node`, the stage the file declares for it or `CAPA_NONE`, into
/// `out`'s `n` entries. `CAPA_FAILED` when one group is claimed twice or one stage by two groups.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn capa_spec_declared(
    s: *const capa_spec,
    node: capa_str,
    groups: *const capa_group_content,
    n: usize,
    out: *mut usize,
) -> capa_status {
    // SAFETY: the caller passes `n` groups at `groups`, each viewing valid names.
    let groups: Vec<GroupContent> = unsafe { items(groups, n) }
        .iter()
        .map(|g| GroupContent {
            is_default: g.is_default,
            // SAFETY: as above.
            subscriptions: unsafe { items(g.subscriptions, g.subscriptions_len) }
                .iter()
                // SAFETY: as above.
                .map(|v| unsafe { text(*v) })
                .collect(),
            // SAFETY: as above.
            services: unsafe { items(g.services, g.services_len) }
                .iter()
                // SAFETY: as above.
                .map(|v| unsafe { text(*v) })
                .collect(),
        })
        .collect();
    // SAFETY: `s` is NULL or live.
    let spec = unsafe { spec(s) };
    // SAFETY: `node` views valid bytes.
    let node = unsafe { text(node) };
    match spec.declared(&node, &groups) {
        Ok(found) if !found.is_empty() => {
            // SAFETY: `out` holds `n` entries, and `found` has one per group.
            let out = unsafe { std::slice::from_raw_parts_mut(out, found.len()) };
            for (o, f) in out.iter_mut().zip(found) {
                *o = f.unwrap_or(CAPA_NONE);
            }
            capa_status::CAPA_OK
        }
        Ok(_) => capa_status::CAPA_OK,
        Err(e) => status_of(&e),
    }
}
