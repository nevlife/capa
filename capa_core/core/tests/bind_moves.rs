//! A thread moving from one stage to the next while another thread takes the first. The move waits
//! for capad, which this test stands in for, so what the other thread does falls inside it.

use capa_core::bind::{apply_checked_stage, bindings, held_stages, scope_begin, scope_end};
use capa_core::rt::{apply_checked_to, this_tid};
use capa_core::verify::verify;
use capa_core::{Options, Policy, Stage, Strictness, Verdict};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(60);

fn limits() -> libc::rlimit {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `l` is a valid rlimit for the call to fill.
    let r = unsafe { libc::getrlimit(libc::RLIMIT_RTPRIO, &raw mut l) };
    assert_eq!(r, 0);
    l
}

/// The priority this process may give its threads: 10 is below every stage here.
fn allow(priority: libc::rlim_t) {
    let l = libc::rlimit {
        rlim_cur: priority,
        ..limits()
    };
    // SAFETY: `l` is a valid rlimit for the call.
    let r = unsafe { libc::setrlimit(libc::RLIMIT_RTPRIO, &raw const l) };
    assert_eq!(r, 0);
}

/// The limit is the process's, so one test runs at a time. `None` where `SCHED_FIFO` is not allowed.
fn serial() -> Option<MutexGuard<'static, ()>> {
    static LOCK: Mutex<()> = Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    if limits().rlim_max < 30 {
        eprintln!("skipped: capa-cap:rtprio no SCHED_FIFO here");
        return None;
    }
    // SAFETY: only this crate's threads run, and none reads the environment before this returns.
    unsafe { std::env::set_var("CAPA_EDF_DEVICE", "/nonexistent") };
    allow(30);
    Some(guard)
}

fn stage(name: &str, priority: i32, deadline_ms: i64) -> Stage {
    Stage {
        node: format!("/{name}"),
        name: name.to_owned(),
        opts: Options {
            policy: Policy::Fifo,
            priority,
            ..Options::default()
        },
        deadline_ms,
        deadline_step_ns: 1_000_000,
        ..Stage::default()
    }
}

/// The end of a scope may not raise the calling thread back.
fn refuse_a_raise() {
    let s = scope_begin(0);
    allow(10);
    scope_end(&s);
    allow(30);
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < end, "waited for {what}");
        sleep(Duration::from_millis(1));
    }
}

fn holder(name: &str) -> Option<i32> {
    let me = i32::try_from(std::process::id()).expect("a pid fits");
    bindings()
        .into_iter()
        .find(|b| b.name == name && b.pid == me)
        .map(|b| b.tid)
}

/// Runs the closures sent to it, so one thread's steps fall between another's.
struct Actor {
    tid: i32,
    run: Sender<Box<dyn FnOnce() -> bool + Send>>,
    done: Receiver<bool>,
}

impl Actor {
    fn new() -> Self {
        let (run, steps) = channel::<Box<dyn FnOnce() -> bool + Send>>();
        let (tell, done) = channel();
        let (tid_out, tid_in) = channel();
        thread::spawn(move || {
            tid_out.send(this_tid()).expect("the test waits");
            for step in steps {
                if tell.send(step()).is_err() {
                    return;
                }
            }
        });
        let tid = tid_in.recv().expect("the thread starts");
        Self { tid, run, done }
    }

    fn start(&self, step: impl FnOnce() -> bool + Send + 'static) {
        self.run.send(Box::new(step)).expect("the thread runs");
    }

    fn finish(&self) -> bool {
        self.done.recv_timeout(WAIT).expect("the step ends")
    }

    fn apply(&self, s: &Stage) -> bool {
        let s = s.clone();
        self.start(move || apply_checked_stage(&s).is_ok());
        self.finish()
    }

    /// Starts moving to `s`, which this process may not set, and returns while it waits for capad.
    fn ask_for(&self, s: &Stage) {
        allow(10);
        let to = s.clone();
        self.start(move || apply_checked_stage(&to).is_ok());
        wait_for("the request to capad", || {
            held_stages()
                .iter()
                .any(|h| h.ask && h.binding.tid == self.tid && h.binding.name == s.name)
        });
        allow(30);
    }
}

#[test]
fn a_thread_that_moves_on_leaves_the_next_ones_refused_raise() {
    let Some(_serial) = serial() else { return };
    let first = stage("moves_raise_first", 20, 40);
    let next = stage("moves_raise_next", 25, 0);
    let (a, b) = (Actor::new(), Actor::new());
    assert!(a.apply(&first));
    a.start(|| {
        refuse_a_raise();
        true
    });
    assert!(a.finish());
    a.ask_for(&next);

    let stick = |b: &Actor| {
        b.start(|| {
            refuse_a_raise();
            true
        });
        assert!(b.finish());
    };
    let early = b.apply(&first);
    if early {
        stick(&b);
    }
    apply_checked_to(a.tid, &next.opts, Strictness::Soft, 0).expect("capad's part");
    assert!(a.finish());
    if !early {
        assert!(b.apply(&first), "the thread that held it has moved on");
        stick(&b);
    }
    let rep = verify(&first, b.tid, Duration::ZERO);
    let raise = rep.find("deadline-raise").expect("a deadline stage");
    assert_eq!(raise.verdict, Verdict::Warn, "{rep}");
}

#[test]
fn a_refused_move_goes_back_only_to_a_stage_still_its_own() {
    let Some(_serial) = serial() else { return };
    let first = stage("moves_back_first", 20, 0);
    let next = stage("moves_back_next", 25, 0);
    let (a, b) = (Actor::new(), Actor::new());
    assert!(a.apply(&first));
    a.ask_for(&next);
    let taken = b.apply(&first);
    assert!(!a.finish(), "nobody set the stage");
    let want = if taken { b.tid } else { a.tid };
    assert_eq!(
        holder("moves_back_first"),
        Some(want),
        "taken by another: {taken}"
    );
    assert_eq!(holder("moves_back_next"), None);
}
