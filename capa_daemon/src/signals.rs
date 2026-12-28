//! SIGHUP, SIGTERM and SIGINT, taken synchronously: blocked before the first pass and waited for
//! between passes, so a signal never lands inside one.

#![allow(unsafe_code)]

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd};
use std::time::Duration;

pub enum Signal {
    Reload,
    Stop,
}

pub enum Wake {
    Timeout,
    Signal(Signal),
    Readable,
}

pub struct Signals {
    queue: File,
}

impl Signals {
    /// Block the three on this thread, before any other starts: an earlier one dies on SIGTERM.
    pub fn block() -> io::Result<Self> {
        // SAFETY: sigset_t is plain data, so all zeroes is a value; sigemptyset then defines it.
        let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
        // SAFETY: `set` is a live sigset_t, and the call writes only it.
        unsafe { libc::sigemptyset(&raw mut set) };
        for sig in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
            // SAFETY: as above, with a valid signal number.
            unsafe { libc::sigaddset(&raw mut set, sig) };
        }
        // SAFETY: `set` is initialised and outlives the call; a null old mask is allowed.
        let rc =
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut()) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        // SAFETY: `set` is initialised and the call keeps no pointer to it.
        let raw =
            unsafe { libc::signalfd(-1, &raw const set, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a descriptor just opened here and owned by nothing else.
        let queue = unsafe { File::from_raw_fd(raw) };
        Ok(Self { queue })
    }

    /// The next of the three within `timeout`, or `other` becoming readable; a signal first.
    pub fn wait(&self, timeout: Duration, other: Option<BorrowedFd<'_>>) -> io::Result<Wake> {
        let ts = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: libc::c_long::from(timeout.subsec_nanos()),
        };
        let mut fds = [
            self.queue.as_raw_fd(),
            other.map_or(-1, |fd| fd.as_raw_fd()),
        ]
        .map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        // SAFETY: two live pollfds and the count says so; `ts` is live; a null mask is allowed.
        let ready = unsafe { libc::ppoll(fds.as_mut_ptr(), 2, &raw const ts, std::ptr::null()) };
        if ready < 0 {
            let e = io::Error::last_os_error();
            return match e.kind() {
                io::ErrorKind::Interrupted => Ok(Wake::Timeout),
                _ => Err(e),
            };
        }
        if fds[0].revents != 0 {
            return self.take();
        }
        Ok(if fds[1].revents == 0 {
            Wake::Timeout
        } else {
            Wake::Readable
        })
    }

    fn take(&self) -> io::Result<Wake> {
        let mut info = [0_u8; size_of::<libc::signalfd_siginfo>()];
        (&self.queue).read_exact(&mut info)?;
        let [a, b, c, d, ..] = info; // ssi_signo, the first field
        Ok(match u32::from_ne_bytes([a, b, c, d]).cast_signed() {
            libc::SIGHUP => Wake::Signal(Signal::Reload),
            _ => Wake::Signal(Signal::Stop),
        })
    }
}
