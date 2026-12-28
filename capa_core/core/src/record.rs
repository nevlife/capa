//! One OFD write-locked file per process; the kernel drops the lock at exit. Trust: docs/api.md 4.

use crate::sys;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::str::FromStr;
use std::sync::atomic::{AtomicI32, Ordering};

// Version 4 added `ask`. Version 3 records, from processes started before, still read.
const MAGIC: &str = "capa-record 4";
const MAGIC3: &str = "capa-record 3";
const MAX_RECORD: usize = 1 << 20;
const READ_TRIES: usize = 3;
// A bind record has a line per stage a thread of its writer holds, the daemon's a line per matched
// stage. Every reader reads /proc once per line on every pass, so a record with more lines is
// refused whole, and no writer makes one.
const MAX_ENTRIES: usize = 1024;

/// A thread: its tid and /proc/.../stat field 22.
pub type Task = (i32, u64);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub node: String,
    pub group: String,
    pub name: String,
    /// The thread's process: the writer for a bind, another for the daemon's stages.
    pub pid: i32,
    pub tid: i32,
    pub tid_start: u64,
    /// A bind without the permission, asking the daemon to set its thread.
    pub ask: bool,
    /// Threads the process already had when the stage was bound. None of them is a child of it.
    pub earlier: Vec<Task>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Process {
    pub pid: i32,
    pub entries: Vec<Entry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writer {
    Bind,
    Daemon,
}

/// A whole decimal number, or nothing: what C++ `std::from_chars` takes. No sign for an unsigned
/// type, no space, nothing after the digits.
pub fn parse_number<T: FromStr>(s: &str) -> Option<T> {
    if s.is_empty() || s.starts_with('+') {
        return None;
    }
    s.parse().ok()
}

fn env_or(name: &str, fallback: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => v,
        _ => fallback.to_owned(),
    }
}

// /dev/shm: always there, shared by every user, nothing to install.
fn dir_of(w: Writer) -> String {
    match w {
        Writer::Bind => env_or("CAPA_RUN_DIR", "/dev/shm"),
        Writer::Daemon => env_or("CAPA_DAEMON_DIR", "/run/capa"),
    }
}

fn read_file(f: &File) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut off = 0u64;
    loop {
        let n = f.read_at(&mut buf, off).ok()?;
        if n == 0 {
            return Some(out);
        }
        out.extend_from_slice(&buf[..n]);
        off += n as u64;
        if out.len() > MAX_RECORD {
            return None;
        }
    }
}

fn read_path(path: &str) -> Option<Vec<u8>> {
    read_file(&File::open(path).ok()?)
}

/// The leading digits of `s` as strtoull reads them: 0 without any, the largest value past it.
fn leading_u64(s: &str) -> u64 {
    let digits = s.bytes().take_while(u8::is_ascii_digit);
    digits.fold(0u64, |v, d| {
        v.checked_mul(10)
            .and_then(|v| v.checked_add(u64::from(d - b'0')))
            .unwrap_or(u64::MAX)
    })
}

// Field 22 of a stat line. comm (field 2) may hold spaces and parens, so count from its last ')'.
fn starttime_of(stat_path: &str) -> u64 {
    let Some(text) = read_path(stat_path) else {
        return 0;
    };
    let text = String::from_utf8_lossy(&text);
    let Some(close) = text.rfind(')') else {
        return 0;
    };
    // Fields 3 to 22 follow the ')'.
    text[close + 1..]
        .split_ascii_whitespace()
        .nth(19)
        .map_or(0, leading_u64)
}

/// The words of `s` after leading space as an istream reads two unsigned longs.
fn two_numbers(s: &str) -> Option<(u64, u64)> {
    let mut words = s.split_ascii_whitespace();
    let mut one = || -> Option<u64> {
        let w = words.next()?;
        let digits: String = w.chars().take_while(char::is_ascii_digit).collect();
        if digits.len() != w.len() {
            // The C++ reader stopped at the first non-digit and failed on the next number.
            return None;
        }
        digits.parse().ok()
    };
    Some((one()?, one()?))
}

fn effective_uid(pid: i32) -> Option<u32> {
    let status = read_path(&format!("/proc/{pid}/status"))?;
    let status = String::from_utf8_lossy(&status);
    let at = status.find("\nUid:")?;
    let (_, effective) = two_numbers(&status[at + 5..])?;
    u32::try_from(effective).ok()
}

// Catches a read in the middle of a rewrite. Who may write is settled by owner and directory.
fn fnv1a(s: &[u8]) -> u64 {
    s.iter().fold(14_695_981_039_346_656_037u64, |h, &c| {
        (h ^ u64::from(c)).wrapping_mul(1_099_511_628_211)
    })
}

fn hex(v: u64) -> String {
    format!("{v:016x}")
}

fn frame(body: &str) -> String {
    format!(
        "{MAGIC} {} {}\n{body}",
        body.len(),
        hex(fnv1a(body.as_bytes()))
    )
}

struct Framed {
    body: String,
    has_ask: bool,
}

/// The size and the checksum of a header line, as `istream >> size >> sum` reads them.
fn head_fields(head: &[u8]) -> Option<(usize, &[u8])> {
    let start = head.iter().position(|c| !c.is_ascii_whitespace())?;
    let rest = &head[start..];
    let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
    let size = std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()?;
    let rest = &rest[digits..];
    let start = rest.iter().position(|c| !c.is_ascii_whitespace())?;
    let rest = &rest[start..];
    let end = rest
        .iter()
        .position(u8::is_ascii_whitespace)
        .unwrap_or(rest.len());
    Some((size, &rest[..end]))
}

fn unframe(text: &[u8]) -> Option<Framed> {
    let nl = text.iter().position(|&c| c == b'\n')?;
    let v4 = text.starts_with(MAGIC.as_bytes());
    if !v4 && !text.starts_with(MAGIC3.as_bytes()) {
        return None;
    }
    let (size, sum) = head_fields(text.get(MAGIC.len()..nl)?)?;
    let body = &text[nl + 1..];
    if body.len() != size || sum != hex(fnv1a(body)).as_bytes() {
        return None;
    }
    Some(Framed {
        body: String::from_utf8_lossy(body).into_owned(),
        has_ask: v4,
    })
}

// Only the final names count; a creator locks the file before renaming it into place, so a
// record under its final name is never seen unlocked while its writer lives.
fn record_name(entry: &OsStr) -> Option<(i32, u64)> {
    let rest = entry.to_str()?.strip_prefix("capa.")?;
    let (pid, start) = rest.split_once('.')?;
    let pid = parse_number::<i32>(pid)?;
    let start = parse_number::<u64>(start)?;
    (pid > 0).then_some((pid, start))
}

pub fn bind_dir() -> String {
    dir_of(Writer::Bind)
}

pub fn record_pid(name: &OsStr) -> Option<i32> {
    record_name(name).map(|(pid, _)| pid)
}

// A regular file, not reached through a link, writable by its owner only. O_NONBLOCK so that a
// fifo under a record's name cannot stall the open.
fn open_record(dir: &File, name: &OsStr) -> Option<(File, fs::Metadata)> {
    let name = std::ffi::CString::new(name.as_bytes()).ok()?;
    let fd = sys::openat(
        dir.as_fd(),
        &name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    )
    .ok()?;
    let f = File::from(fd);
    let st = f.metadata().ok()?;
    (st.file_type().is_file() && st.mode() & 0o022 == 0).then_some((f, st))
}

fn earlier_field(tasks: &[Task]) -> String {
    if tasks.is_empty() {
        return "-".to_owned();
    }
    let items: Vec<String> = tasks.iter().map(|(t, s)| format!("{t}:{s}")).collect();
    items.join(",")
}

fn parse_earlier(field: &str) -> Vec<Task> {
    if field == "-" {
        return Vec::new();
    }
    field
        .split(',')
        .filter_map(|item| {
            let (tid, start) = item.split_once(':')?;
            Some((parse_number(tid)?, parse_number(start)?))
        })
        .collect()
}

fn parse_entries(body: &str, has_ask: bool) -> Vec<Entry> {
    // The fields before `earlier`, which takes the rest of the line and must not be empty.
    let fields = if has_ask { 7 } else { 6 };
    body.lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.splitn(fields + 1, '\t').collect();
            if cols.len() != fields + 1 || cols[fields].is_empty() {
                return None;
            }
            let ask = if has_ask { cols[6] } else { "0" };
            Some(Entry {
                node: cols[0].to_owned(),
                group: cols[1].to_owned(),
                name: cols[2].to_owned(),
                pid: parse_number(cols[3])?,
                tid: parse_number(cols[4])?,
                tid_start: parse_number(cols[5])?,
                ask: ask == "1",
                earlier: parse_earlier(cols[fields]),
            })
        })
        .collect()
}

fn open_dir(path: &str, nofollow: bool) -> io::Result<File> {
    let flags = libc::O_DIRECTORY | if nofollow { libc::O_NOFOLLOW } else { 0 };
    OpenOptions::new().read(true).custom_flags(flags).open(path)
}

fn read_dir(w: Writer, out: &mut Vec<Process>) {
    read_dir_at(&dir_of(w), w, out);
}

fn read_dir_at(path: &str, w: Writer, out: &mut Vec<Process>) {
    let Ok(dir) = open_dir(path, w == Writer::Daemon) else {
        return;
    };
    let Ok(dst) = dir.metadata() else {
        return;
    };
    if w == Writer::Daemon && dst.mode() & 0o022 != 0 {
        return;
    }
    let Some(names) = sys::names(dir.as_fd()) else {
        return;
    };
    for name in names {
        let Some((pid, start)) = record_name(&name) else {
            continue;
        };
        let Some((f, st)) = open_record(&dir, &name) else {
            continue;
        };
        let trusted = sys::write_locked(f.as_fd())
            && starttime_of(&format!("/proc/{pid}/stat")) == start
            && match w {
                Writer::Daemon => st.uid() == dst.uid(),
                Writer::Bind => effective_uid(pid) == Some(st.uid()),
            };
        let body = if trusted {
            (0..READ_TRIES).find_map(|_| read_file(&f).and_then(|t| unframe(&t)))
        } else {
            None
        };
        drop(f);
        let Some(body) = body else {
            continue;
        };
        if body.body.lines().nth(MAX_ENTRIES).is_some() {
            continue;
        }
        let entries = parse_entries(&body.body, body.has_ask)
            .into_iter()
            .filter(|en| w == Writer::Daemon || en.pid == pid)
            // The thread ended, or its tid now names another thread.
            .filter(|en| {
                en.pid > 0
                    && en.tid > 0
                    && en.tid_start != 0
                    && task_starttime(en.pid, en.tid) == en.tid_start
            })
            .collect();
        out.push(Process { pid, entries });
    }
}

// This user's records whose writer is gone. Other users' are theirs to sweep.
fn sweep_dead(d: &str) {
    let Ok(dir) = open_dir(d, false) else {
        return;
    };
    let Some(names) = sys::names(dir.as_fd()) else {
        return;
    };
    for name in names {
        if record_name(&name).is_none() {
            continue;
        }
        let Some((f, st)) = open_record(&dir, &name) else {
            continue;
        };
        let dead = st.uid() == sys::geteuid() && !sys::write_locked(f.as_fd());
        drop(f);
        if let (true, Ok(name)) = (dead, std::ffi::CString::new(name.as_bytes())) {
            sys::unlinkat(dir.as_fd(), &name);
        }
    }
}

// Readers trust the daemon's directory, so it must be this user's and writable by no one else.
// Created if missing, as systemd's RuntimeDirectory= would.
fn check_daemon_dir(d: &str) -> Result<(), String> {
    if let Err(e) = fs::DirBuilder::new().mode(0o755).create(d)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(format!("cannot create {d}: {}", sys::io_text(&e)));
    }
    let dir = open_dir(d, true).map_err(|e| format!("cannot open {d}: {}", sys::io_text(&e)))?;
    let ok = dir
        .metadata()
        .is_ok_and(|st| st.uid() == sys::geteuid() && st.mode() & 0o022 == 0);
    if !ok {
        return Err(format!(
            "{d} must belong to this user and be writable by no one else"
        ));
    }
    Ok(())
}

// The record of each writer, -1 before the first publish. Plain descriptors, so a forked child
// can drop them without a lock another thread may have held.
static RECORD: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];

fn slot(w: Writer) -> &'static AtomicI32 {
    &RECORD[match w {
        Writer::Bind => 0,
        Writer::Daemon => 1,
    }]
}

fn create(w: Writer) -> Result<i32, String> {
    let d = dir_of(w);
    if w == Writer::Daemon {
        check_daemon_dir(&d)?;
    }
    let (fd, tmp) = sys::mkostemp(&format!("{d}/.capa.creating.XXXXXX"))
        .map_err(|e| format!("cannot create a record in {d}: {}", sys::io_text(&e)))?;
    let f = File::from(fd);
    // Readable by the CLI and the daemon whatever the umask.
    let _ = f.set_permissions(fs::Permissions::from_mode(0o644));
    if let Err(e) = sys::write_lock(f.as_fd()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot lock {tmp}: {}", sys::io_text(&e)));
    }
    sweep_dead(&d);
    let final_name = format!(
        "{d}/capa.{}.{}",
        sys::getpid(),
        starttime_of("/proc/self/stat")
    );
    if let Err(e) = fs::rename(&tmp, &final_name) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot publish {final_name}: {}", sys::io_text(&e)));
    }
    let fd: OwnedFd = f.into();
    Ok(fd.into_raw_fd())
}

/// /proc/<pid>/task/<tid>/stat field 22, 0 when unreadable. Tells a thread from its tid's reuse.
pub fn task_starttime(pid: i32, tid: i32) -> u64 {
    starttime_of(&format!("/proc/{pid}/task/{tid}/stat"))
}

pub fn tasks_of(pid: i32) -> Vec<Task> {
    let Ok(dir) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    dir.filter_map(|e| {
        let tid = parse_number::<i32>(e.ok()?.file_name().to_str()?)?;
        let start = task_starttime(pid, tid);
        (start != 0).then_some((tid, start))
    })
    .collect()
}

/// Created if missing. An error, saying why, when it is not this user's alone.
pub fn daemon_dir() -> Result<String, String> {
    let d = dir_of(Writer::Daemon);
    check_daemon_dir(&d)?;
    Ok(d)
}

/// The first call creates the record and sweeps this user's dead ones. An error says why it failed.
pub fn publish(writer: Writer, entries: &[Entry]) -> Result<(), String> {
    if entries.len() > MAX_ENTRIES {
        return Err(format!(
            "{} entries are more than the {MAX_ENTRIES} a record holds",
            entries.len()
        ));
    }
    let mut fd = slot(writer).load(Ordering::Relaxed);
    if fd < 0 {
        fd = create(writer)?;
        slot(writer).store(fd, Ordering::Relaxed);
    }
    let mut body = String::new();
    for e in entries {
        let _ = writeln!(
            body,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            e.node,
            e.group,
            e.name,
            e.pid,
            e.tid,
            e.tid_start,
            if e.ask { "1" } else { "0" },
            earlier_field(&e.earlier)
        );
    }
    let text = frame(&body);
    // SAFETY: `fd` is the record this module opened and keeps open until a fork drops it; the
    // File is turned back into the raw descriptor below, so it is never closed here.
    let f = unsafe { File::from_raw_fd(fd) };
    let written = f.write_at(text.as_bytes(), 0);
    let wrote = match written {
        Ok(n) if n == text.len() => f.set_len(text.len() as u64),
        Ok(_) => Err(io::Error::from_raw_os_error(libc::EIO)),
        Err(e) => Err(e),
    };
    let _ = f.into_raw_fd();
    wrote.map_err(|e| format!("cannot write the record: {}", sys::io_text(&e)))
}

/// In a forked child: the records are the parent's, so drop them without touching the files.
pub fn forget_after_fork() {
    for s in &RECORD {
        let fd = s.swap(-1, Ordering::Relaxed);
        if fd >= 0 {
            // SAFETY: `fd` was this module's own descriptor, and the swap took it out of reach
            // of any other use.
            drop(unsafe { OwnedFd::from_raw_fd(fd) });
        }
    }
}

/// Only records a reader believes; entries whose thread is gone or recycled are left out.
pub fn read_live() -> Vec<Process> {
    let mut out = Vec::new();
    read_dir(Writer::Bind, &mut out);
    read_dir(Writer::Daemon, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_reads_back_what_was_framed() {
        let e = Entry {
            node: "/n".into(),
            group: "g".into(),
            name: String::new(),
            pid: 7,
            tid: 8,
            tid_start: 9,
            ask: true,
            earlier: vec![(1, 2), (3, 4)],
        };
        let body = format!(
            "{}\t{}\t{}\t7\t8\t9\t1\t{}\n",
            e.node,
            e.group,
            e.name,
            earlier_field(&e.earlier)
        );
        let text = frame(&body);
        let back = unframe(text.as_bytes()).expect("a framed record unframes");
        assert!(back.has_ask);
        assert_eq!(parse_entries(&back.body, true), vec![e]);
    }

    #[test]
    fn a_torn_or_foreign_record_is_refused() {
        let text = frame("a\tb\tc\t1\t2\t3\t0\t-\n");
        assert!(unframe(&text.as_bytes()[..text.len() - 1]).is_none());
        assert!(unframe(text.replace("capa-record 4", "capa-record 2").as_bytes()).is_none());
        let mut flipped = text.into_bytes();
        let last = flipped.len() - 2;
        flipped[last] = b'x';
        assert!(unframe(&flipped).is_none());
    }

    #[test]
    fn a_version_3_record_has_no_ask_column() {
        let body = "/n\t\t\t5\t6\t7\t1:2\n";
        let text = format!(
            "{MAGIC3} {} {}\n{body}",
            body.len(),
            hex(fnv1a(body.as_bytes()))
        );
        let back = unframe(text.as_bytes()).expect("a version 3 record reads");
        assert!(!back.has_ask);
        let entries = parse_entries(&back.body, false);
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].ask);
        assert_eq!(entries[0].earlier, vec![(1, 2)]);
    }

    #[test]
    fn a_line_short_of_fields_or_numbers_is_skipped() {
        assert!(parse_entries("/n\tg\t\t1\t2\t3\t0\t\n", true).is_empty());
        assert!(parse_entries("/n\tg\t\tx\t2\t3\t0\t-\n", true).is_empty());
        assert!(parse_entries("/n\tg\t\t1\t2\t3\n", true).is_empty());
        assert_eq!(
            parse_entries("/n\tg\t\t1\t2\t3\t0\t-\tmore\n", true)[0].earlier,
            vec![]
        );
    }

    #[test]
    fn only_final_record_names_count() {
        assert_eq!(record_name(OsStr::new("capa.12.34")), Some((12, 34)));
        for bad in [
            "capa.0.1",
            "capa.-1.1",
            "capa.+1.1",
            "capa.1.-1",
            "capa.1",
            ".capa.creating.x",
        ] {
            assert_eq!(record_name(OsStr::new(bad)), None, "{bad}");
        }
    }

    #[test]
    fn earlier_round_trips_and_skips_bad_items() {
        assert_eq!(earlier_field(&[]), "-");
        assert_eq!(parse_earlier("-"), vec![]);
        assert_eq!(parse_earlier("1:2,x,3:y,4:5"), vec![(1, 2), (4, 5)]);
    }

    #[test]
    fn this_threads_start_time_is_read() {
        let tid = i32::try_from(std::process::id()).expect("a pid fits");
        assert_ne!(task_starttime(tid, tid), 0);
        assert!(tasks_of(tid).iter().any(|&(t, _)| t == tid));
        assert_eq!(task_starttime(tid, -1), 0);
    }

    /// A record under this process's name in a directory of its own, locked as its writer keeps
    /// it: `dead` lines naming a thread that never was, then `live` lines naming this one.
    fn own_record(dir: &str, dead: usize, live: usize) -> File {
        let (pid, tid) = (sys::getpid(), crate::rt::this_tid());
        let gone = format!("/n\t\tn\t{pid}\t{tid}\t0\t0\t-\n").repeat(dead);
        let here = format!(
            "/n\t\tn\t{pid}\t{tid}\t{}\t0\t-\n",
            task_starttime(pid, tid)
        );
        let path = format!("{dir}/capa.{pid}.{}", starttime_of("/proc/self/stat"));
        fs::create_dir_all(dir).unwrap();
        fs::write(&path, frame(&(gone + &here.repeat(live)))).unwrap();
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        f.set_permissions(fs::Permissions::from_mode(0o644))
            .unwrap();
        sys::write_lock(f.as_fd()).unwrap();
        f
    }

    /// The lines are counted before any is looked up in /proc: lines of threads that are gone cost
    /// a reader the same.
    #[test]
    fn a_record_of_more_lines_than_a_record_holds_is_refused_whole() {
        let dir = std::env::temp_dir().join(format!("capa_record_{}", sys::getpid()));
        let dir = dir.to_str().unwrap();
        let mut read = Vec::new();
        for (dead, live) in [(0, MAX_ENTRIES), (0, MAX_ENTRIES + 1), (MAX_ENTRIES, 1)] {
            let held = own_record(dir, dead, live);
            let mut out = Vec::new();
            read_dir_at(dir, Writer::Bind, &mut out);
            drop(held);
            fs::remove_dir_all(dir).unwrap();
            read.push(out.iter().map(|p| p.entries.len()).collect::<Vec<_>>());
        }
        assert_eq!(read, [vec![MAX_ENTRIES], vec![], vec![]]);
    }

    #[test]
    fn a_writer_makes_no_record_of_more_lines_than_one_holds() {
        let e = parse_entries("/n\t\tn\t1\t1\t1\t0\t-\n", true).remove(0);
        let why = publish(Writer::Bind, &vec![e; MAX_ENTRIES + 1]).unwrap_err();
        assert!(why.contains("more than"), "{why}");
    }
}
