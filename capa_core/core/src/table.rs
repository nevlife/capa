//! The deadlines of the jobs on one cpu, in shared memory, for `order`. No lock: its threads touch it
//! only at the priority where they wait, and `SCHED_FIFO` lets none preempt another of its priority.
//! Each holds its slot's robust mutex, which the kernel marks when it dies, before its id is reused.

use crate::order::{self, Job};
use crate::sys;
use std::io;
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU64, Ordering::Relaxed};

const SLOTS: usize = 64;
const NO_JOB: i64 = -1;

#[repr(C)]
struct Slot {
    alive: std::cell::UnsafeCell<libc::pthread_mutex_t>,
    /// 1 once `alive` is a mutex; the file starts as zeroes.
    made: AtomicI32,
    tid: AtomicI32,
    priority: AtomicI32,
    deadline: AtomicI64,
    seq: AtomicU64,
}

#[repr(C)]
struct Shared {
    /// The next number for a job or a change. Starts as 0, which `changing` takes for none.
    next: AtomicU64,
    /// The change under way: left behind by a thread that died in it.
    changing: AtomicU64,
    slots: [Slot; SLOTS],
}

// SAFETY: every field but the mutexes is atomic, and those are for sharing.
unsafe impl Sync for Shared {}

/// A mapped table. Never unmapped: the kernel reads a slot's mutex when its thread exits.
#[derive(Clone, Copy)]
pub struct Table {
    at: &'static Shared,
    file: RawFd,
}

type Change<'a> = dyn FnMut(usize, i32) -> Result<(), Stop> + 'a;

enum Stop {
    Overtaken,
    Refused(io::Error),
}

/// This thread's place in a table. Given up only by `leave`: a forked child drops its copy.
pub struct Place {
    pub table: Table,
    slot: usize,
    waiting: i32,
}

pub fn path(cpu: u32, priority: i32) -> io::Result<String> {
    let dir = match std::env::var("CAPA_EDF_DIR") {
        Ok(d) if !d.is_empty() => d,
        _ => "/dev/shm".to_owned(),
    };
    // Thread ids mean nothing across PID namespaces. The 1 is the layout's.
    let ns = std::fs::metadata("/proc/self/ns/pid")?.ino();
    Ok(format!(
        "{dir}/capa_edf.1.{}.{cpu}.{priority}.{ns}",
        sys::geteuid()
    ))
}

impl Table {
    pub fn open(path: &str) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let m = file.metadata()?;
        if !m.is_file() || m.uid() != sys::geteuid() || m.mode() & 0o077 != 0 {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        let size = size_of::<Shared>();
        let len = libc::off_t::try_from(size).map_err(io::Error::other)?;
        // Allocates the pages too, so a full /dev/shm refuses here and not with a SIGBUS later.
        // SAFETY: an open descriptor and plain integers.
        let err = unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, len) };
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err));
        }
        // SAFETY: a new mapping of `size` bytes the file has.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                file.as_raw_fd(),
                0,
            )
        };
        if at == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: page-aligned, of Shared's size, never unmapped, and any bytes are valid atomics.
        let at = unsafe { &*at.cast::<Shared>() };
        let _ = at.next.compare_exchange(0, 1, Relaxed, Relaxed);
        let file = file.into_raw_fd();
        Ok(Self { at, file })
    }

    /// Whether the file was removed, as systemd-logind does when its user logs out (RemoveIPC): threads
    /// that bind from then on are in another.
    pub fn gone(self) -> bool {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `st` is writable for the result.
        let ok = unsafe { libc::fstat(self.file, st.as_mut_ptr()) } == 0;
        // SAFETY: read only where fstat has filled it.
        ok && unsafe { st.assume_init_ref() }.st_nlink == 0
    }

    pub fn join(self, waiting: i32) -> io::Result<Place> {
        for (slot, s) in self.at.slots.iter().enumerate() {
            if s.made.load(Relaxed) == 0 {
                make(s)?;
                s.made.store(1, Relaxed);
            }
            if !take(s) {
                continue;
            }
            s.deadline.store(NO_JOB, Relaxed);
            s.priority.store(waiting, Relaxed);
            s.tid.store(crate::rt::this_tid(), Relaxed);
            return Ok(Place {
                table: self,
                slot,
                waiting,
            });
        }
        Err(io::Error::from_raw_os_error(libc::ENOSPC))
    }
}

fn make(s: &Slot) -> io::Result<()> {
    let check = |err| match err {
        0 => Ok(()),
        e => Err(io::Error::from_raw_os_error(e)),
    };
    let mut attr = std::mem::MaybeUninit::<libc::pthread_mutexattr_t>::uninit();
    let a = attr.as_mut_ptr();
    // SAFETY: `a` is writable for the attributes.
    check(unsafe { libc::pthread_mutexattr_init(a) })?;
    // SAFETY: `a` was initialised above, here and below.
    check(unsafe { libc::pthread_mutexattr_setpshared(a, libc::PTHREAD_PROCESS_SHARED) })?;
    // SAFETY: as above.
    check(unsafe { libc::pthread_mutexattr_setrobust(a, libc::PTHREAD_MUTEX_ROBUST) })?;
    // SAFETY: nobody uses the mutex before `made` is set.
    check(unsafe { libc::pthread_mutex_init(s.alive.get(), a) })
}

/// Takes the slot's mutex unless a living thread holds it.
fn take(s: &Slot) -> bool {
    // SAFETY: `made` says the mutex is one.
    match unsafe { libc::pthread_mutex_trylock(s.alive.get()) } {
        0 => true,
        libc::EOWNERDEAD => {
            // SAFETY: this thread has just taken it.
            unsafe { libc::pthread_mutex_consistent(s.alive.get()) == 0 }
        }
        _ => false,
    }
}

fn give(s: &Slot) {
    // SAFETY: only its holder gives it. It fails for none that holds it.
    let _ = unsafe { libc::pthread_mutex_unlock(s.alive.get()) };
}

impl Place {
    /// From the waiting priority: the thread then sets itself to `priority()`.
    pub fn start(&self, deadline: i64) -> io::Result<()> {
        self.start_by(deadline, set_priority)
    }

    fn start_by(
        &self,
        deadline: i64,
        set: impl FnMut(i32, i32) -> io::Result<()>,
    ) -> io::Result<()> {
        let t = self.table.at;
        let own = &t.slots[self.slot];
        let seq = if own.deadline.load(Relaxed) == NO_JOB {
            t.next.fetch_add(1, Relaxed)
        } else {
            own.seq.load(Relaxed)
        };
        self.arrange(set, |jobs, trusted, set| {
            let to = order::start(jobs, (deadline, seq), self.waiting, trusted, set)?;
            own.seq.store(seq, Relaxed);
            own.priority.store(to, Relaxed);
            own.deadline.store(deadline, Relaxed);
            Ok(())
        })
    }

    pub fn priority(&self) -> i32 {
        self.table.at.slots[self.slot].priority.load(Relaxed)
    }

    /// The thread's work is over; `end`, from the waiting priority, then moves the others up.
    pub fn done(&self) {
        let own = &self.table.at.slots[self.slot];
        own.deadline.store(NO_JOB, Relaxed);
    }

    pub fn end(&self) -> io::Result<()> {
        self.end_by(set_priority)
    }

    fn end_by(&self, set: impl FnMut(i32, i32) -> io::Result<()>) -> io::Result<()> {
        self.arrange(set, |jobs, trusted, set| {
            order::end(jobs, self.waiting, trusted, set)
        })
    }

    /// Runs `plan` until no other thread changed the table meanwhile, which takes a SIGSTOP of this one.
    fn arrange(
        &self,
        mut set: impl FnMut(i32, i32) -> io::Result<()>,
        plan: impl Fn(&mut [Job], bool, &mut Change) -> Result<(), Stop>,
    ) -> io::Result<()> {
        let t = self.table.at;
        let me = t.next.fetch_add(1, Relaxed);
        let mut trusted = true;
        loop {
            // Not 0: one that died or is stopped among its changes.
            trusted &= t.changing.swap(me, Relaxed) == 0;
            let (mut jobs, n) = self.others();
            let all = plan(&mut jobs[..n], trusted, &mut |slot, to| {
                if t.changing.load(Relaxed) != me {
                    return Err(Stop::Overtaken);
                }
                let s = &t.slots[slot];
                s.priority.store(to, Relaxed);
                set(s.tid.load(Relaxed), to).map_err(Stop::Refused)
            });
            match all {
                Err(Stop::Refused(e)) => return Err(e),
                Ok(()) if t.changing.compare_exchange(me, 0, Relaxed, Relaxed).is_ok() => {
                    return Ok(());
                }
                _ => trusted = false,
            }
        }
    }

    fn others(&self) -> ([Job; SLOTS], usize) {
        let mut jobs = [Job {
            slot: 0,
            priority: 0,
            deadline: 0,
            seq: 0,
        }; SLOTS];
        let mut n = 0;
        for (slot, s) in self.table.at.slots.iter().enumerate() {
            let at = s.deadline.load(Relaxed);
            if slot == self.slot || at == NO_JOB || s.made.load(Relaxed) == 0 {
                continue;
            }
            if take(s) {
                s.deadline.store(NO_JOB, Relaxed);
                give(s);
                continue;
            }
            jobs[n] = Job {
                slot,
                priority: s.priority.load(Relaxed),
                deadline: at,
                seq: s.seq.load(Relaxed),
            };
            n += 1;
        }
        (jobs, n)
    }

    pub fn leave(self) {
        self.table.at.slots[self.slot]
            .deadline
            .store(NO_JOB, Relaxed);
        give(&self.table.at.slots[self.slot]);
    }
}

fn set_priority(tid: i32, priority: i32) -> io::Result<()> {
    let param = libc::sched_param {
        sched_priority: priority,
    };
    // SAFETY: `param` is a valid sched_param for the call.
    if unsafe { libc::sched_setparam(tid, &raw const param) } == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        // Gone since the look above, or no longer a real-time thread: not in the order either way.
        Some(libc::ESRCH | libc::EINVAL) => Ok(()),
        _ => Err(err),
    }
}

/// Whether a living thread of another PID namespace is in a table for the same cpu and priority.
pub fn divided(path: &str) -> bool {
    let Some((dir, name)) = path.rsplit_once('/') else {
        return false;
    };
    let Some((same, _)) = name.rsplit_once('.') else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n != name && n.rsplit_once('.').is_some_and(|(s, _)| s == same))
        .any(|n| occupied(&format!("{dir}/{n}")))
}

fn occupied(path: &str) -> bool {
    Table::open(path).is_ok_and(|t| {
        let found = t.at.slots.iter().any(|s| {
            if s.made.load(Relaxed) == 0 {
                return false;
            }
            let free = take(s);
            if free {
                give(s);
            }
            !free
        });
        // SAFETY: mapped by open() just now, and this thread holds none of its mutexes.
        let _ = unsafe {
            libc::munmap(
                std::ptr::from_ref(t.at).cast_mut().cast(),
                size_of::<Shared>(),
            )
        };
        // SAFETY: as above, and nobody else has the descriptor.
        let _ = unsafe { libc::close(t.file) };
        found
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order::tests::Cpu;
    use std::cell::{Cell, RefCell};

    fn fresh(name: &str) -> (Table, String) {
        let path = std::env::temp_dir().join(format!("capa_table_{}_{name}.1", sys::getpid()));
        let path = path.to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);
        (Table::open(&path).expect("a new file maps"), path)
    }

    fn jobs(t: Table) -> usize {
        let made = |s: &&Slot| s.made.load(Relaxed) == 1;
        t.at.slots
            .iter()
            .filter(made)
            .filter(|s| s.deadline.load(Relaxed) != NO_JOB)
            .count()
    }

    #[test]
    fn the_slot_of_a_thread_that_died_is_taken_again() {
        let (t, path) = fresh("died");
        std::thread::spawn(move || {
            let p = t.join(20).expect("a free slot");
            p.start(5).expect("nobody else to set");
            assert_eq!(p.priority(), 19);
        })
        .join()
        .expect("the thread ends");
        assert_eq!(jobs(t), 1);
        let p = t.join(20).expect("a free slot");
        assert_eq!((p.slot, jobs(t)), (0, 0));
        p.leave();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_start_drops_the_dead_jobs_without_setting_them() {
        let (t, path) = fresh("drops");
        let own = t.join(20).expect("a free slot");
        let other = std::thread::spawn(move || {
            let p = t.join(20).expect("a free slot");
            t.at.slots[p.slot].deadline.store(1, Relaxed);
            t.at.slots[p.slot].tid.store(1, Relaxed);
        });
        other.join().expect("the thread ends");
        own.start(9).expect("the dead job is not set");
        assert_eq!(own.priority(), 19);
        assert_eq!(jobs(t), 1);
        own.done();
        own.end().expect("nobody else to set");
        assert_eq!(jobs(t), 0);
        own.leave();
        let _ = std::fs::remove_file(path);
    }

    struct Node {
        place: Place,
        busy: Cell<bool>,
    }

    /// Ends the node's job or starts one.
    fn turn(node: &Node, due: i64, cpu: &RefCell<Cpu>, mut stopped: impl FnMut(bool)) {
        cpu.borrow_mut().set(node.place.slot, 20);
        let set = |tid: i32, to: i32| {
            let slot = usize::try_from(tid).expect("a slot");
            stopped(false);
            cpu.borrow_mut().set(slot, to);
            stopped(true);
            Ok(())
        };
        if node.busy.replace(!node.busy.get()) {
            node.place.done();
            node.place.end_by(set).expect("set never fails");
        } else {
            node.place.start_by(due, set).expect("set never fails");
            let to = node.place.priority();
            cpu.borrow_mut().set(node.place.slot, to);
        }
    }

    #[test]
    fn a_thread_stopped_among_its_changes_does_not_go_on_with_an_old_order() {
        let (t, path) = fresh("stopped");
        let nodes: Vec<Node> = (0..7)
            .map(|k| {
                let place = t.join(20).expect("a free slot");
                t.at.slots[place.slot].tid.store(k, Relaxed);
                let busy = false.into();
                Node { place, busy }
            })
            .collect();
        let cpu = RefCell::new(Cpu::default());
        let mut rng = 0x9E37_79B9_u64;
        let mut below = |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng % n
        };
        let mut stops = 0;
        for step in 0..4000 {
            let who = usize::try_from(below(7)).expect("small");
            let due = i64::try_from(below(9)).expect("small");
            // Around one of its calls the thread is stopped, and the others go on.
            let mut left = below(14);
            let mut set_late = false;
            turn(&nodes[who], due, &cpu, |returns| {
                left = left.wrapping_sub(1);
                if left == 0 {
                    stops += 1;
                    set_late = !returns;
                    let others = nodes.iter().filter(|n| n.place.slot != who);
                    for n in others.filter(|_| below(2) == 0).collect::<Vec<_>>() {
                        let due = i64::try_from(below(9)).expect("small");
                        turn(n, due, &cpu, |_| ());
                    }
                }
            });
            let mut jobs: Vec<_> = nodes.iter().filter(|n| n.busy.get()).collect();
            jobs.sort_by_key(|n| {
                let s = &t.at.slots[n.place.slot];
                (s.deadline.load(Relaxed), s.seq.load(Relaxed))
            });
            let jobs: Vec<usize> = jobs.iter().map(|n| n.place.slot).collect();
            let mut cpu = cpu.borrow_mut();
            let mut runs = cpu.order();
            runs.retain(|slot| jobs.contains(slot));
            assert_eq!(runs, jobs, "step {step}");
            let waits = |n: &&Node| !n.busy.get() && cpu.at.get(&n.place.slot) != Some(&20);
            let low: Vec<_> = nodes.iter().filter(waits).map(|n| n.place.slot).collect();
            // One set that late may have ended meanwhile, and waits there until its next start.
            assert!(
                set_late || low.iter().all(|s| !cpu.at.contains_key(s)),
                "step {step}"
            );
            let differ = |w: &[usize]| cpu.at[&w[0]] > cpu.at[&w[1]];
            assert!(jobs.windows(2).take(4).all(differ), "step {step}");
            for s in low {
                cpu.set(s, 20);
            }
        }
        assert!(stops > 200);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_table_whose_file_was_removed_is_gone() {
        let (t, path) = fresh("gone");
        assert!(!t.gone());
        std::fs::remove_file(&path).expect("its file");
        let (new, _) = fresh("gone");
        assert!(t.gone() && !new.gone());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_living_thread_of_another_namespaces_table_is_seen() {
        let (t, path) = fresh("divided");
        let other = path.replace(".1", ".2");
        assert!(!divided(&other));
        let p = t.join(20).expect("a free slot");
        assert!(divided(&other));
        assert!(!divided(&path), "its own table is no other");
        p.leave();
        assert!(!divided(&other));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn every_slot_is_held_once_and_a_file_of_others_is_refused() {
        let (t, path) = fresh("full");
        let all: Vec<_> = (0..SLOTS)
            .map(|_| t.join(20).expect("a free slot"))
            .collect();
        let full = t.join(20).err().and_then(|e| e.raw_os_error());
        assert_eq!(full, Some(libc::ENOSPC));
        all.into_iter().for_each(Place::leave);
        let open = std::os::unix::fs::PermissionsExt::from_mode(0o666);
        std::fs::set_permissions(&path, open).expect("its own file");
        assert!(Table::open(&path).is_err(), "anyone may write it");
        let _ = std::fs::remove_file(path);
    }
}
