//! Applying options to a thread, reading a thread back, and the judged apply.

use crate::host::Fs;
use crate::preflight::{blocking_layers, preflight_into};
use crate::sys;
use crate::types::{Children, MAX_CPUS, Options, Policy, Report, Strictness, ThreadState};
use crate::{Error, Result};

const SCHED_RESET_ON_FORK: i32 = 0x4000_0000;

/// The errno text goes in the message: a log gets this string and no code.
fn refused(code: i32, why: &str) -> Error {
    Error::system(code, format!("{why}: {}", sys::strerror(code)))
}

fn last_errno() -> i32 {
    sys::errno_of(&std::io::Error::last_os_error())
}

fn native_policy(p: Policy) -> i32 {
    match p {
        Policy::Other => libc::SCHED_OTHER,
        Policy::Fifo => libc::SCHED_FIFO,
        Policy::RoundRobin => libc::SCHED_RR,
        Policy::Inherit => -1,
    }
}

fn refusal(tid: i32, err: i32) -> String {
    let layers = if err == libc::EPERM {
        blocking_layers(&Fs::new(""))
    } else {
        String::new()
    };
    format!(
        "{}{}",
        if tid != 0 && err == libc::EPERM {
            "; setting a thread of another user needs CAP_SYS_NICE"
        } else {
            "; capa::preflight() explains this host"
        },
        if layers.is_empty() {
            String::new()
        } else {
            format!("; in the way: {layers}")
        }
    )
}

fn empty_set() -> libc::cpu_set_t {
    // SAFETY: cpu_set_t is a bit array, for which all zeroes is the empty set.
    unsafe { std::mem::zeroed() }
}

fn get_affinity(tid: i32, set: &mut libc::cpu_set_t) -> bool {
    // SAFETY: `set` is a writable cpu_set_t of the size passed.
    unsafe { libc::sched_getaffinity(tid, size_of::<libc::cpu_set_t>(), set) == 0 }
}

fn set_affinity(tid: i32, set: &libc::cpu_set_t) -> bool {
    // SAFETY: `set` is a cpu_set_t of the size passed.
    unsafe { libc::sched_setaffinity(tid, size_of::<libc::cpu_set_t>(), set) == 0 }
}

fn cpus_of(set: &libc::cpu_set_t) -> Vec<u32> {
    // SAFETY: CPU_ISSET reads bit `c` of the set, and `c` is below its size in bits.
    (0..MAX_CPUS)
        .filter(|&c| unsafe { libc::CPU_ISSET(c as usize, set) })
        .collect()
}

fn get_scheduler(tid: i32) -> i32 {
    // SAFETY: sched_getscheduler takes a tid and touches no memory.
    unsafe { libc::sched_getscheduler(tid) }
}

fn get_priority(tid: i32) -> Option<i32> {
    let mut param = libc::sched_param { sched_priority: 0 };
    // SAFETY: `param` is a writable sched_param.
    (unsafe { libc::sched_getparam(tid, &raw mut param) } == 0).then_some(param.sched_priority)
}

/// The syscalls alone, all-or-nothing: a refused part rolls back and returns a System error. On
/// thread `tid` (0: the caller). No preflight and no read-back.
pub fn apply_to(tid: i32, opts: &Options) -> Result<()> {
    opts.validate()?;
    let want_policy = opts.policy != Policy::Inherit;
    let want_cpus = !opts.cpus.is_empty();
    if !want_policy && !want_cpus {
        return Ok(());
    }
    let mut old_set = empty_set();
    if want_cpus {
        if !get_affinity(tid, &mut old_set) {
            return Err(refused(last_errno(), "capa: sched_getaffinity"));
        }
        let mut set = empty_set();
        for &c in &opts.cpus {
            // SAFETY: validate() kept `c` below the set's size in bits.
            unsafe { libc::CPU_SET(c as usize, &mut set) };
        }
        if !set_affinity(tid, &set) {
            let e = last_errno();
            return Err(refused(
                e,
                &format!(
                    "capa: sched_setaffinity refused the requested cpus{}",
                    refusal(tid, e)
                ),
            ));
        }
    }
    if want_policy {
        let param = libc::sched_param {
            sched_priority: opts.priority,
        };
        let reset = if opts.policy.is_rt() && opts.children == Children::Reset {
            SCHED_RESET_ON_FORK
        } else {
            0
        };
        let flag_set = get_scheduler(tid) & SCHED_RESET_ON_FORK != 0;
        // SAFETY: `param` is a valid sched_param for the call.
        let r = unsafe {
            libc::sched_setscheduler(tid, native_policy(opts.policy) | reset, &raw const param)
        };
        if r != 0 {
            let e = last_errno();
            if want_cpus {
                // Best effort: the error below is the one to report.
                let _ = set_affinity(tid, &old_set);
            }
            let why = if e == libc::EPERM && flag_set && reset == 0 {
                "; this thread was set with children=reset before, and only CAP_SYS_NICE can \
                 clear that"
                    .to_owned()
            } else {
                refusal(tid, e)
            };
            return Err(refused(
                e,
                &format!(
                    "capa: sched_setscheduler({}, {}) refused{why}",
                    opts.policy.name(),
                    opts.priority
                ),
            ));
        }
    }
    Ok(())
}

/// The calling thread as the kernel reports it.
pub fn current() -> ThreadState {
    let raw = get_scheduler(0);
    let mut set = empty_set();
    ThreadState {
        policy: raw & !SCHED_RESET_ON_FORK,
        reset_on_fork: raw & SCHED_RESET_ON_FORK != 0,
        priority: get_priority(0).unwrap_or(0),
        cpus: if get_affinity(0, &mut set) {
            cpus_of(&set)
        } else {
            Vec::new()
        },
    }
}

/// The kernel tid of the calling thread.
pub fn this_tid() -> i32 {
    // SAFETY: gettid has no preconditions and cannot fail.
    unsafe { libc::gettid() }
}

/// A System error when the thread cannot be read, an exited one included.
pub fn observe(tid: i32) -> Result<ThreadState> {
    // Not a convenience for self: sched_getscheduler reads the caller when handed 0, so an
    // uninitialized tid would answer about the wrong thread and look like a successful check.
    if tid <= 0 {
        return Err(Error::invalid(
            "capa: observe needs a thread id; 0 would read the calling thread instead",
        ));
    }
    let who = format!("capa: observe({tid})");
    let raw = get_scheduler(tid);
    if raw < 0 {
        return Err(refused(last_errno(), &who));
    }
    let priority =
        get_priority(tid).ok_or_else(|| refused(last_errno(), &format!("{who} sched_getparam")))?;
    let mut set = empty_set();
    if !get_affinity(tid, &mut set) {
        return Err(refused(last_errno(), &format!("{who} sched_getaffinity")));
    }
    Ok(ThreadState {
        policy: raw & !SCHED_RESET_ON_FORK,
        reset_on_fork: raw & SCHED_RESET_ON_FORK != 0,
        priority,
        cpus: cpus_of(&set),
    })
}

/// The host's report on thread `tid` (0: the caller) asking for `opts`, every path read under
/// `root`. `control_priority` 0 reports `priority-order` Unknown.
pub fn preflight_at(
    root: &str,
    tid: i32,
    opts: &Options,
    control_priority: i32,
    strict: Strictness,
) -> Result<Report> {
    opts.validate()?;
    let mut rep = Report::default();
    preflight_into(
        &mut rep,
        &Fs::new(root),
        tid,
        opts,
        control_priority,
        strict,
    );
    Ok(rep)
}

/// Why `got` is not what `opts` asks for, or "" when it is.
pub fn mismatch(opts: &Options, got: &ThreadState) -> String {
    if opts.policy != Policy::Inherit {
        if got.policy != native_policy(opts.policy) || got.priority != opts.priority {
            return format!(
                "capa: apply_checked read back policy {}/priority {} after asking for {}/{}; the \
                 thread is not running as declared",
                got.policy,
                got.priority,
                opts.policy.name(),
                opts.priority
            );
        }
        let want_reset = opts.policy.is_rt() && opts.children == Children::Reset;
        if got.reset_on_fork != want_reset {
            return format!(
                "capa: apply_checked read back SCHED_RESET_ON_FORK {} after asking for \
                 children={}",
                if got.reset_on_fork { "set" } else { "clear" },
                if opts.children == Children::Reset {
                    "reset"
                } else {
                    "inherit"
                }
            );
        }
    }
    if !opts.cpus.is_empty() {
        if let Some(c) = got.cpus.iter().find(|c| !opts.cpus.contains(c)) {
            return format!(
                "capa: apply_checked read back cpu {c}, which was not among the requested cpus; \
                 the affinity did not take"
            );
        }
        if got.cpus.is_empty() {
            return "capa: apply_checked read back an empty cpu affinity".to_owned();
        }
    }
    String::new()
}

/// A blocking verdict fails before the thread is touched. The result is read back, since an
/// accepted request can still land elsewhere; a mismatch fails with the thread already changed.
pub fn apply_checked_to(
    tid: i32,
    opts: &Options,
    strict: Strictness,
    control_priority: i32,
) -> Result<Report> {
    opts.validate()?;
    // Options that ask for nothing get nothing, including no judgement.
    if opts.policy == Policy::Inherit && opts.cpus.is_empty() {
        return Ok(Report::default());
    }
    let rep = preflight_at("", tid, opts, control_priority, strict)?;
    let hard = strict == Strictness::Hard;
    if !rep.ok() || (hard && rep.has_warn()) {
        return Err(Error::failed(format!(
            "capa: preflight refused this {}-RT request; nothing was applied\n{rep}",
            if hard { "hard" } else { "soft" }
        )));
    }
    apply_to(tid, opts)?;
    // Confirm by reading back rather than by trusting the syscall's return: nothing stops another
    // thread from re-scheduling this one between the two calls. The affinity claim is observed
    // within requested: a cpuset narrows the mask to the cpus it allows.
    let got = if tid == 0 { current() } else { observe(tid)? };
    let off = mismatch(opts, &got);
    if !off.is_empty() {
        return Err(Error::failed(off));
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_that_ask_nothing_apply_nothing() {
        assert_eq!(
            apply_checked_to(0, &Options::default(), Strictness::Hard, 0),
            Ok(Report::default())
        );
    }

    #[test]
    fn an_invalid_request_is_refused_before_the_kernel_is_asked() {
        let opts = Options {
            policy: Policy::Fifo,
            priority: 0,
            ..Options::default()
        };
        let e = apply_to(0, &opts).expect_err("priority 0 with fifo is refused");
        assert_eq!(e.what, "capa: SCHED_FIFO needs priority 1..99, got 0");
    }

    #[test]
    fn the_calling_thread_reads_back_as_itself() {
        let tid = this_tid();
        let got = observe(tid).expect("this thread reads");
        assert_eq!(got, current());
        assert!(observe(0).is_err());
        assert_eq!(mismatch(&Options::default(), &got), "");
    }

    #[test]
    fn a_pinned_thread_reads_back_inside_its_cpus() {
        let tid = this_tid();
        let before = current();
        let first = before.cpus[0];
        let opts = Options {
            cpus: vec![first],
            ..Options::default()
        };
        let r = std::thread::spawn(move || {
            apply_to(0, &opts).map(|()| (current(), mismatch(&opts, &current())))
        })
        .join()
        .expect("the thread ends");
        let (st, off) = r.expect("pinning to a cpu of ours is allowed");
        assert_eq!(st.cpus, vec![first]);
        assert_eq!(off, "");
        assert_eq!(observe(tid).map(|s| s.cpus), Ok(before.cpus));
    }
}
