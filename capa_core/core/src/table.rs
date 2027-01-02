//! The deadlines of the jobs on one cpu, in shared memory, for `order`. No lock: its threads touch it
//! only at the priority where they wait, and `SCHED_FIFO` lets none preempt another of its priority.
//! Each holds its slot's robust mutex, which the kernel marks when it dies, before its id is reused.

use crate::order::{self, Job};
use crate::sys;
use std::io;
use std::os::fd::AsRawFd;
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
    next_seq: AtomicU64,
    /// Set while a starter changes the others: left behind by one that died there.
    changing: AtomicI32,
    slots: [Slot; SLOTS],
}

// SAFETY: every field but the mutexes is atomic, and those are for sharing.
unsafe impl Sync for Shared {}

/// A mapped table. Never unmapped: the kernel reads a slot's mutex when its thread exits.
#[derive(Clone, Copy)]
pub struct Table(&'static Shared);

/// This thread's place in a table. Given up only by `leave`: a forked child drops its copy.
pub struct Place {
    table: Table,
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
        Ok(Self(unsafe { &*at.cast::<Shared>() }))
    }

    pub fn join(self, waiting: i32) -> io::Result<Place> {
        for (slot, s) in self.0.slots.iter().enumerate() {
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
    /// From the waiting priority: the thread then sets itself to the one returned.
    pub fn start(&self, deadline: i64) -> io::Result<i32> {
        let t = self.table.0;
        let own = &t.slots[self.slot];
        let (mut jobs, n) = self.others();
        let seq = if own.deadline.load(Relaxed) == NO_JOB {
            t.next_seq.fetch_add(1, Relaxed)
        } else {
            own.seq.load(Relaxed)
        };
        let trusted = t.changing.swap(1, Relaxed) == 0;
        let to = order::start(
            &mut jobs[..n],
            (deadline, seq),
            self.waiting,
            trusted,
            |i, p| change(&t.slots[i], p),
        )?;
        t.changing.store(0, Relaxed);
        own.seq.store(seq, Relaxed);
        own.priority.store(to, Relaxed);
        own.deadline.store(deadline, Relaxed);
        Ok(to)
    }

    /// Without `waits`, the thread not back at its waiting priority, the others stay where they are.
    pub fn end(&self, waits: bool) -> io::Result<()> {
        let t = self.table.0;
        t.slots[self.slot].deadline.store(NO_JOB, Relaxed);
        if !waits {
            return Ok(());
        }
        let (mut jobs, n) = self.others();
        if t.changing.swap(1, Relaxed) != 0 {
            return Ok(());
        }
        order::end(&mut jobs[..n], self.waiting, |i, p| change(&t.slots[i], p))?;
        t.changing.store(0, Relaxed);
        Ok(())
    }

    fn others(&self) -> ([Job; SLOTS], usize) {
        let mut jobs = [Job {
            slot: 0,
            priority: 0,
            deadline: 0,
            seq: 0,
        }; SLOTS];
        let mut n = 0;
        for (slot, s) in self.table.0.slots.iter().enumerate() {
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
        self.table.0.slots[self.slot]
            .deadline
            .store(NO_JOB, Relaxed);
        give(&self.table.0.slots[self.slot]);
    }
}

fn change(s: &Slot, priority: i32) -> io::Result<()> {
    set_priority(s.tid.load(Relaxed), priority)?;
    s.priority.store(priority, Relaxed);
    Ok(())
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
        let found = t.0.slots.iter().any(|s| {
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
                std::ptr::from_ref(t.0).cast_mut().cast(),
                size_of::<Shared>(),
            )
        };
        found
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh(name: &str) -> (Table, String) {
        let path = std::env::temp_dir().join(format!("capa_table_{}_{name}.1", sys::getpid()));
        let path = path.to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);
        (Table::open(&path).expect("a new file maps"), path)
    }

    fn jobs(t: Table) -> usize {
        let made = |s: &&Slot| s.made.load(Relaxed) == 1;
        t.0.slots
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
            assert_eq!(p.start(5).expect("nobody else to set"), 19);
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
            t.0.slots[p.slot].deadline.store(1, Relaxed);
            t.0.slots[p.slot].tid.store(1, Relaxed);
        });
        other.join().expect("the thread ends");
        assert_eq!(own.start(9).expect("the dead job is not set"), 19);
        assert_eq!(jobs(t), 1);
        own.end(true).expect("nobody else to set");
        assert_eq!(jobs(t), 0);
        own.leave();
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
