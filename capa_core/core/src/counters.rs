//! What `verify` reads about one thread now, and what its counters and its cpus' did over a window.

use crate::host::{
    Cpus, Fs, Task, cgroup_chain, cgroup_dir, contains, field, list_some, parse_cpu_list, task,
    trimmed, words,
};
use crate::record::parse_number;
use crate::types::{Report, Stage, ThreadState, Verdict};
use std::collections::BTreeMap;
use std::time::Duration;

const SCHED_OTHER: i32 = 0;
const SCHED_FIFO: i32 = 1;
const SCHED_RR: i32 = 2;

fn task_dir(pid: i32, tid: i32) -> String {
    format!("/proc/{pid}/task/{tid}")
}

fn pid_of(fs: &Fs, tid: i32) -> i32 {
    fs.read(&format!("/proc/{tid}/status"))
        .and_then(|s| field(&s, "Tgid"))
        .map_or(tid, |t| parse_number(&t).unwrap_or(tid))
}

/// `key  :  value` of a sched file.
fn sched_value(text: &str, key: &str) -> Option<u64> {
    for line in text.lines() {
        let (Some(rest), Some(colon)) = (line.strip_prefix(key), line.find(':')) else {
            continue;
        };
        let first = rest.find(|c| c != ' ').map(|i| i + key.len());
        if first != Some(colon) {
            continue;
        }
        return parse_number(&trimmed(&line[colon + 1..]));
    }
    None
}

/// `key value` of a flat keyed file, 0 when missing.
fn flat_value(text: &str, key: &str) -> u64 {
    for line in text.lines() {
        let w = words(line);
        if w.len() == 2 && w[0] == key {
            return parse_number(&w[1]).unwrap_or(0);
        }
    }
    0
}

/// Bit `signal` of a signal mask in hex; false when there is none or it is not hex.
fn bit(hex: Option<&str>, signal: u32) -> bool {
    hex.and_then(|h| u64::from_str_radix(h.trim(), 16).ok())
        .is_some_and(|v| (v >> (signal - 1)) & 1 != 0)
}

#[derive(Default)]
struct Row {
    desc: String,
    per_cpu: BTreeMap<u32, u64>,
}

/// /proc/interrupts and /proc/softirqs: a `CPUn` header, then one row per source.
fn per_cpu_table(fs: &Fs, path: &str) -> BTreeMap<String, Row> {
    let text = fs.read(path).unwrap_or_default();
    let mut lines = text.lines();
    let cols: Vec<u32> = lines.next().map_or_else(Vec::new, |head| {
        words(head)
            .iter()
            .filter_map(|w| w.strip_prefix("CPU"))
            .map(|n| parse_number(n).unwrap_or(0))
            .collect()
    });
    let mut out = BTreeMap::new();
    for line in lines {
        let Some(colon) = line.find(':') else {
            continue;
        };
        let w = words(&line[colon + 1..]);
        if w.len() < cols.len() {
            continue;
        }
        let row = Row {
            per_cpu: cols
                .iter()
                .zip(&w)
                .map(|(&c, v)| (c, parse_number(v).unwrap_or(0)))
                .collect(),
            desc: w[cols.len()..].join(" "),
        };
        out.insert(trimmed(&line[..colon]), row);
    }
    out
}

struct Snapshot {
    task: Option<Task>,
    sched: Option<String>,
    interrupts: BTreeMap<String, Row>,
    softirqs: BTreeMap<String, Row>,
    cgroup: BTreeMap<String, u64>,
}

fn snap(fs: &Fs, pid: i32, tid: i32, cgroups: &[String]) -> Snapshot {
    let mut cgroup = BTreeMap::new();
    for d in cgroups {
        let cpu = fs.read(&format!("{d}/cpu.stat")).unwrap_or_default();
        let mem = fs.read(&format!("{d}/memory.events")).unwrap_or_default();
        for k in ["nr_throttled", "throttled_usec"] {
            cgroup.insert(format!("{d} {k}"), flat_value(&cpu, k));
        }
        cgroup.insert(format!("{d} memory.events high"), flat_value(&mem, "high"));
    }
    Snapshot {
        task: task(fs, pid, tid),
        sched: fs.read(&format!("{}/sched", task_dir(pid, tid))),
        interrupts: per_cpu_table(fs, "/proc/interrupts"),
        softirqs: per_cpu_table(fs, "/proc/softirqs"),
        cgroup,
    }
}

fn delta(before: &Row, after: &Row, cpu: u32) -> u64 {
    match (before.per_cpu.get(&cpu), after.per_cpu.get(&cpu)) {
        (Some(b), Some(a)) => a.wrapping_sub(*b),
        _ => 0,
    }
}

fn interrupt_remedy(name: &str, desc: &str) -> String {
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        return format!("steer it away with /proc/irq/{name}/smp_affinity_list");
    }
    let remedy = if name == "RES" || desc.contains("Rescheduling") {
        "another task wakes or is balanced onto this cpu: isolcpus, or move it"
    } else if name == "CAL" || desc.contains("Function call") {
        "another cpu runs a function here: keep that work off the stage cpus"
    } else if name == "TLB" || desc.contains("TLB") {
        "a thread of this process maps or unmaps memory: keep mappings fixed while running"
    } else if name == "IWI" || desc.contains("IRQ work") {
        "irq_work (perf, printk, RCU): find the sender with trace-cmd -e ipi"
    } else if desc.contains("broadcast") {
        "an idle state stops the local timer: cap C-states"
    } else {
        "find the sender with trace-cmd -e irq -e ipi"
    };
    remedy.to_owned()
}

fn softirq_remedy(name: &str) -> Option<&'static str> {
    Some(match name {
        "HI" | "IRQ_POLL" | "TASKLET" => "device IRQ affinity",
        "TIMER" => "nohz_full",
        "NET_TX" => "NIC IRQ affinity",
        "NET_RX" => "NIC IRQ affinity, or a threaded NAPI stage",
        "BLOCK" => "block device IRQ affinity",
        "SCHED" => "isolcpus=domain",
        "HRTIMER" => "nohz_full, and no timers armed from this cpu",
        "RCU" => "rcu_nocbs",
        _ => return None,
    })
}

fn tick(name: &str, desc: &str) -> bool {
    name == "LOC" || desc.contains("arch_timer")
}

fn judge_interrupts(
    rep: &mut Report,
    fs: &Fs,
    a: &Snapshot,
    b: &Snapshot,
    cpus: &[u32],
    seconds: f64,
) {
    if a.interrupts.is_empty() {
        rep.add(
            "cpu-interrupts",
            Verdict::Unknown,
            "cannot read /proc/interrupts",
        );
        return;
    }
    let nohz = parse_cpu_list(
        &fs.read("/sys/devices/system/cpu/nohz_full")
            .unwrap_or_default(),
    );
    let mut noise = Vec::new();
    let mut ticks = Vec::new();
    for (name, before) in &a.interrupts {
        let Some(after) = b.interrupts.get(name) else {
            continue;
        };
        for &c in cpus {
            let d = delta(before, after, c);
            if d == 0 {
                continue;
            }
            let what = format!("cpu{c} {name} {d}");
            if tick(name, &before.desc) {
                // Counts within a window are far below 2^52.
                #[allow(clippy::cast_precision_loss)]
                let rate = d as f64 / seconds;
                if contains(&nohz, c) && rate > 10.0 {
                    noise.push(format!(
                        "{what} (the tick still runs on a nohz_full cpu: more than one task, or a \
                         timer, keeps it)"
                    ));
                } else {
                    ticks.push(what);
                }
                continue;
            }
            noise.push(format!(
                "{what} ({}; {})",
                before.desc,
                interrupt_remedy(name, &before.desc)
            ));
        }
    }
    if noise.is_empty() {
        rep.add(
            "cpu-interrupts",
            Verdict::Ok,
            if ticks.is_empty() {
                "no interrupt on the stage cpus".to_owned()
            } else {
                format!("only the tick: {}", list_some(&ticks, 4))
            },
        );
    } else {
        rep.add(
            "cpu-interrupts",
            Verdict::Warn,
            format!("interrupts on the stage cpus: {}", list_some(&noise, 5)),
        );
    }
}

fn judge_softirqs(rep: &mut Report, a: &Snapshot, b: &Snapshot, cpus: &[u32]) {
    if a.softirqs.is_empty() {
        rep.add(
            "cpu-softirqs",
            Verdict::Unknown,
            "cannot read /proc/softirqs",
        );
        return;
    }
    let mut fired = Vec::new();
    for (name, before) in &a.softirqs {
        let Some(after) = b.softirqs.get(name) else {
            continue;
        };
        for &c in cpus {
            let d = delta(before, after, c);
            if d == 0 {
                continue;
            }
            fired.push(format!(
                "cpu{c} {name} {d}{}",
                softirq_remedy(name).map_or(String::new(), |r| format!(" ({r})"))
            ));
        }
    }
    if fired.is_empty() {
        rep.add("cpu-softirqs", Verdict::Ok, "no softirq on the stage cpus");
    } else {
        rep.add(
            "cpu-softirqs",
            Verdict::Warn,
            format!("softirqs on the stage cpus: {}", list_some(&fired, 6)),
        );
    }
}

fn judge_thread(rep: &mut Report, stage: &Stage, a: &Snapshot, b: &Snapshot) {
    let rt = stage.opts.policy.is_rt();
    if let (Some(ta), Some(tb)) = (&a.task, &b.task) {
        let minor = tb.minflt.wrapping_sub(ta.minflt);
        let major = tb.majflt.wrapping_sub(ta.majflt);
        let faulted = rt && minor.wrapping_add(major) > 0;
        rep.add(
            "thread-faults",
            if faulted { Verdict::Warn } else { Verdict::Ok },
            format!(
                "{minor} minor and {major} major fault(s){}",
                if faulted {
                    ": the working set is not locked and pre-faulted"
                } else {
                    ""
                }
            ),
        );
    } else {
        rep.add(
            "thread-faults",
            Verdict::Unknown,
            "cannot read the thread's stat",
        );
    }
    let value = |s: &Snapshot, key: &str| s.sched.as_deref().and_then(|t| sched_value(t, key));
    let (Some(m0), Some(m1), Some(p0), Some(p1)) = (
        value(a, "se.nr_migrations"),
        value(b, "se.nr_migrations"),
        value(a, "nr_involuntary_switches"),
        value(b, "nr_involuntary_switches"),
    ) else {
        rep.add(
            "thread-migrations",
            Verdict::Unknown,
            "cannot read the thread's sched file",
        );
        rep.add(
            "thread-preemptions",
            Verdict::Unknown,
            "cannot read the thread's sched file",
        );
        return;
    };
    let pinned = stage.opts.cpus.len() == 1;
    let moved = m1.wrapping_sub(m0);
    let preempted = p1.wrapping_sub(p0);
    rep.add(
        "thread-migrations",
        if pinned && moved > 0 {
            Verdict::Warn
        } else {
            Verdict::Ok
        },
        format!(
            "{moved} migration(s){}",
            if pinned && moved > 0 {
                ": a thread pinned to one cpu moved, so its affinity changed"
            } else {
                ""
            }
        ),
    );
    rep.add(
        "thread-preemptions",
        if rt && preempted > 0 {
            Verdict::Warn
        } else {
            Verdict::Ok
        },
        format!(
            "{preempted} involuntary switch(es){}",
            if rt && preempted > 0 {
                ": something above it took its cpu; only a declared release stage on that cpu \
                 should"
            } else {
                ""
            }
        ),
    );
}

fn judge_cgroup(rep: &mut Report, a: &Snapshot, b: &Snapshot) {
    if a.cgroup.is_empty() {
        rep.add(
            "cgroup-throttle",
            Verdict::Unknown,
            "no cgroup v2 directory for the thread",
        );
        return;
    }
    let grew: Vec<String> = a
        .cgroup
        .iter()
        .filter_map(|(k, v)| {
            let after = *b.cgroup.get(k)?;
            (after > *v).then(|| format!("{k} +{}", after - v))
        })
        .collect();
    if grew.is_empty() {
        rep.add("cgroup-throttle", Verdict::Ok, "no cgroup throttling");
    } else {
        rep.add(
            "cgroup-throttle",
            Verdict::Warn,
            format!("the thread's cgroup throttled it: {}", list_some(&grew, 4)),
        );
    }
}

// A process-directed signal goes to the thread the kernel suggests if that thread wants it, and
// only otherwise to another: complete_signal() and wants_signal() in kernel/signal.c. kill() and
// a terminal suggest the first thread (pid == tid). SIGCHLD suggests the child's parent, which is
// the thread that forked it (copy_process sets real_parent = current).
fn judge_signals(rep: &mut Report, fs: &Fs, pid: i32, tid: i32, rt: bool) {
    let status = fs.read(&format!("{}/status", task_dir(pid, tid)));
    if !rt {
        rep.add(
            "signals",
            Verdict::Unknown,
            "not an RT thread, so its signals are not judged",
        );
        return;
    }
    let Some(status) = status else {
        rep.add(
            "signals",
            Verdict::Unknown,
            format!("cannot read {}/status", task_dir(pid, tid)),
        );
        return;
    };
    let leader = if tid == pid {
        Some(status.clone())
    } else {
        fs.read(&format!("{}/status", task_dir(pid, pid)))
    };
    let Some(leader) = leader else {
        rep.add(
            "signals",
            Verdict::Unknown,
            format!("cannot read {}/status", task_dir(pid, pid)),
        );
        return;
    };
    let blocked = field(&status, "SigBlk");
    let caught = field(&status, "SigCgt");
    let leader_blocked = field(&leader, "SigBlk");
    let state = field(&leader, "State").unwrap_or_default();
    let leader_exited = state.starts_with('Z') || state.starts_with('X');
    let first = format!("the first thread (tid {pid})");
    let mut warn = Vec::new();
    let mut info = Vec::new();
    for (sig, name) in [(2, "SIGINT"), (15, "SIGTERM")] {
        if !bit(caught.as_deref(), sig) || bit(blocked.as_deref(), sig) {
            continue;
        }
        if tid == pid {
            warn.push(format!(
                "{name} (this is the first thread, which takes it first)"
            ));
        } else if leader_exited {
            warn.push(format!(
                "{name} ({first} has exited, so any thread takes it)"
            ));
        } else if bit(leader_blocked.as_deref(), sig) {
            warn.push(format!(
                "{name} ({first} blocks it, so another thread takes it)"
            ));
        } else {
            info.push(name.to_owned());
        }
    }
    if bit(caught.as_deref(), 17) && !bit(blocked.as_deref(), 17) {
        warn.push(
            "SIGCHLD (it goes to the thread that forked the child, and to any thread while that \
             one blocks it, as system() does)"
                .to_owned(),
        );
    }
    if !warn.is_empty() {
        rep.add(
            "signals",
            Verdict::Warn,
            format!(
                "{}: caught by the process and not blocked here, so the handler may run on this \
                 RT thread; block them in RT threads and take them on one SCHED_OTHER thread",
                list_some(&warn, 3)
            ),
        );
    } else if !info.is_empty() {
        rep.add(
            "signals",
            Verdict::Info,
            format!(
                "{} are caught by the process and not blocked here, but {first} takes a process \
                 signal first. This thread takes one only while that thread blocks it, is exiting \
                 or stopped, or sleeps with a signal already pending",
                list_some(&info, 2)
            ),
        );
    } else {
        rep.add(
            "signals",
            Verdict::Ok,
            "no process signal handler can run on it",
        );
    }
}

/// The findings `verify` reads from /proc about thread `tid` in state `st`.
pub fn verify_now(rep: &mut Report, fs: &Fs, tid: i32, st: &ThreadState) {
    let pid = pid_of(fs, tid);
    let rt = st.policy == SCHED_FIFO || st.policy == SCHED_RR;
    match task(fs, pid, tid) {
        None => rep.add(
            "pi-boosted",
            Verdict::Unknown,
            format!("cannot read {}/stat", task_dir(pid, tid)),
        ),
        Some(t) => {
            let expected = if rt {
                -1 - st.priority
            } else if st.policy == SCHED_OTHER {
                0
            } else {
                t.prio
            };
            if t.prio < expected {
                rep.add(
                    "pi-boosted",
                    Verdict::Warn,
                    format!(
                        "runs boosted (stat priority {}, static {}): a higher thread waits on a \
                         PI lock it holds. Drift is judged on the static value",
                        t.prio, st.priority
                    ),
                );
            } else {
                rep.add("pi-boosted", Verdict::Ok, "not boosted");
            }
        }
    }
    judge_signals(rep, fs, pid, tid, rt);
    match fs.read(&format!("/proc/{tid}/timerslack_ns")) {
        None => rep.add(
            "timerslack",
            Verdict::Unknown,
            format!("cannot read /proc/{tid}/timerslack_ns"),
        ),
        Some(slack) => rep.add(
            "timerslack",
            Verdict::Ok,
            format!(
                "timerslack_ns {}{}",
                trimmed(&slack),
                if rt {
                    " (RT threads sleep without slack)"
                } else {
                    "; a SCHED_OTHER timeout ends up to this late"
                }
            ),
        ),
    }
}

/// The thread's and its cpus' counters read twice, `window` apart, and the difference judged.
pub fn verify_window(rep: &mut Report, stage: &Stage, tid: i32, window: Duration) {
    let fs = Fs::new("");
    let pid = pid_of(&fs, tid);
    let cgroups = cgroup_chain(&cgroup_dir(&fs, tid));
    let a = snap(&fs, pid, tid, &cgroups);
    std::thread::sleep(window);
    let b = snap(&fs, pid, tid, &cgroups);
    let cpus: Cpus = if stage.opts.cpus.is_empty() {
        b.task.as_ref().map(|t| t.cpus.clone()).unwrap_or_default()
    } else {
        stage.opts.cpus.clone()
    };
    judge_thread(rep, stage, &a, &b);
    judge_interrupts(rep, &fs, &a, &b, &cpus, window.as_secs_f64());
    judge_softirqs(rep, &a, &b, &cpus);
    judge_cgroup(rep, &a, &b);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sched_value_needs_its_key_then_spaces_then_a_colon() {
        let text =
            "se.nr_migrations   :   12\nnr_involuntary_switches : 3\nse.nr_migrations_x : 9\n";
        assert_eq!(sched_value(text, "se.nr_migrations"), Some(12));
        assert_eq!(sched_value(text, "nr_involuntary_switches"), Some(3));
        assert_eq!(sched_value("x : 1", "y"), None);
    }

    #[test]
    fn a_signal_bit_counts_from_one() {
        assert!(bit(Some("0000000000000002"), 2));
        assert!(!bit(Some("0000000000000002"), 1));
        assert!(bit(Some("10000"), 17));
        assert!(!bit(None, 2));
    }

    #[test]
    fn this_thread_is_verified_now() {
        let tid = i32::try_from(std::process::id()).expect("a pid fits");
        let mut rep = Report::default();
        verify_now(&mut rep, &Fs::new(""), tid, &ThreadState::default());
        assert_eq!(rep.find("pi-boosted").map(|f| f.verdict), Some(Verdict::Ok));
        assert_eq!(
            rep.find("signals").map(|f| f.verdict),
            Some(Verdict::Unknown)
        );
        // Readable or not depends on the host's ptrace policy; either way it is reported.
        assert!(rep.find("timerslack").is_some());
    }
}
