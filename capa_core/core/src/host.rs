//! Reading the host. Every path goes through `Fs`, so a test can hand preflight a snapshot of
//! another machine's /proc and /sys.

use crate::record::parse_number;
use std::fmt::Write as _;

pub struct Fs {
    root: String,
}

impl Fs {
    pub fn new(root: &str) -> Self {
        Self {
            root: root.to_owned(),
        }
    }

    pub fn path(&self, p: &str) -> String {
        format!("{}{p}", self.root)
    }

    pub fn read_bytes(&self, p: &str) -> Option<Vec<u8>> {
        std::fs::read(self.path(p)).ok()
    }

    pub fn read(&self, p: &str) -> Option<String> {
        self.read_bytes(p)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    /// The names in `dir`, sorted; empty when it cannot be read.
    pub fn list(&self, dir: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.path(dir)) else {
            return Vec::new();
        };
        let mut out: Vec<String> = entries
            .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
            .collect();
        out.sort();
        out
    }

    pub fn exists(&self, p: &str) -> bool {
        std::fs::metadata(self.path(p)).is_ok()
    }
}

pub type Cpus = Vec<u32>;

/// Trailing newlines, spaces and tabs off, and leading spaces and tabs.
pub fn trimmed(s: &str) -> String {
    s.trim_end_matches(['\n', ' ', '\t'])
        .trim_start_matches([' ', '\t'])
        .to_owned()
}

/// "0-3,8": stops at the first item that is not a number or a range of them.
pub fn parse_cpu_list(text: &str) -> Cpus {
    let mut out = Cpus::new();
    for item in trimmed(text).split(',') {
        let (first, last) = match item.split_once('-') {
            Some((a, b)) => (parse_number::<u32>(a), parse_number::<u32>(b)),
            None => (parse_number::<u32>(item), parse_number::<u32>(item)),
        };
        let (Some(first), Some(last)) = (first, last) else {
            break;
        };
        out.extend(first..=last);
    }
    out
}

/// "ff,ffffffff": 32-bit hex words, most significant first.
pub fn parse_cpu_mask(text: &str) -> Cpus {
    let hex: Vec<u8> = trimmed(text).bytes().filter(|&c| c != b',').collect();
    let mut out = Cpus::new();
    let mut bit = 0u32;
    for &c in hex.iter().rev() {
        let v = char::from(c).to_digit(16).unwrap_or(0);
        out.extend((0..4).filter(|b| (v >> b) & 1 != 0).map(|b| bit + b));
        bit = bit.wrapping_add(4);
    }
    out
}

pub fn contains(set: &[u32], cpu: u32) -> bool {
    set.contains(&cpu)
}

pub fn overlap(a: &[u32], b: &[u32]) -> bool {
    a.iter().any(|c| b.contains(c))
}

pub fn join(cpus: &[u32]) -> String {
    let items: Vec<String> = cpus.iter().map(u32::to_string).collect();
    items.join(",")
}

/// The value of a `key:` line, trimmed.
pub fn field(text: &str, key: &str) -> Option<String> {
    let needle = format!("{key}:");
    let mut from = 0;
    loop {
        let pos = from + text.get(from..)?.find(&needle)?;
        if pos == 0 || text.as_bytes()[pos - 1] == b'\n' {
            let begin = pos + needle.len();
            let end = text[begin..].find('\n').map_or(text.len(), |e| begin + e);
            return Some(trimmed(&text[begin..end]));
        }
        from = pos + 1;
    }
}

/// The value of `key=` on a boot line.
pub fn boot_param(cmdline: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=");
    let mut from = 0;
    loop {
        let pos = from + cmdline.get(from..)?.find(&needle)?;
        if pos == 0 || cmdline.as_bytes()[pos - 1] == b' ' {
            let start = pos + needle.len();
            let end = cmdline[start..]
                .find([' ', '\n'])
                .map_or(cmdline.len(), |e| start + e);
            return Some(cmdline[start..end].to_owned());
        }
        from = pos + 1;
    }
}

/// What `istream >> word` reads: runs between C `isspace` characters.
pub fn words(text: &str) -> Vec<String> {
    text.split([' ', '\t', '\n', '\x0b', '\x0c', '\r'])
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The first `most`, and how many there are when that is not all.
pub fn list_some(items: &[String], most: usize) -> String {
    let mut out = items
        .iter()
        .take(most)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > most {
        let _ = write!(out, ", ... ({} in all)", items.len());
    }
    out
}

/// The leading integer of `s` as `stoi` reads it, after spaces and an optional sign.
pub fn leading_i64(s: &str) -> Option<i64> {
    let s = s.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let n = digits.bytes().take_while(u8::is_ascii_digit).count();
    let v: i64 = digits[..n].parse().ok()?;
    Some(if neg { -v } else { v })
}

pub const SCHED_DEADLINE: i32 = 6;
const PF_KTHREAD: u64 = 0x0020_0000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Task {
    pub pid: i32,
    pub tid: i32,
    pub comm: String,
    pub policy: i32,
    pub rt_priority: i32,
    /// Field 18: the effective priority, PI boost included.
    pub prio: i32,
    pub minflt: u64,
    pub majflt: u64,
    pub kernel: bool,
    pub cpus: Cpus,
}

fn small(v: i64) -> Option<i32> {
    i32::try_from(v).ok()
}

fn unsigned(v: i64) -> Option<u64> {
    u64::try_from(v).ok()
}

pub fn task(fs: &Fs, pid: i32, tid: i32) -> Option<Task> {
    let dir = format!("/proc/{pid}/task/{tid}");
    let stat = fs.read(&format!("{dir}/stat"))?;
    let status = fs.read(&format!("{dir}/status"))?;
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close < open {
        return None;
    }
    let f = words(&stat[close + 1..]);
    if f.len() < 39 {
        return None;
    }
    Some(Task {
        pid,
        tid,
        comm: stat[open + 1..close].to_owned(),
        kernel: unsigned(leading_i64(&f[6])?)? & PF_KTHREAD != 0,
        minflt: unsigned(leading_i64(&f[7])?)?,
        majflt: unsigned(leading_i64(&f[9])?)?,
        prio: small(leading_i64(&f[15])?)?,
        rt_priority: small(leading_i64(&f[37])?)?,
        policy: small(leading_i64(&f[38])?)?,
        cpus: parse_cpu_list(&field(&status, "Cpus_allowed_list").unwrap_or_default()),
    })
}

/// Every process's first thread, or every thread of every process.
pub fn tasks(fs: &Fs, every_thread: bool) -> Vec<Task> {
    let mut out = Vec::new();
    for p in fs.list("/proc") {
        let Some(pid) = parse_number::<i32>(&p) else {
            continue;
        };
        let tids: Vec<i32> = if every_thread {
            fs.list(&format!("/proc/{p}/task"))
                .iter()
                .filter_map(|t| parse_number::<i32>(t))
                .collect()
        } else {
            vec![pid]
        };
        out.extend(tids.into_iter().filter_map(|tid| task(fs, pid, tid)));
    }
    out
}

/// The cgroup v2 directory of `pid` (0: this process) under /sys/fs/cgroup, or empty without a
/// v2 line.
pub fn cgroup_dir(fs: &Fs, pid: i32) -> String {
    let who = if pid == 0 {
        "self".to_owned()
    } else {
        pid.to_string()
    };
    let Some(text) = fs.read(&format!("/proc/{who}/cgroup")) else {
        return String::new();
    };
    for line in text.lines() {
        if let Some(rel) = line.strip_prefix("0::") {
            return format!("/sys/fs/cgroup{}", if rel == "/" { "" } else { rel });
        }
    }
    String::new()
}

/// `dir` and each parent up to /sys/fs/cgroup.
pub fn cgroup_chain(dir: &str) -> Vec<String> {
    const TOP: &str = "/sys/fs/cgroup";
    let mut out = Vec::new();
    let mut d = dir.to_owned();
    while d.len() >= TOP.len() {
        out.push(d.clone());
        if d == TOP {
            break;
        }
        match d.rfind('/') {
            Some(at) => d.truncate(at),
            None => break,
        }
    }
    out
}

pub fn isolated_cpus(fs: &Fs) -> Cpus {
    let mut out = parse_cpu_list(
        &fs.read("/sys/devices/system/cpu/isolated")
            .unwrap_or_default(),
    );
    for c in parse_cpu_list(
        &fs.read("/sys/fs/cgroup/cpuset.cpus.isolated")
            .unwrap_or_default(),
    ) {
        if !contains(&out, c) {
            out.push(c);
        }
    }
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cpu_list_reads_ranges_and_stops_at_garbage() {
        assert_eq!(parse_cpu_list("0-2,5\n"), vec![0, 1, 2, 5]);
        assert_eq!(parse_cpu_list("1,x,3"), vec![1]);
        assert_eq!(parse_cpu_list(""), Vec::<u32>::new());
        assert_eq!(parse_cpu_list("3-1"), Vec::<u32>::new());
    }

    #[test]
    fn a_cpu_mask_reads_words_least_significant_last() {
        assert_eq!(parse_cpu_mask("1,00000003\n"), vec![0, 1, 32]);
        assert_eq!(parse_cpu_mask("f0"), vec![4, 5, 6, 7]);
    }

    #[test]
    fn a_field_is_found_only_at_a_line_start() {
        let text = "XTgid:\t1\nTgid:\t42 \nPid:\t7";
        assert_eq!(field(text, "Tgid").as_deref(), Some("42"));
        assert_eq!(field(text, "Pid").as_deref(), Some("7"));
        assert_eq!(field(text, "Nope"), None);
    }

    #[test]
    fn a_boot_parameter_is_a_whole_word() {
        let line = "xrcu_nocbs=1 rcu_nocbs=2-3 quiet\n";
        assert_eq!(boot_param(line, "rcu_nocbs").as_deref(), Some("2-3"));
        assert_eq!(boot_param("audit=0", "audit").as_deref(), Some("0"));
        assert_eq!(boot_param("quiet", "audit"), None);
    }

    #[test]
    fn a_list_says_how_many_it_left_out() {
        let items: Vec<String> = ["a", "b", "c"].iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(list_some(&items, 2), "a, b, ... (3 in all)");
        assert_eq!(list_some(&items, 3), "a, b, c");
    }

    #[test]
    fn the_cgroup_chain_climbs_to_the_root() {
        assert_eq!(
            cgroup_chain("/sys/fs/cgroup/a/b"),
            vec!["/sys/fs/cgroup/a/b", "/sys/fs/cgroup/a", "/sys/fs/cgroup"]
        );
        assert!(cgroup_chain("").is_empty());
    }

    #[test]
    fn this_thread_reads_as_a_task() {
        let pid = i32::try_from(std::process::id()).expect("a pid fits");
        let t = task(&Fs::new(""), pid, pid).expect("this thread reads");
        assert!(!t.kernel);
        assert!(!t.cpus.is_empty());
    }
}
