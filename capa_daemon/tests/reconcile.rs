// The daemon against real threads. The targets are threads of this test process, named the way a
// library names its threads and matched by that name. Affinity needs no privilege, so these hold
// on any host; the SCHED_FIFO case runs where RLIMIT_RTPRIO allows it.
//
// The tests share this process's one record and run one at a time (serial()).

use std::env;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use capad::capa::{self, Match};
use capad::procevents::{Event, ProcEvents};
use capad::reconcile::{Reconciler, Roots, find_threads};
use capad::records::{self, RecordEvents, Woke};
use capad::signals::Signals;

fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cpus() -> Vec<u32> {
    capa::observe(capa::this_tid()).unwrap().cpus
}

fn self_comm() -> String {
    fs::read_to_string("/proc/self/comm")
        .unwrap()
        .trim_end()
        .to_owned()
}

struct SpecFile {
    path: String,
}

impl SpecFile {
    fn new(body: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("capad_test_{}_{n}.yaml", std::process::id()));
        fs::write(&path, body).unwrap();
        Self {
            path: path.to_str().unwrap().to_owned(),
        }
    }
}

impl Drop for SpecFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn match_spec(thread: &str, cpu: u32) -> String {
    format!(
        "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n        - name: tgt\n          \
         match: {{process: {}, thread: {thread}}}\n          cpus: [{cpu}]\n",
        self_comm()
    )
}

/// A parked thread of this process under `name`.
struct Target {
    tid: i32,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Target {
    fn new(name: &str) -> Self {
        Self::with(name, || {})
    }

    /// The same, running `setup` on itself before it reports.
    fn with(name: &str, setup: fn()) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let flag = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                setup();
                tx.send(capa::this_tid()).unwrap();
                while !flag.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(1));
                }
            })
            .unwrap();
        Self {
            tid: rx.recv().unwrap(),
            stop,
            handle: Some(handle),
        }
    }

    fn rename(&self, name: &str) {
        fs::write(format!("/proc/self/task/{}/comm", self.tid), name).unwrap();
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            h.join().unwrap();
        }
    }
}

fn contains(lines: &[String], needle: &str) -> bool {
    lines.iter().any(|l| l.contains(needle))
}

#[test]
fn sets_the_one_thread_a_stage_matches() {
    let _serial = serial();
    let all = cpus();
    let target = Target::new("capad_t_one");
    let f = SpecFile::new(&match_spec("capad_t_one", *all.last().unwrap()));
    let mut rec = Reconciler::load(&f.path).unwrap();

    let lines = rec.pass();
    assert!(contains(&lines, "tgt: set on pid"), "{lines:?}");
    assert_eq!(
        capa::observe(target.tid).unwrap().cpus,
        [*all.last().unwrap()]
    );
    assert!(
        capa::bindings()
            .iter()
            .any(|b| b.name == "tgt" && b.tid == target.tid),
        "capa status would not see the stage the daemon set: {lines:?}"
    );
    rec.restore();
}

#[test]
fn refuses_to_guess_between_two_threads() {
    let _serial = serial();
    let all = cpus();
    let a = Target::new("capad_t_twin");
    let _b = Target::new("capad_t_twin");
    let before = capa::observe(a.tid).unwrap().cpus;
    let f = SpecFile::new(&match_spec("capad_t_twin", *all.last().unwrap()));
    let mut rec = Reconciler::load(&f.path).unwrap();

    let lines = rec.pass();
    assert!(contains(&lines, "matches 2 threads"), "{lines:?}");
    assert_eq!(
        capa::observe(a.tid).unwrap().cpus,
        before,
        "one of two was set anyway"
    );
}

#[test]
fn puts_a_drifted_thread_back_and_restores_on_stop() {
    let _serial = serial();
    let all = cpus();
    if all.len() < 2 {
        eprintln!("skipped: capa-cap:two-cpus needs a cpu to drift to");
        return;
    }
    let last = *all.last().unwrap();
    let target = Target::new("capad_t_drift");
    let original = capa::observe(target.tid).unwrap().cpus;
    let f = SpecFile::new(&match_spec("capad_t_drift", last));
    let mut rec = Reconciler::load(&f.path).unwrap();
    rec.pass();

    capa::move_to(target.tid, &[all[0]]).unwrap(); // somebody else moves it
    rec.pass();
    assert_eq!(
        capa::observe(target.tid).unwrap().cpus,
        [last],
        "the daemon owns a matched stage and must put it back"
    );

    let lines = rec.restore();
    assert!(contains(&lines, "put back"), "{lines:?}");
    assert_eq!(capa::observe(target.tid).unwrap().cpus, original);
}

#[test]
fn a_reload_keeps_what_still_matches_and_puts_back_the_rest() {
    let _serial = serial();
    let last = *cpus().last().unwrap();
    let _kept = Target::new("capad_t_keep");
    let dropped = Target::new("capad_t_drop");
    let original = capa::observe(dropped.tid).unwrap().cpus;
    let comm = self_comm();
    let stage = |name: &str| {
        format!(
            "        - {{name: {name}, match: {{process: {comm}, thread: capad_t_{name}}}, \
             cpus: [{last}]}}\n"
        )
    };
    let head = "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n";
    let first = SpecFile::new(&format!("{head}{}{}", stage("keep"), stage("drop")));
    let mut older = Reconciler::load(&first.path).unwrap();
    older.pass();

    let second = SpecFile::new(&format!("{head}{}", stage("keep")));
    let mut newer = Reconciler::load(&second.path).unwrap();
    let lines = newer.adopt(&mut older);
    assert!(contains(&lines, "drop: put back"), "{lines:?}");
    assert!(
        !contains(&lines, "keep:"),
        "a stage still in the file was dropped in between"
    );
    assert_eq!(capa::observe(dropped.tid).unwrap().cpus, original);
    newer.restore();
}

#[test]
fn a_preflight_refusal_sets_nothing() {
    let _serial = serial();
    let target = Target::new("capad_t_deny");
    let f = SpecFile::new(&format!(
        "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n        - name: tgt\n          \
         match: {{process: {}, thread: capad_t_deny}}\n          policy: fifo\n          \
         priority: 99\n",
        self_comm()
    ));
    if capa::refusal(&capa::load(&f.path).unwrap(), 0, target.tid).is_empty() {
        eprintln!("skipped: capa-cap:rtprio this host grants priority 99");
        return;
    }
    let mut rec = Reconciler::load(&f.path).unwrap();
    let lines = rec.pass();
    assert!(contains(&lines, "refused by preflight"), "{lines:?}");
    assert_ne!(capa::observe(target.tid).unwrap().policy, libc::SCHED_FIFO);
}

// A matched stage is the daemon's only while it names exactly one thread. When the match goes
// ambiguous or moves to another thread, the thread set before goes back first.
#[test]
fn a_matched_thread_goes_back_when_the_match_is_lost() {
    let _serial = serial();
    let last = *cpus().last().unwrap();
    let a = Target::new("capad_t_lose");
    let original = capa::observe(a.tid).unwrap().cpus;
    let f = SpecFile::new(&match_spec("capad_t_lose", last));
    let mut rec = Reconciler::load(&f.path).unwrap();
    rec.pass();
    assert_eq!(capa::observe(a.tid).unwrap().cpus, [last]);

    let b = Target::new("capad_t_lose");
    let lines = rec.pass();
    assert!(contains(&lines, "refusing to guess"), "{lines:?}");
    assert_eq!(
        capa::observe(a.tid).unwrap().cpus,
        original,
        "an ambiguous match left the thread set before on the stage's cpus"
    );

    a.rename("capad_t_gone");
    rec.pass();
    assert_eq!(capa::observe(b.tid).unwrap().cpus, [last]);
    rec.restore();
    assert_eq!(capa::observe(a.tid).unwrap().cpus, original);
    assert_eq!(capa::observe(b.tid).unwrap().cpus, original);
}

#[test]
fn a_matched_thread_goes_back_when_the_match_moves_to_another() {
    let _serial = serial();
    let last = *cpus().last().unwrap();
    let a = Target::new("capad_t_move");
    let original = capa::observe(a.tid).unwrap().cpus;
    let f = SpecFile::new(&match_spec("capad_t_move", last));
    let mut rec = Reconciler::load(&f.path).unwrap();
    rec.pass();

    a.rename("capad_t_other");
    let b = Target::new("capad_t_move");
    let lines = rec.pass();
    assert!(contains(&lines, "put back"), "{lines:?}");
    assert_eq!(capa::observe(a.tid).unwrap().cpus, original);
    assert_eq!(capa::observe(b.tid).unwrap().cpus, [last]);
    rec.restore();
    assert_eq!(capa::observe(b.tid).unwrap().cpus, original);
}

// capad restores only SCHED_OTHER, SCHED_FIFO and SCHED_RR, so it does not take a thread from any
// other policy.
#[test]
fn a_thread_capad_could_not_put_back_is_not_set() {
    #[allow(unsafe_code)]
    fn to_batch() {
        let p = libc::sched_param { sched_priority: 0 };
        // SAFETY: a syscall on the calling thread with a parameter that outlives it.
        let rc = unsafe { libc::sched_setscheduler(0, libc::SCHED_BATCH, &raw const p) };
        assert_eq!(rc, 0);
    }
    let _serial = serial();
    let t = Target::with("capad_t_batch", to_batch);
    let f = SpecFile::new(&match_spec("capad_t_batch", *cpus().last().unwrap()));
    let mut rec = Reconciler::load(&f.path).unwrap();
    let lines = rec.pass();
    assert!(contains(&lines, "cannot put back; not set"), "{lines:?}");
    assert_eq!(capa::observe(t.tid).unwrap().policy, libc::SCHED_BATCH);
    assert!(rec.restore().is_empty());
}

const HOLDER: &str = "CAPAD_TEST_HOLDER";
const HOLDER_CPU: &str = "CAPAD_TEST_HOLDER_CPU";

/// Not a test of its own: a process the tests below start to hold /holder the way a node that
/// binds does. `child` starts a thread after the bind; `earlier` has a thread from before the
/// bind pin itself to the stage's cpu. Returns at once unless a test started it.
#[test]
fn holder() {
    let Ok(role) = env::var(HOLDER) else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let park = move || {
        tx.send(capa::this_tid()).unwrap();
        loop {
            thread::park();
        }
    };
    if role == "ask" {
        let (bound_tx, bound_rx) = mpsc::channel();
        thread::spawn(move || {
            println!("asking {}", capa::this_tid());
            let _ = capa::bind("/holder");
            bound_tx.send(()).unwrap();
        });
        bound_rx.recv().unwrap();
        println!("bound");
        loop {
            thread::park();
        }
    }
    let other = if role == "earlier" {
        let cpu: u32 = env::var(HOLDER_CPU).unwrap().parse().unwrap();
        thread::spawn(move || {
            capa::move_to(capa::this_tid(), &[cpu]).unwrap();
            park();
        });
        let other = rx.recv().unwrap();
        capa::bind("/holder").unwrap();
        other
    } else {
        capa::bind("/holder").unwrap();
        thread::spawn(park);
        rx.recv().unwrap()
    };
    println!("tids {} {other}", capa::this_tid());
    loop {
        thread::park();
    }
}

struct Holder {
    proc: Child,
    bound: i32,
    other: i32,
}

impl Holder {
    fn start(role: &str, spec: &SpecFile, cpu: u32) -> Self {
        let mut proc = Command::new(env::current_exe().unwrap())
            .args(["holder", "--exact", "--nocapture"])
            .env(HOLDER, role)
            .env(HOLDER_CPU, cpu.to_string())
            .env("CAPA_SPEC", &spec.path)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let line = BufReader::new(proc.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .find(|l| l.starts_with("tids "))
            .expect("the holder process did not report its threads");
        let tids: Vec<i32> = line[5..].split(' ').map(|t| t.parse().unwrap()).collect();
        Self {
            proc,
            bound: tids[0],
            other: tids[1],
        }
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.proc.kill();
        let _ = self.proc.wait();
    }
}

// A thread that may not set its stage itself asks capad, which sets the chain file's values on it
// when it can, and says why not when it cannot.
#[test]
fn a_thread_without_permission_asks_and_capad_answers() {
    let _serial = serial();
    let f = SpecFile::new(
        "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n        - node: /holder\n          \
         policy: fifo\n          priority: 10\n",
    );
    if capa::refusal(&capa::load(&f.path).unwrap(), 0, capa::this_tid()).is_empty() {
        eprintln!("skipped: capa-cap:no-rtprio a thread here may set FIFO itself, so none asks");
        return;
    }
    let mut proc = Command::new(env::current_exe().unwrap())
        .args(["holder", "--exact", "--nocapture"])
        .env(HOLDER, "ask")
        .env("CAPA_SPEC", &f.path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(proc.stdout.take().unwrap()).lines();
    let asking = lines
        .by_ref()
        .map_while(Result::ok)
        .find_map(|l| l.strip_prefix("asking ").map(|t| t.parse::<i32>().unwrap()))
        .expect("the holder did not start binding");
    let mut rec = Reconciler::load(&f.path).unwrap();
    let mut seen = Vec::new();
    for _ in 0..50 {
        seen.extend(rec.pass());
        if contains(&seen, "asked to set it") || contains(&seen, "set on its request") {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let _ = proc.kill();
    let _ = proc.wait();
    assert!(contains(&seen, &format!("tid {asking}")), "{seen:?}");
    // This process has no permission either, so capad's own preflight refuses.
    assert!(
        contains(&seen, "asked to set it, refused by preflight"),
        "{seen:?}"
    );
}

fn holder_spec(cpu: u32, children: u32) -> SpecFile {
    SpecFile::new(&format!(
        "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n        - node: /holder\n          \
         cpus: [{cpu}]\n          children_cpus: [{children}]\n"
    ))
}

// A stage a thread binds for itself is the thread's; the daemon moves its reset children off its
// cpus and leaves the holder alone.
#[test]
fn moves_reset_children_off_the_stages_cpus() {
    let _serial = serial();
    let all = cpus();
    if all.len() < 3 {
        eprintln!("skipped: capa-cap:three-cpus needs cpus for the stage and its children");
        return;
    }
    let (first, last) = (all[0], *all.last().unwrap());
    let f = holder_spec(first, last);
    let h = Holder::start("child", &f, first);
    let mut rec = Reconciler::load(&f.path).unwrap();
    let lines = rec.pass();
    assert!(contains(&lines, "moved child"), "{lines:?}");
    assert_eq!(capa::observe(h.other).unwrap().cpus, [last]);
    assert_eq!(
        capa::observe(h.bound).unwrap().cpus,
        [first],
        "the holder is not the daemon's"
    );
}

// The kernel does not say which thread started which. A thread the process had before the bind is
// not a child of the stage, whatever cpus it chose for itself.
#[test]
fn children_cpus_leaves_threads_from_before_the_bind() {
    let _serial = serial();
    let all = cpus();
    if all.len() < 3 {
        eprintln!("skipped: capa-cap:three-cpus needs cpus for the stage and its children");
        return;
    }
    let (first, last) = (all[0], *all.last().unwrap());
    let f = holder_spec(first, last);
    let h = Holder::start("earlier", &f, first);
    let lines = Reconciler::load(&f.path).unwrap().pass();
    assert!(!contains(&lines, "moved child"), "{lines:?}");
    assert_eq!(capa::observe(h.other).unwrap().cpus, [first]);
}

// What capad moved it remembers: a stop moves it back, and a reload with other children_cpus
// moves it there.
#[test]
fn moved_children_follow_a_reload_and_go_back_on_stop() {
    let _serial = serial();
    let all = cpus();
    if all.len() < 3 {
        eprintln!("skipped: capa-cap:three-cpus needs cpus for the stage and its children");
        return;
    }
    let (first, mid, last) = (all[0], all[1], *all.last().unwrap());
    let f = holder_spec(first, last);
    let h = Holder::start("child", &f, first);
    let mut older = Reconciler::load(&f.path).unwrap();
    older.pass();
    assert_eq!(capa::observe(h.other).unwrap().cpus, [last]);

    let g = holder_spec(first, mid);
    let mut newer = Reconciler::load(&g.path).unwrap();
    newer.adopt(&mut older);
    let lines = newer.pass();
    assert!(contains(&lines, "moved child"), "{lines:?}");
    assert_eq!(capa::observe(h.other).unwrap().cpus, [mid]);

    let lines = newer.restore();
    assert!(contains(&lines, "moved child"), "{lines:?}");
    assert_eq!(capa::observe(h.other).unwrap().cpus, [first]);
}

// A capad killed without its stop leaves the state file behind. The next one takes over from it,
// so a stop puts the thread back where it started, not where the killed run left it.
#[test]
fn a_restart_after_a_crash_still_puts_back_the_original() {
    let _serial = serial();
    let last = *cpus().last().unwrap();
    let t = Target::new("capad_t_crash");
    let original = capa::observe(t.tid).unwrap().cpus;
    let f = SpecFile::new(&match_spec("capad_t_crash", last));
    let mut crashed = Reconciler::load(&f.path).unwrap();
    crashed.pass();
    drop(crashed); // no restore: killed

    let mut next = Reconciler::load(&f.path).unwrap();
    next.recover();
    next.pass();
    assert_eq!(capa::observe(t.tid).unwrap().cpus, [last]);
    let lines = next.restore();
    assert!(contains(&lines, "put back"), "{lines:?}");
    assert_eq!(capa::observe(t.tid).unwrap().cpus, original);
}

// What the crashed run set for a stage the new file no longer has goes back at once.
#[test]
fn a_restart_puts_back_what_the_new_file_dropped() {
    let _serial = serial();
    let last = *cpus().last().unwrap();
    let t = Target::new("capad_t_left");
    let original = capa::observe(t.tid).unwrap().cpus;
    let f = SpecFile::new(&match_spec("capad_t_left", last));
    Reconciler::load(&f.path).unwrap().pass();

    let g = SpecFile::new(&match_spec("capad_t_other", last));
    let lines = Reconciler::load(&g.path).unwrap().recover();
    assert!(contains(&lines, "tgt: put back"), "{lines:?}");
    assert_eq!(capa::observe(t.tid).unwrap().cpus, original);
}

#[test]
fn a_restart_after_a_crash_still_moves_children_back() {
    let _serial = serial();
    let all = cpus();
    if all.len() < 3 {
        eprintln!("skipped: capa-cap:three-cpus needs cpus for the stage and its children");
        return;
    }
    let (first, last) = (all[0], *all.last().unwrap());
    let f = holder_spec(first, last);
    let h = Holder::start("child", &f, first);
    Reconciler::load(&f.path).unwrap().pass();
    assert_eq!(capa::observe(h.other).unwrap().cpus, [last]);

    let mut next = Reconciler::load(&f.path).unwrap();
    next.recover();
    next.pass();
    let lines = next.restore();
    assert!(contains(&lines, "moved child"), "{lines:?}");
    assert_eq!(capa::observe(h.other).unwrap().cpus, [first]);
}

// Interrupt threads are named irq/<n>-<handler>: whole on kernels since 5.17, cut to 15 bytes
// before. The handler name comes from /sys/kernel/irq/<n>/actions. A secondary thread
// irq/<n>-s-<handler> is not the handler's.
#[test]
fn finds_an_interrupt_thread_by_its_handler_name() {
    let root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("irq_{}", std::process::id()));
    let put = |rel: &str, text: &str| {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("{text}\n")).unwrap();
    };
    put("sys/190/actions", "3550000.usb");
    put("sys/191/actions", "i2c,3550000.usb");
    put("sys/77/actions", "nvme0q1");
    put("proc/4100/comm", "irq/190-3550000.usb");
    put("proc/4101/comm", "irq/191-3550000");
    put("proc/4102/comm", "irq/190-s-35500");
    put("proc/4103/comm", "irq/77-nvme0q1");

    let roots = Roots {
        proc: root.join("proc"),
        sys_irq: root.join("sys"),
    };
    let irq = |name: &str| Match {
        irq: name.to_owned(),
        ..Match::default()
    };
    assert_eq!(
        find_threads(&irq("3550000.usb"), &roots),
        [(4100, 4100), (4101, 4101)],
        "a shared line names the handler too, and the secondary thread is not it"
    );
    assert_eq!(find_threads(&irq("nvme0q1"), &roots), [(4103, 4103)]);
    fs::remove_dir_all(&root).unwrap();
}

// Every Autoware container's comm was "agnocast_compon", so a match by comm alone named them all.
// One whole argv element tells them apart; a longer element that merely contains it does not.
#[test]
fn finds_a_process_by_one_argument_element() {
    let root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("arg_{}", std::process::id()));
    let put = |rel: &str, bytes: &[u8]| {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    };
    for (pid, node) in [
        (500, "__node:=behavior_planning_container"),
        (600, "__node:=motion_planning_container"),
        (700, "x__node:=behavior_planning_container"),
    ] {
        put(&format!("proc/{pid}/comm"), b"agnocast_compon\n");
        let cmdline = format!("/opt/component_container\0--ros-args\0-r\0{node}\0");
        put(&format!("proc/{pid}/cmdline"), cmdline.as_bytes());
        put(&format!("proc/{pid}/task/{pid}/comm"), b"agnocast_compon\n");
        put(&format!("proc/{pid}/task/{}/comm", pid + 1), b"recvUC\n");
    }
    let roots = Roots {
        proc: root.join("proc"),
        sys_irq: root.join("sys"),
    };
    let by = |process: &str, arg: &str| Match {
        process: process.to_owned(),
        arg: arg.to_owned(),
        thread: "recvUC".to_owned(),
        ..Match::default()
    };
    assert_eq!(
        find_threads(&by("agnocast_compon", ""), &roots).len(),
        3,
        "comm alone names every container"
    );
    let planning = "__node:=behavior_planning_container";
    assert_eq!(find_threads(&by("", planning), &roots), [(500, 501)]);
    assert_eq!(
        find_threads(&by("agnocast_compon", planning), &roots),
        [(500, 501)]
    );
    assert!(find_threads(&by("other", planning), &roots).is_empty());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn sets_a_thread_found_by_an_argument_of_its_process() {
    let _serial = serial();
    let last = *cpus().last().unwrap();
    let argv0 = env::args().next().unwrap();
    let t = Target::new("capad_t_arg");
    let f = SpecFile::new(&format!(
        "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n        - name: tgt\n          \
         match: {{arg: \"{argv0}\", thread: capad_t_arg}}\n          cpus: [{last}]\n"
    ));
    let mut rec = Reconciler::load(&f.path).unwrap();
    let lines = rec.pass();
    assert!(contains(&lines, "tgt: set on pid"), "{lines:?}");
    assert_eq!(capa::observe(t.tid).unwrap().cpus, [last]);
    rec.restore();
}

// A capad updated while its previous run had crashed reads that run's state file, written before
// owned lines carried `arg`.
#[test]
fn a_restart_reads_the_state_file_of_the_previous_format() {
    let _serial = serial();
    let last = *cpus().last().unwrap();
    let t = Target::new("capad_t_v1");
    let original = capa::observe(t.tid).unwrap();
    let pid = i32::try_from(std::process::id()).unwrap();
    let start = capa::task_starttime(pid, t.tid);
    let cpus_text: Vec<String> = original.cpus.iter().map(u32::to_string).collect();
    let v1 = format!(
        "capad-state 1\nowned\ttgt\t{pid}\t{}\t{start}\t{}\t{}\t{}\t{}\t\t{}\tcapad_t_v1\n",
        t.tid,
        original.policy,
        original.priority,
        cpus_text.join(","),
        u8::from(original.reset_on_fork),
        self_comm()
    );
    fs::write(
        PathBuf::from(capa::daemon_dir().unwrap()).join("capad.state"),
        v1,
    )
    .unwrap();
    capa::move_to(t.tid, &[last]).unwrap();

    let f = SpecFile::new(&match_spec("capad_t_v1", last));
    let mut next = Reconciler::load(&f.path).unwrap();
    let lines = next.recover();
    assert!(!contains(&lines, "not understood"), "{lines:?}");
    assert!(!contains(&lines, "not a capad state file"), "{lines:?}");
    next.pass();
    let lines = next.restore();
    assert!(contains(&lines, "put back"), "{lines:?}");
    assert_eq!(capa::observe(t.tid).unwrap().cpus, original.cpus);
}

#[test]
fn a_quiet_pass_looks_for_nothing_until_an_event_matters() {
    let _serial = serial();
    let all = cpus();
    let f = SpecFile::new(&match_spec("capad_t_quiet", *all.last().unwrap()));
    let mut rec = Reconciler::load(&f.path).unwrap();
    let target = Target::new("capad_t_quiet");
    assert!(rec.pass_quiet().is_empty());
    assert!(!contains(&rec.pass(), "no thread matches"));
    assert!(rec.matters(&Event::Comm {
        comm: b"capad_t_quiet".to_vec()
    }));
    assert!(!rec.matters(&Event::Comm {
        comm: b"unrelated".to_vec()
    }));
    assert!(rec.matters(&Event::Exit { tid: target.tid }));
    assert!(!rec.matters(&Event::Exit { tid: -1 }));
    let twin = Target::new("capad_t_quiet");
    rec.pass();
    assert!(
        rec.matters(&Event::Exit { tid: -1 }),
        "one exit can settle two matches"
    );
    drop(twin);
    assert!(rec.matters(&Event::Fork {
        pid: i32::try_from(std::process::id()).unwrap(),
        tid: target.tid
    }));
    rec.restore();
}

#[test]
fn a_quiet_pass_notices_a_held_thread_is_gone() {
    let _serial = serial();
    let all = cpus();
    let f = SpecFile::new(&match_spec("capad_t_gone", *all.last().unwrap()));
    let mut rec = Reconciler::load(&f.path).unwrap();
    let target = Target::new("capad_t_gone");
    rec.pass();
    drop(target);
    let lines = rec.pass_quiet();
    assert!(contains(&lines, "thread gone"), "{lines:?}");
}

#[test]
fn a_quiet_pass_puts_back_a_held_thread_that_drifted() {
    let _serial = serial();
    let all = cpus();
    if all.len() < 2 {
        eprintln!("skipped: capa-cap:two-cpus needs a cpu to drift to");
        return;
    }
    let last = *all.last().unwrap();
    let f = SpecFile::new(&match_spec("capad_t_quiet_d", last));
    let mut rec = Reconciler::load(&f.path).unwrap();
    let target = Target::new("capad_t_quiet_d");
    rec.pass();
    assert_eq!(capa::observe(target.tid).unwrap().cpus, vec![last]);
    capa::move_to(target.tid, &[all[0]]).unwrap();
    rec.pass_quiet();
    assert_eq!(capa::observe(target.tid).unwrap().cpus, vec![last]);
    rec.restore();
}

#[test]
fn the_kernel_reports_a_named_thread() {
    let _serial = serial();
    let events = match ProcEvents::open() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("no process events here: {e}");
            return;
        }
    };
    let all = cpus();
    let f = SpecFile::new(&match_spec("capad_t_event", *all.last().unwrap()));
    let rec = Reconciler::load(&f.path).unwrap();
    let target = Target::new("capad_t_other");
    target.rename("capad_t_event");
    thread::sleep(Duration::from_millis(100));
    assert!(events.drain(|e| rec.matters(e)).unwrap());
}

/// How long a test waits for capad before it fails.
const WAIT: Duration = Duration::from_secs(60);

/// capad itself, not a Reconciler, and what it prints.
struct Daemon {
    proc: Child,
    lines: mpsc::Receiver<String>,
}

impl Daemon {
    /// Returns when the first pass is over: a pass ends by writing the state file.
    fn start(spec: &SpecFile, interval: &str) -> Self {
        let state = PathBuf::from(capa::daemon_dir().unwrap()).join("capad.state");
        let _ = fs::remove_file(&state);
        let mut proc = Command::new(env!("CARGO_BIN_EXE_capad"))
            .args(["--spec", &spec.path, "--interval", interval])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, lines) = mpsc::channel();
        let stderr = BufReader::new(proc.stderr.take().unwrap());
        thread::spawn(move || {
            for line in stderr.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let daemon = Self { proc, lines };
        let end = Instant::now() + WAIT;
        while !state.exists() {
            assert!(Instant::now() < end, "capad ended no pass within {WAIT:?}");
            thread::sleep(Duration::from_millis(10));
        }
        daemon
    }

    /// Waits for a line with `needle`.
    fn line(&self, needle: &str) {
        let end = Instant::now() + WAIT;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).unwrap_or_else(|e| {
                panic!("capad printed no line with {needle:?} within {WAIT:?}: {e}")
            });
            if line.contains(needle) {
                return;
            }
        }
    }

    fn signal(&self, name: &str) {
        let sent = Command::new("kill")
            .args([name, &self.proc.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success(), "kill {name}");
    }
}

impl Daemon {
    /// Sends SIGTERM and waits for capad to end; true when it says it stopped cleanly.
    fn stops(&mut self) -> bool {
        self.signal("-TERM");
        let end = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.proc.try_wait().unwrap() {
                return status.success();
            }
            assert!(
                Instant::now() < end,
                "capad did not end within {WAIT:?} of SIGTERM"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.proc.kill();
        let _ = self.proc.wait();
    }
}

// capad sleeps its interval between passes. A bind record that changes ends the sleep, so a thread
// that binds or asks is not left for the interval to pass; the signals still end the sleep too.
#[test]
fn a_record_that_changes_wakes_capad_before_its_interval() {
    let _serial = serial();
    let first = cpus()[0];
    let f = SpecFile::new(&format!(
        "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n        - node: /holder\n          \
         cpus: [{first}]\n"
    ));
    let mut daemon = Daemon::start(&f, "3600");
    let h = Holder::start("child", &f, first);
    daemon.line(&format!("tid {}", h.bound));
    // This one changes its record while capad leaves the events unread after the pass above, or
    // after it; neither loses it.
    let second = Holder::start("child", &f, first);
    daemon.line(&format!("tid {}", second.bound));
    daemon.signal("-HUP");
    daemon.line("reloaded");
    assert!(daemon.stops());
}

// An interval shorter than a pass leaves no time to sleep. The signals are taken all the same.
#[test]
fn an_interval_too_short_to_sleep_still_takes_the_signals() {
    let _serial = serial();
    let f = SpecFile::new(&format!(
        "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n        - node: /holder\n          \
         cpus: [{}]\n",
        cpus()[0]
    ));
    let mut daemon = Daemon::start(&f, "0.00000001");
    daemon.signal("-HUP");
    daemon.line("reloaded");
    assert!(daemon.stops());
}

// An event says when to read the records, so only a record's name counts: not another file where
// the records are, not a record still being created, and not this process's own.
#[test]
fn record_events_tell_a_record_from_another_file() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("capad_events_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let events = RecordEvents::open(dir.to_str().unwrap()).unwrap();
    fs::write(dir.join("other"), "x").unwrap();
    fs::write(dir.join(".capa.creating.abc"), "x").unwrap();
    fs::write(dir.join(format!("capa.{}.1", std::process::id())), "x").unwrap();
    assert!(!events.drain().unwrap(), "no record of another process");
    fs::rename(dir.join(".capa.creating.abc"), dir.join("capa.1.2")).unwrap();
    assert!(events.drain().unwrap(), "a record renamed into place");
    assert!(
        !events.drain().unwrap(),
        "the drain before emptied the queue"
    );
    fs::write(dir.join("capa.1.2"), "y").unwrap();
    assert!(events.drain().unwrap(), "a record written");
    fs::remove_dir_all(&dir).unwrap();
    assert!(events.drain().is_err(), "the watch went with its directory");
}

// Any user can change a file where the records are. After work that took some time the events
// stay unread for nine times that, so what they bring takes a tenth of the time at most.
#[test]
fn record_events_stay_unread_for_nine_times_the_work() {
    assert_eq!(records::hold_after(Duration::ZERO), records::GAP);
    assert_eq!(records::hold_after(records::GAP / 9), records::GAP);
    let spent = Duration::from_millis(130);
    assert_eq!(records::hold_after(spent), 9 * spent);
}

fn watched_dir(name: &str) -> (PathBuf, Option<RecordEvents>) {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("capad_{name}_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let events = RecordEvents::open(dir.to_str().unwrap()).unwrap();
    (dir, Some(events))
}

// A record that changed while the events were left unread ends the sleep when they are read
// again, not before: the sleep lasts the hold, and it is the change that ends it.
#[test]
fn a_changed_record_ends_the_sleep_only_after_the_hold() {
    let (dir, mut changes) = watched_dir("hold");
    let signals = Signals::block().unwrap();
    fs::write(dir.join("capa.1.2"), "x").unwrap();
    let spent = Duration::from_millis(30);
    let began = Instant::now();
    let woke = records::sleep(&signals, &mut changes, WAIT, spent).unwrap();
    assert!(matches!(woke, Woke::Changed(_)), "the interval ended it");
    assert!(began.elapsed() >= records::hold_after(spent));
    fs::remove_dir_all(&dir).unwrap();
}

// A file that is no record ends no sleep: the interval does.
#[test]
fn a_file_that_is_no_record_leaves_the_sleep_to_the_interval() {
    let (dir, mut changes) = watched_dir("other");
    let signals = Signals::block().unwrap();
    fs::write(dir.join("other"), "x").unwrap();
    let interval = 3 * records::GAP;
    let began = Instant::now();
    let woke = records::sleep(&signals, &mut changes, interval, Duration::ZERO).unwrap();
    assert!(matches!(woke, Woke::Interval), "something else ended it");
    assert!(began.elapsed() >= interval);
    fs::remove_dir_all(&dir).unwrap();
}

// An interval longer than a wait can take is refused at the command line, as any other bad
// argument is, instead of ending the daemon once it first sleeps.
#[test]
fn an_interval_too_long_to_wait_is_refused() {
    let f = SpecFile::new(&match_spec("capad_t_long", cpus()[0]));
    for interval in ["1e19", "1e20", "inf"] {
        let out = Command::new(env!("CARGO_BIN_EXE_capad"))
            .args(["--spec", &f.path, "--once", "--interval", interval])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "--interval {interval}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("usage:"));
    }
}
