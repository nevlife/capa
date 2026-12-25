//! The few libc calls std does not wrap. Each unsafe block is one call on arguments it checks.

use std::ffi::{CStr, CString, OsString};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

pub fn errno_of(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

/// strerror(3)'s text, as the C++ core put it in messages: no " (os error N)".
pub fn strerror(code: i32) -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buf is writable for its length, which is passed; the XSI strerror_r writes a
    // NUL-terminated string within it.
    let r = unsafe { libc::strerror_r(code, buf.as_mut_ptr().cast(), buf.len()) };
    match CStr::from_bytes_until_nul(&buf) {
        Ok(s) if r == 0 || !s.is_empty() => s.to_string_lossy().into_owned(),
        _ => format!("Unknown error {code}"),
    }
}

pub fn io_text(e: &io::Error) -> String {
    strerror(errno_of(e))
}

pub fn cstring(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

pub fn openat(dir: BorrowedFd<'_>, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: `dir` is open for the call and `name` is NUL-terminated.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn unlinkat(dir: BorrowedFd<'_>, name: &CStr) {
    // SAFETY: `dir` is open for the call and `name` is NUL-terminated. A failure leaves the file,
    // which the next sweep sees again.
    let _ = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
}

// The lock constants are small values the kernel defines for this short field.
#[allow(clippy::cast_possible_truncation)]
const WRLCK: libc::c_short = libc::F_WRLCK as libc::c_short;
#[allow(clippy::cast_possible_truncation)]
const UNLCK: libc::c_short = libc::F_UNLCK as libc::c_short;
#[allow(clippy::cast_possible_truncation)]
const WHENCE_SET: libc::c_short = libc::SEEK_SET as libc::c_short;

fn whole_file_write_lock() -> libc::flock {
    // SAFETY: flock is plain integers, for which all zeroes is a valid value.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = WRLCK;
    fl.l_whence = WHENCE_SET;
    fl
}

/// Whether any open file description holds a write lock on the whole of `fd`'s file.
pub fn write_locked(fd: BorrowedFd<'_>) -> bool {
    let mut fl = whole_file_write_lock();
    // SAFETY: `fd` is open and `fl` is a flock the call reads and writes.
    let r = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_OFD_GETLK, &raw mut fl) };
    r == 0 && fl.l_type != UNLCK
}

pub fn write_lock(fd: BorrowedFd<'_>) -> io::Result<()> {
    let fl = whole_file_write_lock();
    // SAFETY: `fd` is open and `fl` is a flock the call reads.
    let r = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_OFD_SETLK, &raw const fl) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// mkostemp(3) on `template`, which ends in XXXXXX. Returns the file and its name.
pub fn mkostemp(template: &str) -> io::Result<(OwnedFd, String)> {
    let mut name = cstring(template)?.into_bytes_with_nul();
    // SAFETY: `name` is a writable NUL-terminated buffer that mkostemp fills in place.
    let fd = unsafe { libc::mkostemp(name.as_mut_ptr().cast(), libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: mkostemp returned a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    name.pop();
    Ok((fd, String::from_utf8_lossy(&name).into_owned()))
}

pub fn geteuid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

pub fn getpid() -> i32 {
    // SAFETY: getpid has no preconditions and cannot fail.
    unsafe { libc::getpid() }
}

/// The names in the directory `dir` is open on. Read through /proc, so the listing is of that
/// very directory and not of whatever its path names now.
pub fn names(dir: BorrowedFd<'_>) -> Option<Vec<OsString>> {
    let entries = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())).ok()?;
    Some(
        entries
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect(),
    )
}
