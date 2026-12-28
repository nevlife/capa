//! inotify on the bind records: an event says when to read them, never what is in them.

#![allow(unsafe_code)]

use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::time::{Duration, Instant};

use crate::capa;
use crate::signals::{Signal, Signals, Wake};

/// The least time the events are left unread: other files change where the records are.
pub const GAP: Duration = Duration::from_millis(100);
const HEAD: usize = 16; // wd, mask, cookie and the length of the name after them
/// A drain that has read this many times is behind whoever writes; it stops and reports a change.
const DRAIN_READS: usize = 64;

pub const LOST: &str = "a changed record waits for the interval";

/// How long the events are left unread after work (a pass, or events read) that took `spent`.
/// Any user can change a file there, so what the events bring takes a tenth of the time at most.
pub fn hold_after(spent: Duration) -> Duration {
    GAP.max(spent.saturating_mul(9))
}

pub enum Woke {
    Interval,
    Signal(Signal),
    Changed(Instant), // the events that said so were read from this instant on
}

pub fn sleep(
    signals: &Signals,
    changes: &mut Option<RecordEvents>,
    interval: Duration,
    spent: Duration,
) -> io::Result<Woke> {
    let ended = Instant::now();
    let mut held = (ended, hold_after(spent));
    loop {
        let left = interval.saturating_sub(ended.elapsed());
        let hold = held.1.saturating_sub(held.0.elapsed());
        let watched = changes.as_ref().filter(|_| hold.is_zero());
        let timeout = if changes.is_none() || watched.is_some() {
            left
        } else {
            left.min(hold)
        };
        // Also with nothing left of the interval: a signal that waits is taken before a pass.
        match signals.wait(timeout, watched.map(RecordEvents::fd))? {
            Wake::Timeout if left.is_zero() => return Ok(Woke::Interval),
            Wake::Timeout => {}
            Wake::Signal(s) => return Ok(Woke::Signal(s)),
            Wake::Readable => {
                let since = Instant::now();
                match watched.map(RecordEvents::drain) {
                    Some(Ok(true)) => return Ok(Woke::Changed(since)),
                    Some(Ok(false)) | None => held = (Instant::now(), hold_after(since.elapsed())),
                    Some(Err(e)) => {
                        eprintln!("capad: record events lost ({e}), {LOST}");
                        *changes = None;
                    }
                }
            }
        }
    }
}

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

pub struct RecordEvents {
    queue: File,
}

impl RecordEvents {
    /// Fails where the user's inotify limits are used up; the daemon then keeps to its interval.
    pub fn open(dir: &str) -> io::Result<Self> {
        let path = CString::new(dir).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: plain arguments; the return value is checked before use.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a descriptor just opened here and owned by nothing else.
        let queue = unsafe { File::from_raw_fd(raw) };
        // SAFETY: `path` is a live C string, and the call keeps no pointer to it.
        let wd = unsafe {
            libc::inotify_add_watch(raw, path.as_ptr(), libc::IN_MOVED_TO | libc::IN_MODIFY)
        };
        if wd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { queue })
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.queue.as_fd()
    }

    /// Empty the queue: whether another process's record changed or events were lost. Err: no watch.
    pub fn drain(&self) -> io::Result<bool> {
        let mut changed = false;
        let mut buf = [0_u8; 4096];
        for _ in 0..DRAIN_READS {
            let n = match (&self.queue).read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(changed),
                Err(e) => return Err(e),
            };
            let mut at = 0;
            while let (Some(mask), Some(len)) =
                (u32_at(&buf[..n], at + 4), u32_at(&buf[..n], at + 12))
            {
                let name = buf[..n]
                    .get(at + HEAD..at + HEAD + len as usize)
                    .unwrap_or_default();
                at += HEAD + len as usize;
                if mask & libc::IN_IGNORED != 0 {
                    return Err(io::Error::from(io::ErrorKind::NotFound));
                }
                let name = name.split(|&b| b == 0).next().unwrap_or_default();
                // The daemon's own record changes every pass, wherever its directory is.
                changed |= mask & libc::IN_Q_OVERFLOW != 0
                    || capa::record_pid(OsStr::from_bytes(name))
                        .is_some_and(|pid| pid.cast_unsigned() != std::process::id());
            }
        }
        Ok(true)
    }
}
