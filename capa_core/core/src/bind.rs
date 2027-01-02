//! The stages this process holds: one thread per stage, the bind record other processes read, the
//! deadline levels a scope moves its thread through, and the exact order that replaces them.

use crate::record::{self, Task, Writer};
use crate::rt::{self, current};
use crate::sys;
use crate::table::{self, Place, Table};
use crate::types::{DEADLINE_LEVELS, Finding, Policy, Report, Spec, Stage, Strictness, Verdict};
use crate::{Error, Result};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError};
use std::time::{Duration, Instant};

/// The `capa_edf` module's ABI (`capa_core/src/capa_edf.h`, which `ffi/tests/header.rs` compares).
pub mod edf {
    pub const GROUPS: i32 = 64;
    pub const TOP_MIN: i32 = 6;
    pub const TOP_MAX: i32 = 94;
    const MAGIC: libc::c_ulong = 0xE7;
    const WRITE: libc::c_ulong = 1;
    const READ: libc::c_ulong = 2;

    #[repr(C)]
    #[derive(Default)]
    pub struct Register {
        pub size: u32,
        pub group: u32,
        pub top: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct Begin {
        pub size: u32,
        pub reserved: u32,
        pub deadline_ns: i64,
        pub left_ns: i64,
    }

    const fn ioc(dir: libc::c_ulong, nr: libc::c_ulong, size: usize) -> libc::c_ulong {
        (dir << 30) | ((size as libc::c_ulong) << 16) | (MAGIC << 8) | nr
    }

    pub const REGISTER: libc::c_ulong = ioc(WRITE, 1, size_of::<Register>());
    pub const BEGIN: libc::c_ulong = ioc(WRITE | READ, 2, size_of::<Begin>());
    pub const END: libc::c_ulong = ioc(0, 3, 0);
    pub const UNREGISTER: libc::c_ulong = ioc(0, 4, 0);
}

// The struct sizes fit the u32 `size` field.
#[allow(clippy::cast_possible_truncation)]
const REGISTER_SIZE: u32 = size_of::<edf::Register>() as u32;
#[allow(clippy::cast_possible_truncation)]
const BEGIN_SIZE: u32 = size_of::<edf::Begin>() as u32;

fn ioctl_none(fd: i32, request: libc::c_ulong) -> bool {
    // SAFETY: an argument-less capa_edf request on a descriptor; the kernel checks the descriptor.
    unsafe { libc::ioctl(fd, request) == 0 }
}

fn ioctl_register(fd: i32, r: &mut edf::Register) -> bool {
    // SAFETY: REGISTER reads the struct `r` points to, which is of the size the request encodes.
    unsafe { libc::ioctl(fd, edf::REGISTER, std::ptr::from_mut(r)) == 0 }
}

fn ioctl_begin(fd: i32, b: &mut edf::Begin) -> bool {
    // SAFETY: BEGIN reads and writes the struct `b` points to, of the size the request encodes.
    unsafe { libc::ioctl(fd, edf::BEGIN, std::ptr::from_mut(b)) == 0 }
}

fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a writable timespec; CLOCK_MONOTONIC is always there.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) };
    ts.tv_sec
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec)
}

#[derive(Clone)]
struct Hold {
    tid: i32,
    node: String,
    group: String,
    name: String,
    earlier: Vec<Task>,
    /// Waiting for, or set by, the daemon.
    ask: bool,
    /// Its thread is being set to another stage: nobody else's yet, and in no record.
    leaving: bool,
}

struct Claims {
    by_stage: BTreeMap<String, Hold>,
    /// The `capa_edf` device, opened on first use and kept open: the module ties each registration
    /// to the file it came through, and drops them all when that file is released.
    edf: i32,
    tables: BTreeMap<String, Table>,
}

static CLAIMS: Mutex<Claims> = Mutex::new(Claims {
    by_stage: BTreeMap::new(),
    edf: -1,
    tables: BTreeMap::new(),
});

fn claims() -> MutexGuard<'static, Claims> {
    // A panic aborts, so the lock is never poisoned; this is how to get the guard without unwrap.
    CLAIMS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Called with the claims held. The record is what other processes read; this process's own checks
/// use the map.
fn republish(c: &Claims) -> std::result::Result<(), String> {
    let pid = sys::getpid();
    let entries: Vec<record::Entry> = c
        .by_stage
        .values()
        .filter(|h| !h.leaving)
        .map(|h| record::Entry {
            node: h.node.clone(),
            group: h.group.clone(),
            name: h.name.clone(),
            pid,
            tid: h.tid,
            tid_start: record::task_starttime(pid, h.tid),
            ask: h.ask,
            earlier: h.earlier.clone(),
        })
        .collect();
    record::publish(Writer::Bind, &entries)
}

/// What the threads of one stage met, by stage name. Never removed, so a thread may keep its own.
pub struct StageCounts {
    name: String,
    unstamped: AtomicU64,
    late: AtomicU64,
    refused_raises: AtomicU64,
    /// A stamp `FAR_DEADLINES` deadlines old was seen.
    far: AtomicBool,
    /// The stage's thread runs below where its scopes put it.
    stuck: AtomicBool,
}

type Counts = BTreeMap<String, Arc<StageCounts>>;

static COUNTS: Mutex<Counts> = Mutex::new(BTreeMap::new());

fn counts() -> MutexGuard<'static, Counts> {
    COUNTS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn counts_of(stage: &str) -> Arc<StageCounts> {
    handle_forks();
    counts()
        .entry(stage.to_owned())
        .or_insert_with(|| {
            Arc::new(StageCounts {
                name: stage.to_owned(),
                unstamped: AtomicU64::new(0),
                late: AtomicU64::new(0),
                refused_raises: AtomicU64::new(0),
                far: AtomicBool::new(false),
                stuck: AtomicBool::new(false),
            })
        })
        .clone()
}

static EDF_FALLBACKS: AtomicU64 = AtomicU64::new(0);

fn count_fallback() {
    if EDF_FALLBACKS.fetch_add(1, Ordering::Relaxed) == 0 {
        let _ = std::io::stderr().write_all(
            b"capa: a thread left the exact deadline order and sets its own five levels from here on; \
              capa::deadline_order_fallbacks() counts such threads\n",
        );
    }
}

/// What a deadline scope on this thread works with; a priority of 0 is none.
struct Deadline {
    priority: i32,
    /// How far below `priority` the thread runs now; -1: not known.
    level: i32,
    /// Where the open scopes put it.
    want: i32,
    limit_ns: i64,
    step_ns: i64,
    counts: Option<Arc<StageCounts>>,
    /// The `capa_edf` file this thread registered through; -1: it sets its levels.
    edf: i32,
    place: Option<Place>,
    table: String,
    looked_ns: i64,
    /// With edf or a place: the deadline of the job it runs, -1 none.
    job: i64,
    /// A raise was refused and no later move got it where it is wanted.
    stuck: bool,
    /// Deadline scopes open on this thread, with a stage or without.
    open: i32,
    /// The innermost one's `left()`.
    left: Option<i64>,
}

impl Default for Deadline {
    fn default() -> Self {
        Self {
            priority: 0,
            level: 0,
            want: 0,
            limit_ns: 0,
            step_ns: 0,
            counts: None,
            edf: -1,
            place: None,
            table: String::new(),
            looked_ns: 0,
            job: -1,
            stuck: false,
            open: 0,
            left: None,
        }
    }
}

impl Deadline {
    /// The module puts the thread back where it was when it registered: the stage as bound.
    fn unregister(&mut self) {
        self.leave_table();
        if self.edf < 0 {
            return;
        }
        // Refused only for a thread that is not registered, so nothing to undo.
        let _ = ioctl_none(std::mem::replace(&mut self.edf, -1), edf::UNREGISTER);
        self.job = -1;
    }

    /// A `capa_edf` call failed: the thread sets its own levels from here on, from its stage's
    /// priority. A refused UNREGISTER is a thread the module no longer holds, so where it runs is
    /// not known.
    fn leave_edf(&mut self) {
        count_fallback();
        self.job = -1;
        let ok = ioctl_none(std::mem::replace(&mut self.edf, -1), edf::UNREGISTER);
        self.level = if ok { 0 } else { -1 };
    }

    fn leave_table(&mut self) {
        if let Some(place) = self.place.take() {
            place.leave();
            self.job = -1;
        }
    }

    /// False: the thread sets its own levels from here on.
    fn start_in_table(&mut self, deadline_ns: i64) -> bool {
        // The table is for threads at their waiting priority only.
        self.move_to(0);
        if self.level != 0 {
            return false;
        }
        // Once a second: the look costs as much as the rest of a start.
        let now = monotonic_ns();
        if self.job < 0 && now.saturating_sub(self.looked_ns) >= 1_000_000_000 {
            self.looked_ns = now;
            if self.place.as_ref().is_some_and(|p| p.table.gone()) {
                self.leave_table();
                self.place = join_table(&self.table, self.priority).ok();
            }
        }
        let Some(place) = &self.place else {
            return false;
        };
        if place.start(deadline_ns).is_err() {
            return false;
        }
        self.job = deadline_ns;
        self.move_to(self.priority - place.priority());
        true
    }

    /// Keeps the policy and `SCHED_RESET_ON_FORK` as bind set them. A refusal keeps the thread
    /// where it is, and the next move tries again.
    fn move_to(&mut self, to: i32) {
        if self.priority == 0 {
            return;
        }
        if to != self.level {
            let param = libc::sched_param {
                sched_priority: self.priority - to,
            };
            // SAFETY: `param` is a valid sched_param for the call.
            if unsafe { libc::sched_setparam(0, &raw const param) } != 0 {
                self.refused();
                return;
            }
            self.level = to;
        }
        if self.stuck {
            self.stuck = false;
            if let Some(c) = &self.counts {
                c.stuck.store(false, Ordering::Relaxed);
            }
        }
    }

    /// The thread leaves the stage; a raise refused for it says nothing of the next thread.
    fn release(&self) {
        if let (true, Some(c)) = (self.stuck, &self.counts) {
            c.stuck.store(false, Ordering::Relaxed);
        }
    }

    /// Lowering is never refused for want of permission, so a refusal is a raise.
    fn refused(&mut self) {
        let err = sys::errno_of(&std::io::Error::last_os_error());
        let Some(c) = &self.counts else {
            return;
        };
        if c.refused_raises.fetch_add(1, Ordering::Relaxed) == 0 {
            let _ = writeln!(
                std::io::stderr(),
                "capa: stage {}: the kernel refused to raise the thread back to {} ({}); it stays \
                 below until a later scope raises it, and capa::refused_raises() counts such \
                 refusals",
                c.name,
                self.priority,
                sys::strerror(err)
            );
        }
        if !self.stuck {
            self.stuck = true;
            c.stuck.store(true, Ordering::Relaxed);
        }
    }
}

/// This thread's stage and deadline state. Dropped when the thread exits, which releases the stage
/// so a respawned thread can take it.
struct Here {
    /// The stage this thread holds, "" for none.
    held: String,
    dl: Deadline,
}

impl Drop for Here {
    fn drop(&mut self) {
        self.dl.unregister();
        self.dl.release();
        if self.held.is_empty() {
            return;
        }
        let mut c = claims();
        c.by_stage.remove(&self.held);
        let _ = republish(&c);
    }
}

thread_local! {
    static HERE: RefCell<Here> = RefCell::new(Here {
        held: String::new(),
        dl: Deadline::default(),
    });
}

/// `f` on this thread's state; `None` while the thread is exiting.
fn here<T>(f: impl FnOnce(&mut Here) -> T) -> Option<T> {
    HERE.try_with(|h| f(&mut h.borrow_mut())).ok()
}

thread_local! {
    // Held across a fork, so the child inherits no locked mutex; one thread runs all three handlers.
    static FORK_GUARD: RefCell<Option<(MutexGuard<'static, Claims>, MutexGuard<'static, Counts>)>> =
        const { RefCell::new(None) };
}

// A forked child has one thread and none of the parent's stages, and the parent's record is not
// its to write. Nor is the parent's capa_edf file: a registration through it would outlive the
// child, so the child opens its own.
extern "C" fn on_fork_prepare() {
    let guard = (claims(), counts());
    let _ = FORK_GUARD.try_with(|g| *g.borrow_mut() = Some(guard));
}

extern "C" fn on_fork_parent() {
    let _ = FORK_GUARD.try_with(|g| g.borrow_mut().take());
}

extern "C" fn on_fork_child() {
    let guard = FORK_GUARD
        .try_with(|g| g.borrow_mut().take())
        .ok()
        .flatten();
    if let Some((mut c, _counts)) = guard {
        c.by_stage.clear();
        if c.edf >= 0 {
            // SAFETY: the inherited descriptor is the parent's capa_edf file, which only this
            // module uses; the child drops its copy.
            let _ = unsafe { libc::close(std::mem::replace(&mut c.edf, -1)) };
        }
    }
    // Not reset by replacing `Here`: its drop would release the parent's stage.
    let _ = here(|h| {
        h.held.clear();
        h.dl = Deadline::default();
    });
    record::forget_after_fork();
}

static ATFORK: Once = Once::new();

fn handle_forks() {
    ATFORK.call_once(|| {
        // SAFETY: the handlers live as long as the process; a refusal leaves fork as it was.
        let _ = unsafe {
            libc::pthread_atfork(
                Some(on_fork_prepare),
                Some(on_fork_parent),
                Some(on_fork_child),
            )
        };
    });
}

// capad reads the records once a second (its default --interval), so this leaves it a few passes.
const DELEGATE_WAIT: Duration = Duration::from_secs(5);
const DELEGATE_POLL: Duration = Duration::from_millis(20);

fn blocks(f: &Finding, strict: Strictness) -> bool {
    f.verdict == Verdict::Fail || (strict == Strictness::Hard && f.verdict == Verdict::Warn)
}

/// The preflight, when only this process's own permission, which capad has, is in the way.
fn refused_for_permission_only(stage: &Stage) -> Result<Option<Report>> {
    let o = &stage.opts;
    // capad could set a stage with a deadline, but the thread could not raise itself back after a
    // frame: it needs the permission itself.
    if (o.policy == Policy::Inherit && o.cpus.is_empty()) || stage.by_deadline() {
        return Ok(None);
    }
    let pre = rt::preflight_at("", 0, o, 0, stage.strict)?;
    let mut refused = false;
    for f in &pre.findings {
        if !blocks(f, stage.strict) {
            continue;
        }
        if f.id != "policy-permission" {
            return Ok(None);
        }
        refused = true;
    }
    Ok(refused.then_some(pre))
}

/// Marks the stage's record as asking capad, then waits for the thread to run as declared. capad
/// sets only what the chain file declares, so the request carries no values. Called with the
/// claim of `name` taken by this thread.
fn delegate(stage: &Stage, name: &str, mut pre: Report) -> Result<Report> {
    {
        let mut c = claims();
        if let Some(h) = c.by_stage.get_mut(name) {
            h.ask = true;
        }
        if let Err(why) = republish(&c) {
            return Err(Error::failed(format!(
                "capa: stage {name} needs a permission this process does not have, and the \
                 request to capad could not be recorded ({why})\n{pre}"
            )));
        }
    }
    let end = Instant::now() + DELEGATE_WAIT;
    let mut off = rt::mismatch(&stage.opts, &current());
    while !off.is_empty() && Instant::now() < end {
        std::thread::sleep(DELEGATE_POLL);
        off = rt::mismatch(&stage.opts, &current());
    }
    // Not left running at another priority than the file says, whatever the chain's target: the
    // refusal is the one this process got before capad could be asked.
    if !off.is_empty() {
        return Err(Error::failed(format!(
            "capa: stage {name} needs a permission this process does not have, and capad did not \
             set it within 5 s. Run capad with this chain file, or give the process \
             RLIMIT_RTPRIO.\n{pre}"
        )));
    }
    for f in &mut pre.findings {
        if f.id == "policy-permission" {
            *f = Finding {
                id: "policy-permission".to_owned(),
                verdict: Verdict::Ok,
                detail: "this process may not set it; capad set it".to_owned(),
            };
        }
    }
    Ok(pre)
}

fn finding(verdict: Verdict, detail: String) -> Finding {
    Finding {
        id: "deadline-order".to_owned(),
        verdict,
        detail,
    }
}

fn join_table(path: &str, priority: i32) -> std::io::Result<Place> {
    let mut c = claims();
    let table = match c.tables.get(path) {
        Some(t) if !t.gone() => *t,
        _ => {
            let t = Table::open(path)?;
            c.tables.insert(path.to_owned(), t);
            t
        }
    };
    table.join(priority)
}

fn use_table(stage: &Stage, here: &mut Deadline, device: &str, own: &str) -> Finding {
    let cpu = stage.opts.cpus.first().copied().unwrap_or_default();
    let priority = stage.opts.priority;
    let joined = table::path(cpu, priority).and_then(|p| Ok((join_table(&p, priority)?, p)));
    let (place, table) = match joined {
        Ok(joined) => joined,
        Err(e) => {
            return finding(
                Verdict::Warn,
                format!(
                    "no {device}, and no shared table: {}{own}",
                    sys::io_text(&e)
                ),
            );
        }
    };
    here.place = Some(place);
    here.table.clone_from(&table);
    if table::divided(&table) {
        return finding(
            Verdict::Warn,
            format!(
                "{table}: threads of another PID namespace run at this priority on this cpu, and no \
                 order holds between them and this one; start the containers with --pid=host"
            ),
        );
    }
    finding(Verdict::Ok, format!("no {device}: shared table {table}"))
}

/// Registers this thread with the `capa_edf` module, which then sets the priorities of its group's
/// jobs in deadline order; without it a group on one cpu does so itself, through a shared table.
fn register_edf(stage: &Stage, here: &mut Deadline) -> Finding {
    let path = match std::env::var("CAPA_EDF_DEVICE") {
        Ok(p) if !p.is_empty() => p,
        _ => "/dev/capa_edf".to_owned(),
    };
    // The kernel moves an RT task only to a cpu running something strictly lower, so threads at
    // one priority on different cpus keep no order between them. The verdict stays: one stage
    // cannot tell how many share its group, and preflight(spec) judges that.
    let spread = if stage.deadline_group >= 0 && stage.deadline_group_cpus != 1 {
        if stage.deadline_group_cpus == 0 {
            "; the group may run on any cpu".to_owned()
        } else {
            format!("; the group runs on {} cpus", stage.deadline_group_cpus)
        }
    } else {
        String::new()
    };
    let own = format!(
        ": five levels set by the thread itself{}",
        if spread.is_empty() {
            String::new()
        } else {
            format!(
                "{spread}: threads at one level on different cpus are not ordered against each \
                 other"
            )
        }
    );
    let (fd, err) = {
        let mut c = claims();
        let mut err = 0;
        if c.edf < 0 {
            match sys::cstring(&path) {
                Ok(p) => {
                    // SAFETY: `p` is NUL-terminated; the flags open a character device.
                    c.edf = unsafe { libc::open(p.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
                    err = sys::errno_of(&std::io::Error::last_os_error());
                }
                Err(_) => err = libc::ENOENT,
            }
        }
        (c.edf, err)
    };
    if fd < 0 {
        if err == libc::ENOENT {
            if stage.deadline_group < 0 || stage.deadline_group_cpus != 1 {
                return finding(Verdict::Info, format!("no {path}{own}"));
            }
            return use_table(stage, here, &path, &own);
        }
        return finding(
            Verdict::Warn,
            format!("{path}: {}{own}", sys::strerror(err)),
        );
    }
    let top = stage.opts.priority - 1;
    let at = format!("capa_edf group {}, top {top}", stage.deadline_group);
    if stage.deadline_group < 0 || stage.deadline_group >= edf::GROUPS || top > edf::TOP_MAX {
        return finding(
            Verdict::Warn,
            format!(
                "{at} is outside the module's groups 0 to {} and top {} to {}{own}",
                edf::GROUPS - 1,
                edf::TOP_MIN,
                edf::TOP_MAX
            ),
        );
    }
    let mut r = edf::Register {
        size: REGISTER_SIZE,
        group: u32::try_from(stage.deadline_group).unwrap_or(u32::MAX),
        top: u32::try_from(top).unwrap_or(u32::MAX),
    };
    if !ioctl_register(fd, &mut r) {
        let err = sys::errno_of(&std::io::Error::last_os_error());
        return finding(Verdict::Warn, format!("{at}: {}{own}", sys::strerror(err)));
    }
    here.edf = fd;
    if spread.is_empty() {
        return finding(Verdict::Ok, at);
    }
    finding(
        Verdict::Ok,
        format!(
            "{at}{spread}: jobs ranked fifth and later share priority {} and are in deadline order \
             only among those on one cpu",
            top - 4
        ),
    )
}

/// Claims `name` for this thread. The stage it held, returned, stays its own until the apply ends.
fn claim(stage: &Stage, name: &str) -> Result<Option<(String, Hold)>> {
    let held = here(|h| h.held.clone()).unwrap_or_default();
    // Taken before the thread is set, so a thread it starts afterwards is never among them.
    let me = rt::this_tid();
    let mut earlier: Vec<Task> = record::tasks_of(sys::getpid())
        .into_iter()
        .filter(|&(t, _)| t != me)
        .collect();
    let before: Option<(String, Hold)>;
    {
        let mut c = claims();
        before = c.by_stage.get(&held).map(|h| (held.clone(), h.clone()));
        if let Some(other) = c.by_stage.get(name) {
            if name != held.as_str() {
                return Err(Error::invalid(format!(
                    "capa: stage {name} is already applied on thread {}; one stage declares one \
                     thread",
                    other.tid
                )));
            }
            // The same thread again: what it started since the first bind is still its children.
            earlier.clone_from(&other.earlier);
        }
        if let Some(h) = c.by_stage.get_mut(&held) {
            h.leaving = true;
        }
        c.by_stage.insert(
            name.to_owned(),
            Hold {
                tid: me,
                node: stage.node.clone(),
                group: stage.group.clone(),
                name: stage.name.clone(),
                earlier,
                ask: false,
                leaving: false,
            },
        );
        let _ = here(|h| name.clone_into(&mut h.held));
    }
    Ok(before)
}

/// Applies `stage` to the calling thread, which then holds it. One stage names one thread: two
/// threads under one declaration would leave the file describing neither, so the second is
/// refused while the first is alive.
pub fn apply_checked_stage(stage: &Stage) -> Result<Report> {
    stage.reject_external("apply_checked()")?;
    let name = stage.spelled();
    if !stage.matcher.is_empty() {
        return Err(Error::invalid(format!(
            "capa: stage {name} carries match, so the daemon sets it; binding it here would give \
             it two owners"
        )));
    }
    if here(|h| h.dl.open).unwrap_or(0) > 0 {
        return Err(Error::invalid(format!(
            "capa: stage {name} is applied inside an open DeadlineScope; end the scope first, \
             since it would end on the new stage's state"
        )));
    }
    handle_forks();

    // A failed apply leaves the thread as it was, so its claim goes back to what it was.
    let before = claim(stage, &name)?;
    // The module would restore the thread to what it ran at when it registered, over this stage.
    let registered = here(|h| {
        let was = h.dl.edf >= 0 || h.dl.place.is_some();
        h.dl.unregister();
        was
    })
    .unwrap_or(false);
    let applied = match refused_for_permission_only(stage) {
        Err(e) => Err(e),
        Ok(Some(pre)) => delegate(stage, &name, pre),
        Ok(None) => rt::apply_checked_to(0, &stage.opts, stage.strict, 0),
    };
    let mut rep = match applied {
        Ok(r) => r,
        Err(e) => {
            // Back on its stage as bound, by its own levels.
            if registered {
                count_fallback();
            }
            let mut c = claims();
            c.by_stage.remove(&name);
            let back = before.as_ref().map(|(n, _)| n.clone()).unwrap_or_default();
            let _ = here(|h| h.held = back);
            if let Some((n, h)) = before {
                c.by_stage.insert(n, h);
            }
            // A request delegate() recorded must not outlive the refusal.
            let _ = republish(&c);
            return Err(e);
        }
    };
    let _ = here(|h| {
        h.dl.release();
        h.dl = Deadline::default();
        if stage.by_deadline() {
            h.dl.priority = stage.opts.priority;
            h.dl.limit_ns = stage.deadline_ms.saturating_mul(1_000_000);
            h.dl.step_ns = stage.deadline_step_ns;
            h.dl.counts = Some(counts_of(&name));
            rep.findings.push(register_edf(stage, &mut h.dl));
        }
    });
    for f in &mut rep.findings {
        if f.id == "priority-order" {
            *f = Finding {
                id: "priority-order".to_owned(),
                verdict: Verdict::Ok,
                detail: "checked against the whole chain file at load".to_owned(),
            };
        }
    }
    let mut c = claims();
    if let Some((left, _)) = before.filter(|(n, _)| *n != name) {
        c.by_stage.remove(&left);
    }
    if let Err(why) = republish(&c) {
        rep.findings.push(Finding {
            id: "record".to_owned(),
            verdict: Verdict::Unknown,
            detail: format!(
                "applied but not recorded ({why}): other processes, the CLI included, cannot see \
                 this thread hold {name}"
            ),
        });
    }
    Ok(rep)
}

/// Applies the stage `CAPA_SPEC`'s file names `target` (and `group`); without a file, nothing.
pub fn bind(target: &str, group: &str) -> Result<Report> {
    let spec = Spec::load_env()?;
    if spec.stages.is_empty() {
        return Ok(Report::default());
    }
    let i = spec.stage(target, group)?;
    apply_checked_stage(&spec.stages[i])
}

/// `bind` for a caller that binds every thread it starts: `None`, and nothing applied, when the
/// file declares no stage there that a thread binds itself.
pub fn bind_declared(target: &str, group: &str) -> Result<Option<Report>> {
    let spec = Spec::load_env()?;
    let Some(i) = spec.find(target, group) else {
        return Ok(None);
    };
    let st = &spec.stages[i];
    if st.external || !st.matcher.is_empty() {
        return Ok(None);
    }
    apply_checked_stage(st).map(Some)
}

/// The state a deadline scope keeps to end: what the outer scope had.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scope {
    pub outer: i32,
    pub outer_job: i64,
    pub outer_left: Option<i64>,
    /// What was left of the deadline at the start, negative once past.
    pub left: Option<i64>,
}

pub fn scope_begin(age_ns: i64) -> Scope {
    here(|h| {
        let d = &mut h.dl;
        let mut s = Scope {
            outer: d.want,
            outer_job: d.job,
            outer_left: d.left,
            left: None,
        };
        d.open += 1;
        if d.priority == 0 {
            return s;
        }
        let left = d.limit_ns.saturating_sub(age_ns);
        if d.edf >= 0 {
            // CLOCK_MONOTONIC is the module's clock. A second BEGIN replaces the deadline of the
            // job the outer scope began.
            let mut b = edf::Begin {
                size: BEGIN_SIZE,
                deadline_ns: monotonic_ns().saturating_add(left).max(0),
                ..edf::Begin::default()
            };
            if ioctl_begin(d.edf, &mut b) {
                d.job = b.deadline_ns;
                s.left = Some(b.left_ns);
                d.left = s.left;
                return s;
            }
            d.leave_edf();
        }
        if d.place.is_some() {
            if d.start_in_table(monotonic_ns().saturating_add(left).max(0)) {
                s.left = Some(left);
                d.left = s.left;
                return s;
            }
            d.leave_table();
            count_fallback();
        }
        let was = d.level;
        // A step of 0 comes only from a hand-made stage; it ranks every frame at the top.
        let level = left.checked_div(d.step_ns).unwrap_or(0);
        d.want = i32::try_from(level.clamp(0, i64::from(DEADLINE_LEVELS - 1))).unwrap_or(0);
        d.move_to(d.want);
        // The kernel puts a thread that lowers itself first among its new equals, ahead of a frame
        // that was there before it.
        if d.level > was {
            // SAFETY: sched_yield has no preconditions.
            let _ = unsafe { libc::sched_yield() };
        }
        s.left = Some(left);
        d.left = s.left;
        s
    })
    .unwrap_or_default()
}

pub fn scope_end(s: &Scope) {
    let _ = here(|h| {
        let d = &mut h.dl;
        // A scope the parent opened, ending in a forked child: the child counts none of them.
        if d.open == 0 {
            return;
        }
        d.open -= 1;
        d.left = s.outer_left;
        if d.edf >= 0 {
            // Back to the outer scope's deadline; only the outermost ends the job.
            let ok = if s.outer_job >= 0 {
                let mut b = edf::Begin {
                    size: BEGIN_SIZE,
                    deadline_ns: s.outer_job,
                    ..edf::Begin::default()
                };
                ioctl_begin(d.edf, &mut b)
            } else {
                ioctl_none(d.edf, edf::END)
            };
            if ok {
                d.job = s.outer_job;
                return;
            }
            d.leave_edf();
        }
        if d.place.is_some() {
            if s.outer_job < 0 {
                d.job = -1;
                d.place.iter().for_each(Place::done);
                d.move_to(0);
                // Below the waiting priority another could start a job meanwhile: left to the next start.
                if d.level != 0 || d.place.as_ref().is_none_or(|p| p.end().is_ok()) {
                    return;
                }
            } else if d.start_in_table(s.outer_job) {
                return;
            }
            d.leave_table();
            count_fallback();
        }
        d.want = s.outer;
        d.move_to(s.outer);
    });
}

pub fn deadline_left() -> Option<i64> {
    here(|h| h.dl.left).flatten()
}

pub fn refused_raises(stage: &Stage) -> u64 {
    counts_of(&stage.spelled())
        .refused_raises
        .load(Ordering::Relaxed)
}

pub fn deadline_order_fallbacks() -> u64 {
    EDF_FALLBACKS.load(Ordering::Relaxed)
}

/// The older of two header stamps; 0 is no stamp, a header nobody filled.
pub fn oldest_stamp(oldest: Option<u64>, stamp: Option<u64>) -> Option<u64> {
    match stamp {
        None | Some(0) => oldest,
        Some(s) => match oldest {
            Some(o) if o < s => Some(o),
            _ => Some(s),
        },
    }
}

pub const FAR_DEADLINES: i64 = 10;

/// What a stamp scope opens: the age to open a deadline scope with, or none; and whether this is
/// the stage's first callback without a stamp. Counts the callback without one.
pub fn stamp_age(stamp_ns: Option<u64>, now_ns: i64) -> (Option<i64>, bool) {
    let Some(stamp) = stamp_ns else {
        let counts = here(|h| h.dl.counts.clone()).flatten();
        let first = counts.is_some_and(|c| c.unstamped.fetch_add(1, Ordering::Relaxed) == 0);
        return (None, first);
    };
    // Compared unsigned, so a stamp past the int64 range is ahead of now too.
    let now = u64::try_from(now_ns).unwrap_or(0);
    let age = if now > 0 && stamp < now {
        i64::try_from(now - stamp).unwrap_or(i64::MAX)
    } else {
        0
    };
    (Some(age), false)
}

/// After a stamp scope opened its deadline scope: counts it late when it began past the deadline,
/// and says whether it is the stage's first stamp `FAR_DEADLINES` deadlines old.
pub fn stamp_opened(age_ns: i64, left: Option<i64>) -> bool {
    let Some((counts, deadline_ns)) =
        here(|h| h.dl.counts.clone().map(|c| (c, h.dl.limit_ns))).flatten()
    else {
        return false;
    };
    if left.is_some_and(|l| l < 0) {
        counts.late.fetch_add(1, Ordering::Relaxed);
    }
    age_ns / FAR_DEADLINES > deadline_ns
        && !counts.far.load(Ordering::Relaxed)
        && !counts.far.swap(true, Ordering::Relaxed)
}

pub fn unstamped(stage: &Stage) -> u64 {
    counts_of(&stage.spelled())
        .unstamped
        .load(Ordering::Relaxed)
}

pub fn late(stage: &Stage) -> u64 {
    counts_of(&stage.spelled()).late.load(Ordering::Relaxed)
}

pub(crate) fn stuck(stage: &str) -> bool {
    counts_of(stage).stuck.load(Ordering::Relaxed)
}

pub(crate) fn held_by() -> BTreeMap<String, i32> {
    claims()
        .by_stage
        .iter()
        .filter(|(_, h)| !h.leaving)
        .map(|(k, h)| (k.clone(), h.tid))
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Binding {
    pub node: String,
    pub group: String,
    pub name: String,
    pub pid: i32,
    pub tid: i32,
}

/// `earlier`: the threads the process had when the stage was bound; none is a child of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeldStage {
    pub binding: Binding,
    pub earlier: Vec<Task>,
    /// The thread may not set itself and asks the daemon to.
    pub ask: bool,
}

/// Every stage a live record says a thread holds, this process's included.
pub fn held_stages() -> Vec<HeldStage> {
    record::read_live()
        .into_iter()
        .flat_map(|p| p.entries)
        .map(|e| HeldStage {
            binding: Binding {
                node: e.node,
                group: e.group,
                name: e.name,
                pid: e.pid,
                tid: e.tid,
            },
            earlier: e.earlier,
            ask: e.ask,
        })
        .collect()
}

pub fn bindings() -> Vec<Binding> {
    held_stages().into_iter().map(|h| h.binding).collect()
}

/// The daemon's record of `held`, threads of other processes. Empty, or why it was not written.
pub fn record_bindings(held: &[Binding]) -> String {
    let entries: Vec<record::Entry> = held
        .iter()
        .map(|b| record::Entry {
            node: b.node.clone(),
            group: b.group.clone(),
            name: b.name.clone(),
            pid: b.pid,
            tid: b.tid,
            tid_start: record::task_starttime(b.pid, b.tid),
            ask: false,
            earlier: Vec::new(),
        })
        .collect();
    record::publish(Writer::Daemon, &entries)
        .err()
        .unwrap_or_default()
}

pub fn daemon_dir() -> Result<String> {
    record::daemon_dir().map_err(|why| Error::failed(format!("capa: {why}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_stamp_skips_none_and_zero() {
        assert_eq!(oldest_stamp(None, Some(5)), Some(5));
        assert_eq!(oldest_stamp(Some(3), Some(5)), Some(3));
        assert_eq!(oldest_stamp(Some(7), Some(5)), Some(5));
        assert_eq!(oldest_stamp(Some(7), Some(0)), Some(7));
        assert_eq!(oldest_stamp(None, None), None);
    }

    #[test]
    fn a_scope_on_a_thread_without_a_deadline_does_nothing_but_count() {
        std::thread::spawn(|| {
            let s = scope_begin(1_000_000);
            assert_eq!(s.left, None);
            assert_eq!(here(|h| h.dl.open), Some(1));
            scope_end(&s);
            assert_eq!(here(|h| h.dl.open), Some(0));
            assert_eq!(deadline_left(), None);
        })
        .join()
        .expect("the thread ends");
    }

    /// Group threads binding at once, as a container's do: each takes its own stage and tries for
    /// one they all want, and exits while the others still bind. `scripts/sanitize.sh thread` runs
    /// it where this crate's locks are seen; the C++ sanitizer builds do not see them.
    #[test]
    fn threads_that_bind_at_once_hold_one_stage_each() {
        const THREADS: usize = 8;
        const ROUNDS: usize = 20;
        let stage = |name: String, deadline_ms: i64| Stage {
            node: "/bind_threads".to_owned(),
            name,
            deadline_ms,
            deadline_step_ns: 1_000_000,
            ..Stage::default()
        };
        let threads: Vec<_> = (0..THREADS)
            .map(|t| {
                std::thread::spawn(move || {
                    let me = rt::this_tid();
                    for round in 0..ROUNDS {
                        // With a deadline, the bind also takes the stage's counts and the device.
                        let deadline = if round % 2 == 0 { 40 } else { 0 };
                        let own = stage(format!("bind_threads_{t}"), deadline);
                        apply_checked_stage(&own).expect("nobody else holds this stage");
                        let s = scope_begin(0);
                        scope_end(&s);
                        match apply_checked_stage(&stage("bind_threads_all".to_owned(), 0)) {
                            Ok(_) => assert_eq!(held_by().get("bind_threads_all"), Some(&me)),
                            Err(e) => assert_eq!(e.kind, crate::ErrorKind::InvalidArgument, "{e}"),
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("a binding thread ends");
        }
        assert!(held_by().keys().all(|k| !k.starts_with("bind_threads")));
    }

    /// The wait status of a forked child that exits with what `f` returns, or by SIGALRM after 10 s.
    fn in_child(f: impl FnOnce() -> i32) -> i32 {
        // SAFETY: the child calls nothing but `f`, and ends by a signal if that blocks.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // SAFETY: no preconditions.
            unsafe { libc::alarm(10) };
            let code = f();
            // SAFETY: no preconditions.
            unsafe { libc::_exit(code) };
        }
        let mut status = 0;
        // SAFETY: `status` is valid for the call to fill.
        let got = unsafe { libc::waitpid(pid, &raw mut status, 0) };
        assert!(got > 0);
        status
    }

    #[test]
    fn a_child_forked_while_a_thread_reads_the_counts_can_read_them() {
        apply_checked_stage(&Stage {
            node: "/fork_counts".to_owned(),
            ..Stage::default()
        })
        .expect("nobody else holds this stage");
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _all = COUNTS.lock();
            tx.send(()).expect("the test waits");
            std::thread::sleep(Duration::from_millis(200));
        });
        rx.recv().expect("the thread holds the counts");
        let status = in_child(|| {
            let _ = counts_of("fork_counts");
            0
        });
        holder.join().expect("the holder ends");
        assert_eq!(status, 0, "the child waits for the counts");
    }

    #[test]
    fn a_scope_the_child_inherited_ends_without_opening_the_next_one_to_a_bind() {
        let stage = |node: &str| Stage {
            node: node.to_owned(),
            ..Stage::default()
        };
        apply_checked_stage(&stage("/fork_scope")).expect("nobody else holds this stage");
        let inherited = scope_begin(0);
        let status = in_child(|| {
            scope_end(&inherited);
            let own = scope_begin(0);
            let inside = apply_checked_stage(&stage("/fork_scope_child"));
            scope_end(&own);
            let after = apply_checked_stage(&stage("/fork_scope_child"));
            i32::from(inside.is_ok()) + 2 * i32::from(after.is_err())
        });
        scope_end(&inherited);
        assert!(libc::WIFEXITED(status), "the child ended by a signal");
        assert_eq!(
            libc::WEXITSTATUS(status),
            0,
            "1: a bind inside the child's scope was accepted, 2: one after it was refused"
        );
    }

    #[test]
    fn a_stamp_ages_against_now_and_never_below_zero() {
        assert_eq!(stamp_age(Some(10), 25), (Some(15), false));
        assert_eq!(stamp_age(Some(30), 25), (Some(0), false));
        assert_eq!(stamp_age(Some(u64::MAX), 25), (Some(0), false));
        assert_eq!(stamp_age(None, 25).0, None);
    }

    #[test]
    fn the_ioctl_numbers_are_the_linux_encoding() {
        assert_eq!(edf::END, 0xE703);
        assert_eq!(edf::UNREGISTER, 0xE704);
        assert_eq!(edf::REGISTER, 0x400C_E701);
        assert_eq!(edf::BEGIN, 0xC018_E702);
    }
}
