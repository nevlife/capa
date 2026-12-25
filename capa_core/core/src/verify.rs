//! Whether a stage's thread runs as declared, and which RT threads of a process the file explains.

use crate::bind::{held_by, refused_raises, stuck};
use crate::counters::{verify_now, verify_window};
use crate::host::{Fs, list_some, overlap, parse_cpu_list, trimmed};
use crate::record::{self, parse_number};
use crate::rt::observe;
use crate::sys;
use crate::types::{Children, Policy, Report, Spec, Stage, Strictness, ThreadState, Verdict};
use crate::{Error, Result};
use std::collections::BTreeMap;
use std::time::Duration;

fn sched_name(policy: i32) -> &'static str {
    match policy {
        libc::SCHED_OTHER => "SCHED_OTHER",
        libc::SCHED_FIFO => "SCHED_FIFO",
        libc::SCHED_RR => "SCHED_RR",
        libc::SCHED_BATCH => "SCHED_BATCH",
        libc::SCHED_IDLE => "SCHED_IDLE",
        _ => "an unnamed policy",
    }
}

fn cpu_list(cpus: &[u32]) -> String {
    if cpus.is_empty() {
        return "every cpu".to_owned();
    }
    let items: Vec<String> = cpus.iter().map(u32::to_string).collect();
    items.join(",")
}

fn sched_policy(p: Policy) -> i32 {
    match p {
        Policy::Fifo => libc::SCHED_FIFO,
        Policy::RoundRobin => libc::SCHED_RR,
        Policy::Inherit | Policy::Other => libc::SCHED_OTHER,
    }
}

fn within(observed: &[u32], declared: &[u32]) -> bool {
    observed.iter().all(|c| declared.contains(c))
}

fn runs_as(stage: &Stage, st: &ThreadState) -> bool {
    if stage.external {
        return stage.expect_priority > 0 && stage.expect_priority == st.priority;
    }
    if sched_policy(stage.opts.policy) != st.policy || stage.opts.priority != st.priority {
        return false;
    }
    stage.opts.cpus.is_empty() || within(&st.cpus, &stage.opts.cpus)
}

// The thread holding a stage is explained by it, whatever it runs at: a holder that drifted is
// verify()'s finding, not an unexplained thread. A child of a stage whose children inherit is
// explained while it runs at that stage's scheduling. Any other thread at a stage's values got
// there without capa.
fn explains(stage: &Stage, st: &ThreadState, tid: i32, held: &BTreeMap<String, i32>) -> bool {
    if held.get(&stage.spelled()) == Some(&tid) {
        return true;
    }
    if !runs_as(stage, st) {
        return false;
    }
    stage.external || stage.opts.children == Children::Inherit
}

/// The caller resolves `tid`: nothing in the file maps a stage to a kernel thread. A nonzero
/// `window` also reads the thread's and its cpus' counters twice, `window` apart.
// One finding after another, in the order the C++ core gave them.
#[allow(clippy::too_many_lines)]
pub fn verify(stage: &Stage, tid: i32, window: Duration) -> Report {
    let where_ = stage.spelled();
    let mut rep = Report::default();
    let mut st = match observe(tid) {
        Ok(s) => s,
        Err(e) => {
            // Not an omitted finding: a stage whose thread cannot be read is the case where a
            // declaration silently covers nothing, which is what declaring it was for.
            rep.add(
                "observed-thread",
                Verdict::Fail,
                format!("stage {where_} cannot be read: {}", e.what),
            );
            return rep;
        }
    };
    // An external stage says only what priority it should already be at, so a claim about policy
    // has to be derived from that: a nonzero RT priority is only reachable under an RT policy.
    let rt_expected = stage.is_rt();
    let want_priority = stage.priority();
    let observed_rt = st.policy == libc::SCHED_FIFO || st.policy == libc::SCHED_RR;
    let runs = sched_name(st.policy);

    if stage.external {
        if !rt_expected {
            rep.add(
                "observed-policy",
                Verdict::Unknown,
                format!(
                    "external stage {where_} declares no expect_priority, so the file claims \
                     nothing about its policy; it runs {runs}"
                ),
            );
        } else if !observed_rt {
            rep.add(
                "observed-policy",
                Verdict::Fail,
                format!(
                    "external stage {where_} is expected at RT priority {want_priority}, but its \
                     thread runs {runs}"
                ),
            );
        } else {
            rep.add(
                "observed-policy",
                Verdict::Ok,
                format!("{where_} runs {runs}"),
            );
        }
    } else if stage.opts.policy == Policy::Inherit {
        rep.add(
            "observed-policy",
            Verdict::Unknown,
            format!(
                "stage {where_} asks for no policy, so there is nothing to check; it runs {runs}"
            ),
        );
    } else {
        let want = sched_policy(stage.opts.policy);
        rep.add(
            "observed-policy",
            if want == st.policy {
                Verdict::Ok
            } else {
                Verdict::Fail
            },
            format!(
                "stage {where_} declares {} and its thread runs {runs}",
                sched_name(want)
            ),
        );
    }

    if rt_expected {
        let low = stage.lowest_priority();
        rep.add(
            "observed-priority",
            if st.priority >= low && st.priority <= want_priority {
                Verdict::Ok
            } else {
                Verdict::Fail
            },
            format!(
                "stage {where_} declares priority {}{want_priority} and its thread runs at {}",
                if stage.by_deadline() {
                    format!("{low} to ")
                } else {
                    String::new()
                },
                st.priority
            ),
        );
    } else {
        rep.add(
            "observed-priority",
            Verdict::Unknown,
            format!(
                "stage {where_} declares no RT priority; its thread reports {}",
                st.priority
            ),
        );
    }
    // Only the thread's own process knows where its scopes want it.
    if stage.by_deadline() && !stage.external {
        if record::task_starttime(sys::getpid(), tid) == 0 {
            rep.add(
                "deadline-raise",
                Verdict::Unknown,
                format!(
                    "stage {where_}: its thread is not of this process, and only that process \
                     sees a refused raise"
                ),
            );
        } else if stuck(&where_) {
            rep.add(
                "deadline-raise",
                Verdict::Warn,
                format!(
                    "stage {where_}: the kernel refused to raise its thread back to \
                     {want_priority} ({} times in all); it runs at {} until a later scope raises \
                     it",
                    refused_raises(stage),
                    st.priority
                ),
            );
        } else {
            rep.add(
                "deadline-raise",
                Verdict::Ok,
                format!("stage {where_}: no refused raise outstanding"),
            );
        }
    }

    if stage.external || !rt_expected {
        rep.add(
            "observed-children",
            Verdict::Unknown,
            format!("stage {where_} passes no RT policy on, so children are not checked"),
        );
    } else {
        let want_reset = stage.opts.children == Children::Reset;
        rep.add(
            "observed-children",
            if want_reset == st.reset_on_fork {
                Verdict::Ok
            } else {
                Verdict::Fail
            },
            format!(
                "stage {where_} declares children={} and its thread has SCHED_RESET_ON_FORK {}",
                if want_reset { "reset" } else { "inherit" },
                if st.reset_on_fork { "set" } else { "clear" }
            ),
        );
    }

    // Affinity is checked only where capa set it. The claim is observed within declared, the
    // reading apply_checked confirms: a cpuset may narrow the mask, and a thread on fewer of its
    // declared cpus has left none of them.
    if stage.external || stage.opts.cpus.is_empty() {
        rep.add(
            "observed-cpus",
            Verdict::Unknown,
            format!(
                "stage {where_} pins no cpu; its thread may run on {}",
                cpu_list(&st.cpus)
            ),
        );
    } else {
        rep.add(
            "observed-cpus",
            if within(&st.cpus, &stage.opts.cpus) {
                Verdict::Ok
            } else {
                Verdict::Fail
            },
            format!(
                "stage {where_} declares cpus {} and its thread may run on {}",
                cpu_list(&stage.opts.cpus),
                cpu_list(&st.cpus)
            ),
        );
    }
    // It may have moved since it was observed; only above its own priority is it boosted.
    if stage.by_deadline() {
        st.priority = st.priority.max(want_priority);
    }
    verify_now(&mut rep, &Fs::new(""), tid, &st);
    if !window.is_zero() {
        verify_window(&mut rep, stage, tid, window);
    }
    rep
}

// A reset child keeps the stage's affinity. On a hard stage's cpu, or a nohz_full one, it is a
// second runnable task there; children_cpus is how it leaves.
fn shared_stage_cpus(
    rep: &mut Report,
    spec: &Spec,
    held: &BTreeMap<String, i32>,
    fair: &[(i32, ThreadState)],
) {
    let nohz = parse_cpu_list(
        &Fs::new("")
            .read("/sys/devices/system/cpu/nohz_full")
            .unwrap_or_default(),
    );
    let mut crowded = Vec::new();
    for s in &spec.stages {
        if !held.contains_key(&s.spelled()) || s.opts.cpus.is_empty() {
            continue;
        }
        if !s.children_cpus.is_empty() || s.opts.children != Children::Reset {
            continue;
        }
        if s.strict != Strictness::Hard && !overlap(&s.opts.cpus, &nohz) {
            continue;
        }
        for (tid, st) in fair {
            let holder = held.values().any(|h| h == tid);
            if !holder && !st.cpus.is_empty() && within(&st.cpus, &s.opts.cpus) {
                crowded.push(format!("tid {tid} on {}", s.spelled()));
            }
        }
    }
    if crowded.is_empty() {
        rep.add(
            "stage-cpu-shared",
            Verdict::Ok,
            "no reset child stays on a hard or nohz_full stage cpu",
        );
    } else {
        rep.add(
            "stage-cpu-shared",
            Verdict::Warn,
            format!(
                "SCHED_OTHER threads left on a hard or nohz_full stage's cpus: {}. They compete \
                 for the cpu and keep the tick on; give the stage children_cpus",
                list_some(&crowded, 3)
            ),
        );
    }
}

fn scan_threads(spec: &Spec, task_dir: &str, held: &BTreeMap<String, i32>) -> Report {
    let mut rep = Report::default();
    let entries = match std::fs::read_dir(task_dir) {
        Ok(e) => e,
        Err(e) => {
            rep.add(
                "observed-process",
                Verdict::Fail,
                format!(
                    "cannot read {task_dir}: {}. A process that is gone must not read as one with \
                     nothing undeclared",
                    sys::io_text(&e)
                ),
            );
            return rep;
        }
    };
    let mut found = 0;
    let mut fair = Vec::new();
    let mut uring = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(tid) = parse_number::<i32>(&name) else {
            continue;
        };
        // A thread that ended between the listing and the read is not a finding.
        let Ok(st) = observe(tid) else {
            continue;
        };
        let comm = trimmed(
            &Fs::new("")
                .read(&format!("{task_dir}/{name}/comm"))
                .unwrap_or_default(),
        );
        if comm.starts_with("iou-sqp-") || comm.starts_with("iou-wrk-") {
            uring.push(format!("{comm} (tid {tid}, cpus {})", cpu_list(&st.cpus)));
        }
        if st.policy != libc::SCHED_FIFO && st.policy != libc::SCHED_RR {
            fair.push((tid, st));
            continue;
        }
        if spec.stages.iter().any(|s| explains(s, &st, tid, held)) {
            continue;
        }
        found += 1;
        rep.add(
            "undeclared-rt-thread",
            Verdict::Warn,
            format!(
                "tid {tid} runs {} at priority {} on cpus {}, which no stage of the file explains",
                sched_name(st.policy),
                st.priority,
                cpu_list(&st.cpus)
            ),
        );
    }
    if found == 0 {
        rep.add(
            "undeclared-rt-thread",
            Verdict::Ok,
            "every RT thread holds a stage or is a child a stage lets inherit",
        );
    }
    if uring.is_empty() {
        rep.add("io-uring", Verdict::Ok, "no io_uring helper thread");
    } else {
        rep.add(
            "io-uring",
            Verdict::Warn,
            format!(
                "io_uring helper threads: {}. io-wq workers run SCHED_OTHER, and an SQPOLL thread \
                 without SQ_AFF inherits its creator's cpus, an isolated one included",
                list_some(&uring, 3)
            ),
        );
    }
    shared_stage_cpus(&mut rep, spec, held, &fair);
    rep
}

/// The RT threads of this process that the file does not explain.
pub fn verify_process_self(spec: &Spec) -> Report {
    scan_threads(spec, "/proc/self/task", &held_by())
}

/// The RT threads of process `pid` that the file does not explain, by the records.
pub fn verify_process(spec: &Spec, pid: i32) -> Result<Report> {
    if pid <= 0 {
        return Err(Error::invalid(
            "capa: verify_process needs a pid; 0 would not name a process",
        ));
    }
    if pid == sys::getpid() {
        return Ok(verify_process_self(spec));
    }
    let mut held = BTreeMap::new();
    let mut recorded = false;
    for proc in record::read_live() {
        if proc.pid == pid {
            recorded = true;
        }
        for e in proc.entries {
            if e.pid != pid {
                continue;
            }
            // The daemon's record, for a process that binds nothing itself.
            recorded = true;
            let key = Stage {
                node: e.node,
                group: e.group,
                name: e.name,
                ..Stage::default()
            };
            held.insert(key.spelled(), e.tid);
        }
    }
    let mut rep = scan_threads(spec, &format!("/proc/{pid}/task"), &held);
    if !recorded {
        rep.add(
            "record",
            Verdict::Unknown,
            format!(
                "process {pid} has no live record naming its threads, so which of them hold a \
                 stage is not known"
            ),
        );
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Options;

    #[test]
    fn a_thread_that_is_gone_fails_its_stage() {
        let rep = verify(&Stage::default(), i32::MAX, Duration::ZERO);
        assert_eq!(rep.findings.len(), 1);
        assert_eq!(rep.findings[0].id, "observed-thread");
        assert_eq!(rep.findings[0].verdict, Verdict::Fail);
    }

    #[test]
    fn a_stage_that_asks_nothing_is_unknown_on_policy_and_cpus() {
        let stage = Stage {
            node: "/n".to_owned(),
            opts: Options::default(),
            ..Stage::default()
        };
        let rep = verify(&stage, crate::rt::this_tid(), Duration::ZERO);
        for id in ["observed-policy", "observed-priority", "observed-cpus"] {
            assert_eq!(
                rep.find(id).map(|f| f.verdict),
                Some(Verdict::Unknown),
                "{id}"
            );
        }
    }

    #[test]
    fn verify_process_needs_a_pid() {
        assert!(verify_process(&Spec::default(), 0).is_err());
        let rep = verify_process(&Spec::default(), sys::getpid()).expect("this process reads");
        assert!(rep.find("io-uring").is_some());
    }
}
