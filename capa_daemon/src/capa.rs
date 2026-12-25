//! The daemon's only way into capa's core: the chain file, its rules and every verdict stay there.
//! The functions here convert its types to the daemon's.

use capa_core::bind;
pub use capa_core::bind::Binding;
use capa_core::rt;
use capa_core::verify;
use capa_core::{Children, Options, Policy, Strictness, Verdict};
pub use capa_core::{Error, Match, Spec, ThreadState};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Stage {
    /// How messages spell it: `node`, `node/group`, or `name`.
    pub key: String,
    pub node: String,
    pub group: String,
    pub name: String,
    pub external: bool,
    pub matcher: Match,
    pub cpus: Vec<u32>,
    pub children_cpus: Vec<u32>,
}

/// A thread, told apart from a later one reusing its tid by its start time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Task {
    pub tid: i32,
    pub start: u64,
}

/// `earlier`: the threads its process had when the stage was bound, never its children.
/// `ask`: the thread may not set itself and asks capad to set it from the chain file.
#[derive(Clone, Debug)]
pub struct HeldStage {
    pub binding: Binding,
    pub earlier: Vec<Task>,
    pub ask: bool,
}

pub fn load(path: &str) -> Result<Spec, Error> {
    Spec::load(path)
}

pub fn stages(spec: &Spec) -> Vec<Stage> {
    spec.stages
        .iter()
        .map(|st| Stage {
            key: st.spelled(),
            node: st.node.clone(),
            group: st.group.clone(),
            name: st.name.clone(),
            external: st.external,
            matcher: st.matcher.clone(),
            cpus: st.opts.cpus.clone(),
            children_cpus: st.children_cpus.clone(),
        })
        .collect()
}

fn stage_at(spec: &Spec, index: usize) -> Result<&capa_core::Stage, Error> {
    spec.stages
        .get(index)
        .ok_or_else(|| Error::invalid(format!("capad: no stage {index} in the chain file")))
}

/// Empty, or preflight's report refusing stage `index` on thread `tid`. Memory is judged on the
/// thread's own process.
pub fn refusal(spec: &Spec, index: usize, tid: i32) -> String {
    let host = stage_at(spec, index)
        .and_then(|st| rt::preflight_at("", tid, &st.opts, 0, st.strict).map(|r| (r, st.strict)));
    match host {
        Err(e) => e.what,
        Ok((rep, strict)) => {
            let warned = rep.findings.iter().any(|f| f.verdict == Verdict::Warn);
            if rep.ok() && !(strict == Strictness::Hard && warned) {
                String::new()
            } else {
                rep.to_string()
            }
        }
    }
}

/// Empty when thread `tid` runs as stage `index` declares; verify's report when not.
pub fn drift(spec: &Spec, index: usize, tid: i32) -> String {
    match stage_at(spec, index) {
        Err(e) => e.what,
        Ok(st) => {
            let now = verify::verify(st, tid, Duration::ZERO);
            if now.ok() {
                String::new()
            } else {
                now.to_string()
            }
        }
    }
}

/// Stage `index` on thread `tid`, judged and read back.
pub fn apply(spec: &Spec, index: usize, tid: i32) -> Result<(), Error> {
    let st = stage_at(spec, index)?;
    rt::apply_checked_to(tid, &st.opts, st.strict, 0).map(|_| ())
}

pub fn observe(tid: i32) -> Result<ThreadState, Error> {
    rt::observe(tid)
}

/// Thread `tid` back to `state`, as `observe()` read it before the daemon set it. Only
/// `SCHED_OTHER`, `SCHED_FIFO` and `SCHED_RR` can be put back.
pub fn put_back(tid: i32, state: &ThreadState) -> Result<(), Error> {
    let (policy, priority) = match state.policy {
        libc::SCHED_OTHER => (Policy::Other, 0),
        libc::SCHED_FIFO => (Policy::Fifo, state.priority),
        libc::SCHED_RR => (Policy::RoundRobin, state.priority),
        p => {
            return Err(Error::invalid(format!(
                "capad: policy {p} cannot be put back"
            )));
        }
    };
    let children = if policy.is_rt() && !state.reset_on_fork {
        Children::Inherit
    } else {
        Children::Reset
    };
    rt::apply_to(
        tid,
        &Options {
            policy,
            priority,
            cpus: state.cpus.clone(),
            children,
        },
    )
}

/// Thread `tid`'s affinity only.
pub fn move_to(tid: i32, cpus: &[u32]) -> Result<(), Error> {
    rt::apply_to(
        tid,
        &Options {
            cpus: cpus.to_vec(),
            ..Options::default()
        },
    )
}

pub fn bindings() -> Vec<Binding> {
    bind::bindings()
}

pub fn held_stages() -> Vec<HeldStage> {
    bind::held_stages()
        .into_iter()
        .map(|h| HeldStage {
            binding: h.binding,
            earlier: h
                .earlier
                .into_iter()
                .map(|(tid, start)| Task { tid, start })
                .collect(),
            ask: h.ask,
        })
        .collect()
}

/// The daemon's directory, checked like its record's.
pub fn daemon_dir() -> Result<String, Error> {
    bind::daemon_dir()
}

/// Publish the daemon's record as holding `held`. Empty, or why it was not written.
pub fn record(held: &[Binding]) -> String {
    bind::record_bindings(held)
}

pub fn task_starttime(pid: i32, tid: i32) -> u64 {
    capa_core::record::task_starttime(pid, tid)
}

pub fn bind(target: &str) -> Result<(), Error> {
    bind::bind(target, "").map(|_| ())
}

pub fn this_tid() -> i32 {
    rt::this_tid()
}
