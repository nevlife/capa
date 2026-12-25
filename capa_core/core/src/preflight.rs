//! What the host does to a thread that asks for these options, and to the chain file as a whole.

use crate::host::{
    Cpus, Fs, SCHED_DEADLINE, Task, boot_param, cgroup_chain, cgroup_dir, contains, field,
    isolated_cpus, join, list_some, overlap, parse_cpu_list, parse_cpu_mask, tasks, trimmed, words,
};
use crate::record::{self, parse_number};
use crate::types::{Children, Kind, Options, Policy, Report, Spec, Stage, Strictness, Verdict};
use std::collections::{BTreeMap, BTreeSet};

fn cpu_word(c: u32) -> String {
    format!("cpu{c}")
}

fn sysfs_cpu(c: u32, rest: &str) -> String {
    format!("/sys/devices/system/cpu/cpu{c}/{rest}")
}

fn number(text: Option<&str>, otherwise: i64) -> i64 {
    text.and_then(|t| parse_number::<i64>(&trimmed(t)))
        .unwrap_or(otherwise)
}

fn read_number(fs: &Fs, path: &str, otherwise: i64) -> i64 {
    number(fs.read(path).as_deref(), otherwise)
}

/// "always [madvise] never" -> "madvise"
fn bracketed(text: &str) -> String {
    let Some(open) = text.find('[') else {
        return trimmed(text);
    };
    match text[open..].find(']') {
        Some(close) => text[open + 1..open + close].to_owned(),
        None => trimmed(text),
    }
}

fn parenthesized(text: &str) -> String {
    let Some(open) = text.find('(') else {
        return String::new();
    };
    match text[open..].find(')') {
        Some(close) => text[open + 1..open + close].to_owned(),
        None => String::new(),
    }
}

fn preempt_rt(fs: &Fs) -> bool {
    fs.read("/sys/kernel/realtime")
        .is_some_and(|r| trimmed(&r) == "1")
        || fs
            .read("/proc/version")
            .is_some_and(|v| v.contains("PREEMPT_RT"))
}

fn kernel_version(fs: &Fs) -> (i32, i32) {
    let w = words(&fs.read("/proc/version").unwrap_or_default());
    let Some(release) = w.get(2) else {
        return (0, 0);
    };
    let Some(dot) = release.find('.') else {
        return (parse_number(release).unwrap_or(0), 0);
    };
    let rest = &release[dot + 1..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    (
        parse_number(&release[..dot]).unwrap_or(0),
        parse_number(&rest[..end]).unwrap_or(0),
    )
}

fn proc_dir(tid: i32) -> String {
    if tid == 0 {
        "/proc/self".to_owned()
    } else {
        format!("/proc/{tid}")
    }
}

fn online(fs: &Fs) -> Cpus {
    parse_cpu_list(
        &fs.read("/sys/devices/system/cpu/online")
            .unwrap_or_default(),
    )
}

/// Comm is 15 bytes at most for a user process.
fn running(procs: &[Task], comm: &str) -> bool {
    let short = &comm.as_bytes()[..comm.len().min(15)];
    procs
        .iter()
        .any(|t| !t.kernel && t.comm.as_bytes() == short)
}

fn layers(fs: &Fs) -> String {
    let mut out = Vec::new();
    let status = fs.read("/proc/self/status").unwrap_or_default();
    let mode = field(&status, "Seccomp").unwrap_or_else(|| "0".to_owned());
    if mode != "0" {
        out.push(format!(
            "seccomp mode {mode} with {} filter(s) (systemd RestrictRealtime=yes refuses RT this \
             way)",
            field(&status, "Seccomp_filters").unwrap_or_else(|| "?".to_owned())
        ));
    }
    let label = trimmed(&fs.read("/proc/self/attr/current").unwrap_or_default());
    if !label.is_empty() && label != "unconfined" {
        out.push(format!("LSM label {label}"));
    }
    for line in fs.read("/proc/self/mountinfo").unwrap_or_default().lines() {
        let Some(at) = line.find(" - proc ") else {
            continue;
        };
        if let Some(hide) = line[at..].find("hidepid=").map(|h| at + h) {
            let end = line[hide..]
                .find([',', ' '])
                .map_or(line.len(), |e| hide + e);
            out.push(format!("/proc mounted with {}", &line[hide..end]));
        }
    }
    list_some(&out, out.len())
}

/// Seccomp, LSM label and hidepid of this process: what can refuse an RT request besides
/// permission. Empty when none applies.
pub fn blocking_layers(fs: &Fs) -> String {
    layers(fs)
}

fn hex_u64(s: &str) -> u64 {
    // strtoull(s, nullptr, 16): leading hex digits, 0 without any.
    let digits: String = s
        .trim_start()
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect();
    u64::from_str_radix(&digits, 16).unwrap_or(if digits.is_empty() { 0 } else { u64::MAX })
}

fn permission(rep: &mut Report, fs: &Fs, opts: &Options) {
    let status = fs.read("/proc/self/status");
    let cap_eff = status.as_deref().and_then(|s| field(s, "CapEff"));
    let limits = fs.read("/proc/self/limits").unwrap_or_default();
    let mut soft = "unreadable".to_owned();
    let mut covers = false;
    for line in limits.lines() {
        if !line.starts_with("Max realtime priority") {
            continue;
        }
        let w = words(line);
        if let Some(s) = w.get(3) {
            soft.clone_from(s);
        }
        covers = soft == "unlimited" || number(Some(&soft), 0) >= i64::from(opts.priority);
    }
    if cap_eff
        .as_deref()
        .is_some_and(|c| (hex_u64(c) >> 23) & 1 != 0)
    {
        rep.add(
            "policy-permission",
            Verdict::Ok,
            "CAP_SYS_NICE is in CapEff",
        );
    } else if covers {
        rep.add(
            "policy-permission",
            Verdict::Ok,
            format!(
                "RLIMIT_RTPRIO soft limit {soft} covers requested {}",
                opts.priority
            ),
        );
    } else if cap_eff.is_none() {
        rep.add(
            "policy-permission",
            Verdict::Unknown,
            "cannot read CapEff from /proc/self/status",
        );
    } else {
        let blocking = layers(fs);
        rep.add(
            "policy-permission",
            Verdict::Fail,
            format!(
                "no CAP_SYS_NICE and RLIMIT_RTPRIO soft limit {soft} < requested {}: raise the \
                 rtprio ulimit (LimitRTPRIO=, limits.conf) or grant CAP_SYS_NICE{}",
                opts.priority,
                if blocking.is_empty() {
                    String::new()
                } else {
                    format!("; also in the way: {blocking}")
                }
            ),
        );
    }
}

const AT_SECURE: u64 = 23;

fn secure_exec(rep: &mut Report, fs: &Fs, tid: i32) {
    let Some(auxv) = fs.read_bytes(&format!("{}/auxv", proc_dir(tid))) else {
        rep.add(
            "secure-exec",
            Verdict::Unknown,
            format!("cannot read {}/auxv", proc_dir(tid)),
        );
        return;
    };
    let word = |b: &[u8]| {
        let mut w = [0u8; 8];
        w.copy_from_slice(b);
        u64::from_ne_bytes(w)
    };
    for pair in auxv.as_chunks::<16>().0 {
        if word(&pair[..8]) == AT_SECURE && word(&pair[8..]) != 0 {
            rep.add(
                "secure-exec",
                Verdict::Warn,
                "the process runs secure-exec (file capabilities or setuid), so ld.so dropped \
                 LD_PRELOAD and LD_LIBRARY_PATH: preloaded tracers are silently gone. Grant RT \
                 with RLIMIT_RTPRIO (LimitRTPRIO=, limits.conf) rather than setcap cap_sys_nice",
            );
            return;
        }
    }
    rep.add(
        "secure-exec",
        Verdict::Ok,
        "not secure-exec: LD_PRELOAD is honored",
    );
}

fn read_at(f: &std::fs::File, buf: &mut [u8], at: u64) -> bool {
    use std::os::unix::fs::FileExt;
    f.read_exact_at(buf, at).is_ok()
}

fn u16_at(b: &[u8], at: usize) -> u64 {
    u64::from(u16::from_ne_bytes([b[at], b[at + 1]]))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut w = [0u8; 8];
    w.copy_from_slice(&b[at..at + 8]);
    u64::from_ne_bytes(w)
}

// ELF64 constants (elf.h).
const PT_DYNAMIC: u32 = 2;
const DT_NULL: u64 = 0;
const DT_BIND_NOW: u64 = 24;
const DT_FLAGS: u64 = 30;
const DT_FLAGS_1: u64 = 0x6fff_fffb;
const DF_BIND_NOW: u64 = 0x8;
const DF_1_NOW: u64 = 0x1;

/// Whether an object resolves its symbols at load; one that cannot be read is not judged lazy.
fn elf_binds_now(file: &str) -> bool {
    let Ok(f) = std::fs::File::open(file) else {
        return true;
    };
    let mut eh = [0u8; 64];
    if !read_at(&f, &mut eh, 0) || &eh[..4] != b"\x7fELF" || eh[4] != 2 {
        return true;
    }
    let phoff = u64_at(&eh, 32);
    let phnum = u16_at(&eh, 56);
    let mut now = true;
    for i in 0..phnum {
        let mut ph = [0u8; 56];
        if !read_at(&f, &mut ph, phoff.wrapping_add(i * 56))
            || u32::from_ne_bytes([ph[0], ph[1], ph[2], ph[3]]) != PT_DYNAMIC
        {
            continue;
        }
        now = false;
        let offset = u64_at(&ph, 8);
        let filesz = u64_at(&ph, 32);
        let mut off = 0u64;
        while off + 16 <= filesz {
            let mut d = [0u8; 16];
            if !read_at(&f, &mut d, offset.wrapping_add(off)) {
                break;
            }
            let (tag, val) = (u64_at(&d, 0), u64_at(&d, 8));
            if tag == DT_NULL {
                break;
            }
            now = now
                || tag == DT_BIND_NOW
                || (tag == DT_FLAGS && val & DF_BIND_NOW != 0)
                || (tag == DT_FLAGS_1 && val & DF_1_NOW != 0);
            off += 16;
        }
    }
    now
}

fn bind_now(rep: &mut Report, fs: &Fs, tid: i32) {
    let environ = fs.read_bytes(&format!("{}/environ", proc_dir(tid)));
    let maps = fs.read(&format!("{}/maps", proc_dir(tid)));
    let (Some(environ), Some(maps)) = (environ, maps) else {
        rep.add(
            "bind-now",
            Verdict::Unknown,
            format!("cannot read {}/environ and maps", proc_dir(tid)),
        );
        return;
    };
    if environ
        .split(|&c| c == 0)
        .any(|v| v.starts_with(b"LD_BIND_NOW=") && v.len() > 12)
    {
        rep.add(
            "bind-now",
            Verdict::Ok,
            "LD_BIND_NOW is set: every symbol resolves at load",
        );
        return;
    }
    let objects: BTreeSet<&str> = maps
        .lines()
        .filter_map(|l| l.find(" /").map(|at| &l[at + 1..]))
        .collect();
    let lazy: Vec<String> = objects
        .into_iter()
        .filter(|o| !elf_binds_now(&fs.path(o)))
        .map(|o| o[o.rfind('/').map_or(0, |s| s + 1)..].to_owned())
        .collect();
    if lazy.is_empty() {
        rep.add(
            "bind-now",
            Verdict::Ok,
            "every mapped object is linked with BIND_NOW",
        );
        return;
    }
    rep.add(
        "bind-now",
        Verdict::Info,
        format!(
            "{} mapped object(s) bind lazily ({}): the first call through each PLT entry runs \
             the dynamic linker on the RT path. Set LD_BIND_NOW=1 or link with -z now",
            lazy.len(),
            list_some(&lazy, 3)
        ),
    );
}

fn rt_throttle(rep: &mut Report, fs: &Fs, opts: &Options) {
    let Some(runtime) = fs.read("/proc/sys/kernel/sched_rt_runtime_us") else {
        rep.add(
            "rt-throttle",
            Verdict::Unknown,
            "cannot read /proc/sys/kernel/sched_rt_runtime_us",
        );
        return;
    };
    let cpus = if opts.cpus.is_empty() {
        online(fs)
    } else {
        opts.cpus.clone()
    };
    let fair_known = fs.exists("/sys/kernel/debug/sched/fair_server");
    let mut served = Vec::new();
    for c in cpus {
        let d = format!("/sys/kernel/debug/sched/fair_server/{}", cpu_word(c));
        let run = read_number(fs, &format!("{d}/runtime"), 0);
        if run > 0 {
            served.push(format!(
                "{} {} ms per {} ms",
                cpu_word(c),
                run / 1_000_000,
                read_number(fs, &format!("{d}/period"), 0) / 1_000_000
            ));
        }
    }
    let (major, minor) = kernel_version(fs);
    let has_fair_server = major > 6 || (major == 6 && minor >= 12);
    let fair = if !served.is_empty() {
        format!(
            "the fair deadline server still takes {} from RT tasks whenever SCHED_OTHER tasks \
             starve there",
            list_some(&served, 3)
        )
    } else if fair_known || !has_fair_server {
        String::new()
    } else {
        "the fair deadline server (6.12+) is in debugfs, which this user cannot read (root only, \
         or lockdown)"
            .to_owned()
    };
    let rt_us = number(Some(&runtime), 0);
    if rt_us >= 0 {
        rep.add(
            "rt-throttle",
            Verdict::Warn,
            format!(
                "sched_rt_runtime_us={rt_us} of period {}: the kernel takes the CPU from RT tasks \
                 for the rest of every period, so a busy RT thread is preempted regardless of \
                 priority; hard RT wants sched_rt_runtime_us=-1{}",
                trimmed(
                    &fs.read("/proc/sys/kernel/sched_rt_period_us")
                        .unwrap_or_else(|| "1000000".to_owned())
                ),
                if fair.is_empty() {
                    String::new()
                } else {
                    format!("; {fair}")
                }
            ),
        );
    } else if !served.is_empty() {
        rep.add(
            "rt-throttle",
            Verdict::Warn,
            format!(
                "sched_rt_runtime_us=-1, but {fair}. Set its runtime to 0 in debugfs for the \
                 stage cpus once nothing there needs it"
            ),
        );
    } else if !fair.is_empty() {
        rep.add(
            "rt-throttle",
            Verdict::Unknown,
            format!("sched_rt_runtime_us=-1, but {fair}"),
        );
    } else {
        rep.add(
            "rt-throttle",
            Verdict::Ok,
            "sched_rt_runtime_us=-1 and no fair server runtime",
        );
    }
}

fn priority_order(rep: &mut Report, opts: &Options, control: i32) {
    if control <= 0 {
        rep.add(
            "priority-order",
            Verdict::Unknown,
            "control loop priority not declared; pass it to preflight() so transport can be \
             checked to stay strictly below it",
        );
    } else if opts.priority < control {
        rep.add(
            "priority-order",
            Verdict::Ok,
            format!(
                "transport {} stays below control loop {control}",
                opts.priority
            ),
        );
    } else {
        rep.add(
            "priority-order",
            Verdict::Fail,
            format!(
                "transport priority {} >= control loop {control}: transport must never preempt \
                 or starve control; set it strictly lower",
                opts.priority
            ),
        );
    }
}

fn priority_band(rep: &mut Report, opts: &Options) {
    if opts.priority == 99 {
        rep.add(
            "priority-band",
            Verdict::Info,
            "priority 99 is where the kernel's own watchdog and stopper work runs; a stage there \
             delays them. Use 80..89 for main RT tasks and 85..94 for the IRQ threads that feed \
             them",
        );
    } else {
        rep.add(
            "priority-band",
            Verdict::Ok,
            format!("priority {}", opts.priority),
        );
    }
}

fn cpu_online(rep: &mut Report, fs: &Fs, opts: &Options) {
    let Some(text) = fs.read("/sys/devices/system/cpu/online") else {
        rep.add(
            "cpu-online",
            Verdict::Unknown,
            "cannot read /sys/devices/system/cpu/online",
        );
        return;
    };
    let on = parse_cpu_list(&text);
    let off: Cpus = opts
        .cpus
        .iter()
        .copied()
        .filter(|&c| !contains(&on, c))
        .collect();
    if off.is_empty() {
        rep.add("cpu-online", Verdict::Ok, "requested cpus online");
    } else {
        rep.add(
            "cpu-online",
            Verdict::Fail,
            format!("cpu {} not online (online: {})", join(&off), trimmed(&text)),
        );
    }
}

fn cpu_isolation(rep: &mut Report, fs: &Fs, opts: &Options) {
    let boot = fs.read("/sys/devices/system/cpu/isolated");
    let part = fs.read("/sys/fs/cgroup/cpuset.cpus.isolated");
    if boot.is_none() && part.is_none() {
        rep.add(
            "cpu-isolation",
            Verdict::Unknown,
            "cannot read /sys/devices/system/cpu/isolated",
        );
        return;
    }
    let isolated = isolated_cpus(fs);
    let shared: Cpus = opts
        .cpus
        .iter()
        .copied()
        .filter(|&c| !contains(&isolated, c))
        .collect();
    let sources = format!(
        "isolcpus: {}, isolated cpuset partitions: {}, nohz_full: {}",
        trimmed(boot.as_deref().unwrap_or("?")),
        trimmed(part.as_deref().unwrap_or("none")),
        trimmed(
            &fs.read("/sys/devices/system/cpu/nohz_full")
                .unwrap_or_else(|| "?".to_owned())
        )
    );
    if shared.is_empty() {
        rep.add(
            "cpu-isolation",
            Verdict::Ok,
            format!("requested cpus are isolated ({sources})"),
        );
    } else {
        rep.add(
            "cpu-isolation",
            Verdict::Warn,
            format!(
                "cpu {} not isolated: pinning removes migration but the core still runs other \
                 tasks; isolate with isolcpus/nohz_full or an isolated cpuset partition \
                 ({sources})",
                join(&shared)
            ),
        );
    }
}

fn cpuset(rep: &mut Report, fs: &Fs, tid: i32, opts: &Options) {
    let dir = cgroup_dir(fs, tid);
    if dir.is_empty() {
        rep.add(
            "cpuset",
            Verdict::Unknown,
            format!(
                "no cgroup v2 line in {}/cgroup (a cgroup v1 or hybrid host)",
                proc_dir(tid)
            ),
        );
        return;
    }
    let mut effective = None;
    let mut where_ = String::new();
    let mut invalid = Vec::new();
    for d in cgroup_chain(&dir) {
        if effective.is_none() {
            effective = fs.read(&format!("{d}/cpuset.cpus.effective"));
            where_.clone_from(&d);
        }
        if let Some(p) = fs.read(&format!("{d}/cpuset.cpus.partition"))
            && p.contains("invalid")
        {
            invalid.push(format!("{d}: {}", trimmed(&p)));
        }
    }
    let Some(effective) = effective else {
        rep.add(
            "cpuset",
            Verdict::Unknown,
            format!("no cpuset.cpus.effective above {dir}"),
        );
        return;
    };
    let allowed = parse_cpu_list(&effective);
    let outside: Cpus = opts
        .cpus
        .iter()
        .copied()
        .filter(|&c| !contains(&allowed, c))
        .collect();
    if !outside.is_empty() {
        rep.add(
            "cpuset",
            Verdict::Fail,
            format!(
                "cpu {} is outside cpuset.cpus.effective {} of {where_} (a container, or systemd \
                 AllowedCPUs): the kernel narrows the mask",
                join(&outside),
                trimmed(&effective)
            ),
        );
    } else if !invalid.is_empty() {
        rep.add(
            "cpuset",
            Verdict::Warn,
            format!(
                "an invalid cpuset partition does not isolate what it names: {}. Re-run \
                 preflight after any partition change: kernels before 7.0 let kthreads into a \
                 partition made at run time",
                list_some(&invalid, 3)
            ),
        );
    } else {
        rep.add(
            "cpuset",
            Verdict::Ok,
            format!(
                "requested cpus within cpuset.cpus.effective {} of {where_}",
                trimmed(&effective)
            ),
        );
    }
}

fn cpu_governor(rep: &mut Report, fs: &Fs, opts: &Options) {
    let mut slow = Vec::new();
    let mut missing = false;
    for &c in &opts.cpus {
        match fs.read(&sysfs_cpu(c, "cpufreq/scaling_governor")) {
            None => missing = true,
            Some(g) if trimmed(&g) != "performance" => {
                slow.push(format!("{}={}", cpu_word(c), trimmed(&g)));
            }
            Some(_) => {}
        }
    }
    if !slow.is_empty() {
        rep.add(
            "cpu-governor",
            Verdict::Warn,
            format!(
                "{}: frequency ramp adds wakeup latency; set performance on RT cores",
                list_some(&slow, 4)
            ),
        );
    } else if missing {
        rep.add(
            "cpu-governor",
            Verdict::Unknown,
            "no cpufreq on a requested cpu (VM or fixed clock)",
        );
    } else {
        rep.add(
            "cpu-governor",
            Verdict::Ok,
            "governor performance on requested cpus",
        );
    }
}

fn cpufreq(rep: &mut Report, fs: &Fs, opts: &Options) {
    let mut facts = Vec::new();
    let mut slow = false;
    for &c in &opts.cpus {
        let Some(driver) = fs.read(&sysfs_cpu(c, "cpufreq/scaling_driver")) else {
            continue;
        };
        let epp = fs.read(&sysfs_cpu(c, "cpufreq/energy_performance_preference"));
        let min = read_number(fs, &sysfs_cpu(c, "cpufreq/scaling_min_freq"), 0);
        let max = read_number(fs, &sysfs_cpu(c, "cpufreq/cpuinfo_max_freq"), 0);
        let or_q = |p: &str| trimmed(&fs.read(&sysfs_cpu(c, p)).unwrap_or_else(|| "?".to_owned()));
        facts.push(format!(
            "{} {}{}, min {} of {} MHz, policy cpus {}, transition {} ns",
            cpu_word(c),
            trimmed(&driver),
            epp.as_deref()
                .map_or(String::new(), |e| format!(" EPP {}", trimmed(e))),
            min / 1000,
            max / 1000,
            or_q("cpufreq/related_cpus"),
            or_q("cpufreq/cpuinfo_transition_latency")
        ));
        if epp.as_deref().is_some_and(|e| trimmed(e) != "performance") {
            slow = true;
        }
    }
    if facts.is_empty() {
        rep.add(
            "cpufreq",
            Verdict::Unknown,
            "no cpufreq on the requested cpus",
        );
        return;
    }
    let turbo = match (
        fs.read("/sys/devices/system/cpu/intel_pstate/no_turbo"),
        fs.read("/sys/devices/system/cpu/cpufreq/boost"),
    ) {
        (Some(n), _) if trimmed(&n) == "1" => "; turbo off",
        (Some(_), _) => "; turbo on",
        (None, Some(b)) if trimmed(&b) == "1" => "; boost on",
        (None, Some(_)) => "; boost off",
        (None, None) => "",
    };
    if slow {
        rep.add(
            "cpufreq",
            Verdict::Warn,
            format!(
                "energy_performance_preference is not performance on {}: in active intel_pstate \
                 or amd-pstate mode EPP, not the governor, decides how fast the clock ramps \
                 ({}{turbo})",
                join(&opts.cpus),
                list_some(&facts, 2)
            ),
        );
    } else {
        rep.add(
            "cpufreq",
            Verdict::Ok,
            format!("{}{turbo}", list_some(&facts, 2)),
        );
    }
}

fn rcu_offload(rep: &mut Report, fs: &Fs, opts: &Options) {
    let Some(cmdline) = fs.read("/proc/cmdline") else {
        rep.add("rcu-offload", Verdict::Unknown, "cannot read /proc/cmdline");
        return;
    };
    let nocbs = boot_param(&cmdline, "rcu_nocbs");
    let offloaded = nocbs.as_deref().map(parse_cpu_list).unwrap_or_default();
    let nohz = parse_cpu_list(
        &fs.read("/sys/devices/system/cpu/nohz_full")
            .unwrap_or_default(),
    );
    let onboard: Cpus = opts
        .cpus
        .iter()
        .copied()
        .filter(|&c| !contains(&offloaded, c) && !contains(&nohz, c))
        .collect();
    if onboard.is_empty() {
        rep.add(
            "rcu-offload",
            Verdict::Ok,
            "requested cpus offload RCU callbacks",
        );
        return;
    }
    rep.add(
        "rcu-offload",
        Verdict::Warn,
        format!(
            "cpu {} runs its own RCU callbacks: deferred kernel frees fire on the RT core at times \
             nothing bounds. Add rcu_nocbs (or nohz_full, which implies it) for these cpus \
             (rcu_nocbs: {})",
            join(&onboard),
            nocbs.as_deref().unwrap_or("unset")
        ),
    );
}

/// The handler's name is a subdirectory of /proc/irq/<n>.
fn irq_name(fs: &Fs, irq: &str) -> String {
    fs.list(&format!("/proc/irq/{irq}"))
        .into_iter()
        .find(|e| fs.exists(&format!("/proc/irq/{irq}/{e}/.")))
        .unwrap_or_default()
}

fn irq_affinity(rep: &mut Report, fs: &Fs, opts: &Options) {
    let irqs = fs.list("/proc/irq");
    if irqs.is_empty() {
        rep.add("irq-affinity", Verdict::Unknown, "cannot read /proc/irq");
        return;
    }
    let mut named = Vec::new();
    let mut bare = Vec::new();
    let mut managed = Vec::new();
    let debugfs = fs.exists("/sys/kernel/debug/irq/irqs");
    for irq in &irqs {
        if !irq.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let dir = format!("/proc/irq/{irq}");
        let mut list = fs.read(&format!("{dir}/effective_affinity_list"));
        if list.as_deref().is_none_or(|l| trimmed(l).is_empty()) {
            list = fs.read(&format!("{dir}/smp_affinity_list"));
        }
        if !list
            .as_deref()
            .is_some_and(|l| overlap(&opts.cpus, &parse_cpu_list(l)))
        {
            continue;
        }
        let name = irq_name(fs, irq);
        let what = if name.is_empty() {
            format!("irq {irq}")
        } else {
            format!("irq {irq} {name}")
        };
        if fs
            .read(&format!("/sys/kernel/debug/irq/irqs/{irq}"))
            .is_some_and(|s| s.contains("AFFINITY_MANAGED"))
        {
            managed.push(what.clone());
        }
        if name.is_empty() {
            bare.push(what);
        } else {
            named.push(what);
        }
    }
    named.extend(bare);
    if named.is_empty() {
        rep.add(
            "irq-affinity",
            Verdict::Ok,
            "no interrupt is routed to the requested cpus",
        );
    } else {
        rep.add(
            "irq-affinity",
            Verdict::Warn,
            format!(
                "{} interrupt(s) can land on the requested cpus ({}): a handler preempts every \
                 task on its cpu regardless of RT priority. Steer them away with \
                 /proc/irq/<n>/smp_affinity_list, confirm with effective_affinity_list, and put \
                 them back when the chain stops; a write can fail with EIO (no set_affinity in \
                 the chip) or ENOSPC (x86 vectors used up)",
                named.len(),
                list_some(&named, 3)
            ),
        );
    }
    if !managed.is_empty() {
        rep.add(
            "irq-managed",
            Verdict::Warn,
            format!(
                "{}: managed interrupts cannot be moved from user space; boot with \
                 isolcpus=managed_irq,<cpus> to keep them off",
                list_some(&managed, 3)
            ),
        );
    } else if debugfs || named.is_empty() {
        rep.add(
            "irq-managed",
            Verdict::Ok,
            "no managed interrupt on the requested cpus",
        );
    } else {
        rep.add(
            "irq-managed",
            Verdict::Unknown,
            "which interrupts are managed is in debugfs (irq/irqs), which this user cannot read",
        );
    }
}

fn irq_default(rep: &mut Report, fs: &Fs, opts: &Options) {
    let Some(mask) = fs.read("/proc/irq/default_smp_affinity") else {
        rep.add(
            "irq-default-affinity",
            Verdict::Unknown,
            "cannot read /proc/irq/default_smp_affinity",
        );
        return;
    };
    let set = parse_cpu_mask(&mask);
    let hit: Cpus = opts
        .cpus
        .iter()
        .copied()
        .filter(|&c| contains(&set, c))
        .collect();
    if hit.is_empty() {
        rep.add(
            "irq-default-affinity",
            Verdict::Ok,
            "interrupts set up later avoid the requested cpus",
        );
    } else {
        rep.add(
            "irq-default-affinity",
            Verdict::Warn,
            format!(
                "/proc/irq/default_smp_affinity {} includes cpu {}: an interrupt set up later (a \
                 hotplugged USB camera) starts there",
                trimmed(&mask),
                join(&hit)
            ),
        );
    }
}

fn irqbalance(rep: &mut Report, procs: &[Task]) {
    if running(procs, "irqbalance") {
        rep.add(
            "irqbalance",
            Verdict::Warn,
            "irqbalance runs and rewrites interrupt affinity about every 10 s, undoing manual \
             steering; ban the stage cpus with IRQBALANCE_BANNED_CPULIST or stop it",
        );
    } else {
        rep.add("irqbalance", Verdict::Ok, "irqbalance is not running");
    }
}

fn cpu_idle(rep: &mut Report, fs: &Fs, opts: &Options) {
    let mut deep = Vec::new();
    let mut any = false;
    for &c in &opts.cpus {
        let qos_text = trimmed(
            &fs.read(&sysfs_cpu(c, "power/pm_qos_resume_latency_us"))
                .unwrap_or_else(|| "0".to_owned()),
        );
        let polls_only = qos_text == "n/a";
        let qos = if polls_only {
            0
        } else {
            number(Some(&qos_text), 0)
        };
        for s in fs.list(&sysfs_cpu(c, "cpuidle")) {
            if !s.starts_with("state") {
                continue;
            }
            any = true;
            let d = sysfs_cpu(c, &format!("cpuidle/{s}/"));
            let latency = read_number(fs, &format!("{d}latency"), 0);
            let off = read_number(fs, &format!("{d}disable"), 0) != 0;
            let allowed = !polls_only && (qos == 0 || latency <= qos);
            if !off && allowed && latency > 50 {
                deep.push(format!(
                    "{} {} (exit {latency} us)",
                    cpu_word(c),
                    trimmed(&fs.read(&format!("{d}name")).unwrap_or_else(|| s.clone()))
                ));
            }
        }
    }
    if !any {
        rep.add(
            "cpu-idle",
            Verdict::Unknown,
            "no cpuidle states on the requested cpus",
        );
    } else if deep.is_empty() {
        rep.add(
            "cpu-idle",
            Verdict::Ok,
            "no enabled idle state exits slower than 50 us",
        );
    } else {
        rep.add(
            "cpu-idle",
            Verdict::Warn,
            format!(
                "idle states deeper than 50 us are allowed: {}. Cap them with \
                 power/pm_qos_resume_latency_us (10..50 us), cpuidle/stateN/disable, or an open \
                 /dev/cpu_dma_latency; not idle=poll, which brings thermal throttling on Jetson",
                list_some(&deep, 3)
            ),
        );
    }
}

fn hard_or_info(hard: bool) -> Verdict {
    if hard { Verdict::Warn } else { Verdict::Info }
}

fn workqueue(rep: &mut Report, fs: &Fs, opts: &Options, hard: bool) {
    let Some(mask) = fs.read("/sys/devices/virtual/workqueue/cpumask") else {
        rep.add(
            "workqueue",
            Verdict::Unknown,
            "cannot read /sys/devices/virtual/workqueue/cpumask",
        );
        return;
    };
    let set = parse_cpu_mask(&mask);
    let hit: Cpus = opts
        .cpus
        .iter()
        .copied()
        .filter(|&c| contains(&set, c))
        .collect();
    if hit.is_empty() {
        rep.add(
            "workqueue",
            Verdict::Ok,
            "unbound workqueues avoid the requested cpus",
        );
    } else {
        rep.add(
            "workqueue",
            hard_or_info(hard),
            format!(
                "workqueue cpumask {} includes cpu {}: unbound kernel work runs there; write a \
                 mask without them",
                trimmed(&mask),
                join(&hit)
            ),
        );
    }
}

fn kthreads(rep: &mut Report, procs: &[Task], opts: &Options, hard: bool) {
    let hit: Vec<String> = procs
        .iter()
        .filter(|t| t.kernel && t.cpus.len() > 1 && overlap(&t.cpus, &opts.cpus))
        .map(|t| t.comm.clone())
        .collect();
    if hit.is_empty() {
        rep.add(
            "kthread-affinity",
            Verdict::Ok,
            "no unbound kernel thread may run on the requested cpus",
        );
    } else {
        rep.add(
            "kthread-affinity",
            hard_or_info(hard),
            format!(
                "{} unbound kernel thread(s) may run on the requested cpus ({})",
                hit.len(),
                list_some(&hit, 3)
            ),
        );
    }
}

fn smt(rep: &mut Report, fs: &Fs, opts: &Options, hard: bool) {
    let isolated = isolated_cpus(fs);
    let mut open = Vec::new();
    let mut read_any = false;
    for &c in &opts.cpus {
        let Some(sib) = fs.read(&sysfs_cpu(c, "topology/thread_siblings_list")) else {
            continue;
        };
        read_any = true;
        for s in parse_cpu_list(&sib) {
            if s != c && !contains(&opts.cpus, s) && !contains(&isolated, s) {
                open.push(format!("{}/{}", cpu_word(c), cpu_word(s)));
            }
        }
    }
    if !read_any {
        rep.add(
            "smt",
            Verdict::Unknown,
            "cannot read topology/thread_siblings_list",
        );
    } else if open.is_empty() {
        rep.add(
            "smt",
            Verdict::Ok,
            "no SMT sibling of the requested cpus runs other work",
        );
    } else {
        rep.add(
            "smt",
            hard_or_info(hard),
            format!(
                "SMT siblings not isolated: {}. A task on the sibling shares the core's pipeline \
                 and caches",
                list_some(&open, 3)
            ),
        );
    }
}

fn capacity(rep: &mut Report, fs: &Fs, opts: &Options) {
    let top = online(fs)
        .into_iter()
        .map(|c| read_number(fs, &sysfs_cpu(c, "cpu_capacity"), 0))
        .fold(0, i64::max);
    if top == 0 {
        rep.add("cpu-capacity", Verdict::Unknown, "no cpu_capacity in sysfs");
        return;
    }
    let low: Vec<String> = opts
        .cpus
        .iter()
        .map(|&c| (c, read_number(fs, &sysfs_cpu(c, "cpu_capacity"), top)))
        .filter(|&(_, cap)| cap < top)
        .map(|(c, cap)| format!("{} {cap}", cpu_word(c)))
        .collect();
    if low.is_empty() {
        rep.add(
            "cpu-capacity",
            Verdict::Ok,
            "requested cpus have the highest capacity",
        );
    } else {
        rep.add(
            "cpu-capacity",
            Verdict::Info,
            format!(
                "lower-capacity cores requested ({} of {top}): an efficiency core runs the same \
                 work slower",
                list_some(&low, 3)
            ),
        );
    }
}

fn softlockup(rep: &mut Report, fs: &Fs, opts: &Options, hard: bool) {
    let watchdog = fs.read("/proc/sys/kernel/watchdog");
    let soft = fs.read("/proc/sys/kernel/soft_watchdog");
    let mask = fs.read("/proc/sys/kernel/watchdog_cpumask");
    let (Some(watchdog), Some(mask)) = (watchdog, mask) else {
        rep.add(
            "softlockup-watchdog",
            Verdict::Unknown,
            "cannot read /proc/sys/kernel/watchdog",
        );
        return;
    };
    let set = parse_cpu_list(&mask);
    let hit: Cpus = opts
        .cpus
        .iter()
        .copied()
        .filter(|&c| contains(&set, c))
        .collect();
    if trimmed(&watchdog) == "0" || trimmed(soft.as_deref().unwrap_or("1")) == "0" || hit.is_empty()
    {
        rep.add(
            "softlockup-watchdog",
            Verdict::Ok,
            "the softlockup watchdog leaves the cpus alone",
        );
    } else {
        rep.add(
            "softlockup-watchdog",
            hard_or_info(hard),
            format!(
                "cpu {} is in watchdog_cpumask: a 4 s hrtimer there wakes the stopper thread \
                 above FIFO 99. The default mask follows nohz_full, so isolcpus alone leaves the \
                 cpu in it",
                join(&hit)
            ),
        );
    }
}

fn kernel_preemption(rep: &mut Report, fs: &Fs) {
    if preempt_rt(fs) {
        rep.add("kernel-preemption", Verdict::Ok, "PREEMPT_RT kernel");
    } else if fs.read("/proc/version").is_some() {
        rep.add(
            "kernel-preemption",
            Verdict::Warn,
            "not a PREEMPT_RT kernel: in-kernel sections are not preemptible, so worst-case \
             latency is unbounded by userspace scheduling alone",
        );
    } else {
        rep.add(
            "kernel-preemption",
            Verdict::Unknown,
            "cannot read /proc/version",
        );
    }
}

fn preempt_mode(rep: &mut Report, fs: &Fs, opts: &Options) {
    if preempt_rt(fs) {
        rep.add("preempt-mode", Verdict::Ok, "PREEMPT_RT preempts fully");
        return;
    }
    let version = fs.read("/proc/version").unwrap_or_default();
    let mode = if version.contains("PREEMPT_DYNAMIC") {
        let Some(text) = fs.read("/sys/kernel/debug/sched/preempt") else {
            rep.add(
                "preempt-mode",
                Verdict::Unknown,
                "the dynamic preemption mode is in debugfs sched/preempt, which this user cannot \
                 read",
            );
            return;
        };
        parenthesized(&text)
    } else if version.contains(" PREEMPT ") {
        "full".to_owned()
    } else {
        "none or voluntary".to_owned()
    };
    if mode == "full" {
        rep.add("preempt-mode", Verdict::Ok, "preempt=full");
    } else if mode == "lazy" && opts.policy.is_rt() {
        rep.add(
            "preempt-mode",
            Verdict::Ok,
            "preempt=lazy, which still preempts at once for RT",
        );
    } else if mode == "lazy" {
        rep.add(
            "preempt-mode",
            Verdict::Warn,
            "preempt=lazy: a woken SCHED_OTHER thread waits for the next tick to preempt",
        );
    } else {
        rep.add(
            "preempt-mode",
            Verdict::Warn,
            format!(
                "preempt={mode}: kernel code runs on to its next preemption point; boot \
                 preempt=full"
            ),
        );
    }
}

fn sched_ext(rep: &mut Report, fs: &Fs, opts: &Options) {
    let state = match fs.read("/sys/kernel/sched_ext/state") {
        None => {
            rep.add("sched-ext", Verdict::Ok, "no sched_ext in this kernel");
            return;
        }
        Some(s) if trimmed(&s) == "disabled" => {
            rep.add("sched-ext", Verdict::Ok, "no BPF scheduler loaded");
            return;
        }
        Some(s) => s,
    };
    let ops = trimmed(
        &fs.read("/sys/kernel/sched_ext/root/ops")
            .unwrap_or_else(|| "?".to_owned()),
    );
    let rt = opts.policy.is_rt();
    if rt && opts.children == Children::Inherit {
        rep.add(
            "sched-ext",
            Verdict::Ok,
            format!("BPF scheduler {ops} does not schedule RT threads"),
        );
        return;
    }
    rep.add(
        "sched-ext",
        Verdict::Warn,
        format!(
            "BPF scheduler {ops} ({}) schedules SCHED_OTHER threads: {} run under its policy; its \
             watchdog returns them to the fair class after 30 s stalls",
            trimmed(&state),
            if rt {
                "this stage's reset children"
            } else {
                "this stage"
            }
        ),
    );
}

fn cgroup_limits(rep: &mut Report, fs: &Fs, tid: i32, opts: &Options, procs: &[Task]) {
    let dir = cgroup_dir(fs, tid);
    if dir.is_empty() {
        let why = format!("no cgroup v2 line in {}/cgroup", proc_dir(tid));
        rep.add("cgroup-cpu", Verdict::Unknown, why.clone());
        rep.add("cgroup-memory", Verdict::Unknown, why);
        return;
    }
    let mut cpu = Vec::new();
    let mut high = Vec::new();
    let mut hard = Vec::new();
    for d in cgroup_chain(&dir) {
        if let Some(max) = fs.read(&format!("{d}/cpu.max"))
            && !max.starts_with("max")
        {
            cpu.push(format!("{d} cpu.max {}", trimmed(&max)));
        }
        if let Some(h) = fs.read(&format!("{d}/memory.high"))
            && trimmed(&h) != "max"
        {
            high.push(format!("{d} memory.high {}", trimmed(&h)));
        }
        for k in ["/memory.max", "/memory.swap.max"] {
            if let Some(v) = fs.read(&format!("{d}{k}"))
                && trimmed(&v) != "max"
            {
                hard.push(format!("{d}{k} {}", trimmed(&v)));
            }
        }
    }
    let rt = opts.policy.is_rt();
    let fair_threads = !rt || opts.children == Children::Reset;
    if !cpu.is_empty() && fair_threads {
        rep.add(
            "cgroup-cpu",
            Verdict::Warn,
            format!(
                "{}: SCHED_OTHER threads here ({}) stop until the period ends once the quota is \
                 spent",
                list_some(&cpu, 2),
                if rt { "reset children" } else { "the stage" }
            ),
        );
    } else {
        rep.add(
            "cgroup-cpu",
            Verdict::Ok,
            if cpu.is_empty() {
                "no cpu.max quota".to_owned()
            } else {
                format!("{} limits only SCHED_OTHER", list_some(&cpu, 2))
            },
        );
    }
    let oomd = running(procs, "systemd-oomd");
    if !high.is_empty() || oomd {
        rep.add(
            "cgroup-memory",
            Verdict::Info,
            format!(
                "{}{}{}",
                if high.is_empty() {
                    String::new()
                } else {
                    format!(
                        "{}: an allocation past it is throttled in reclaim, RT or not. ",
                        list_some(&high, 2)
                    )
                },
                if oomd {
                    "systemd-oomd runs and kills whole cgroups under memory pressure. "
                } else {
                    ""
                },
                if hard.is_empty() {
                    String::new()
                } else {
                    format!("Also: {}", list_some(&hard, 3))
                }
            ),
        );
    } else {
        rep.add(
            "cgroup-memory",
            Verdict::Ok,
            if hard.is_empty() {
                "no memory limit".to_owned()
            } else {
                list_some(&hard, 3)
            },
        );
    }
}

// One finding per kernel memory setting, in the order the C++ core gave them.
#[allow(clippy::too_many_lines)]
fn memory_kernel(rep: &mut Report, fs: &Fs) {
    if let Some(enabled) = fs.read("/sys/kernel/mm/transparent_hugepage/enabled") {
        let e = bracketed(&enabled);
        let d = bracketed(
            &fs.read("/sys/kernel/mm/transparent_hugepage/defrag")
                .unwrap_or_default(),
        );
        let k = trimmed(
            &fs.read("/sys/kernel/mm/transparent_hugepage/khugepaged/defrag")
                .unwrap_or_else(|| "?".to_owned()),
        );
        let facts = format!("enabled {e}, defrag {d}, khugepaged defrag {k}");
        if d == "always" {
            rep.add(
                "thp",
                Verdict::Warn,
                format!(
                    "{facts}: defrag=always compacts in the fault path for tens of ms. Use \
                     madvise or never, or PR_SET_THP_DISABLE for the process"
                ),
            );
        } else if e == "always" {
            rep.add(
                "thp",
                Verdict::Info,
                format!(
                    "{facts}: khugepaged collapses take the mmap_lock for write and flush the \
                     TLB. madvise or PR_SET_THP_DISABLE keeps them out of the process"
                ),
            );
        } else {
            rep.add("thp", Verdict::Ok, facts);
        }
    } else {
        rep.add(
            "thp",
            Verdict::Ok,
            "no transparent huge pages in this kernel",
        );
    }
    match fs.read("/proc/sys/vm/compact_unevictable_allowed") {
        None => rep.add(
            "compaction",
            Verdict::Unknown,
            "cannot read /proc/sys/vm/compact_unevictable_allowed",
        ),
        Some(u) if trimmed(&u) == "1" => rep.add(
            "compaction",
            Verdict::Info,
            "compact_unevictable_allowed=1: compaction migrates mlocked pages, so a locked page \
             can still fault while it moves; set it to 0",
        ),
        Some(_) => rep.add(
            "compaction",
            Verdict::Ok,
            "compaction leaves mlocked pages in place",
        ),
    }
    let nodes = parse_cpu_list(
        &fs.read("/sys/devices/system/node/online")
            .unwrap_or_else(|| "0".to_owned()),
    );
    let balancing = fs.read("/proc/sys/kernel/numa_balancing");
    if nodes.len() <= 1 {
        rep.add("numa-balancing", Verdict::Ok, "one NUMA node");
    } else if let Some(b) = balancing.filter(|b| trimmed(b) != "0") {
        rep.add(
            "numa-balancing",
            Verdict::Info,
            format!(
                "numa_balancing={} on {} nodes: task_numa_work unmaps pages to sample faults and \
                 migrates them; mlock does not stop migration. Set it to 0",
                trimmed(&b),
                nodes.len()
            ),
        );
    } else {
        rep.add("numa-balancing", Verdict::Ok, "NUMA balancing off");
    }
    let bytes = read_number(fs, "/proc/sys/vm/dirty_bytes", 0);
    let background = read_number(fs, "/proc/sys/vm/dirty_background_bytes", 0);
    if bytes > 0 && background > 0 {
        rep.add(
            "dirty-limits",
            Verdict::Ok,
            format!("dirty_bytes {bytes}, dirty_background_bytes {background}"),
        );
    } else {
        let mem = field(&fs.read("/proc/meminfo").unwrap_or_default(), "MemTotal");
        let total_kb = mem.map_or(0, |m| number(words(&m).first().map(String::as_str), 0));
        let ratio = read_number(fs, "/proc/sys/vm/dirty_ratio", 20);
        rep.add(
            "dirty-limits",
            Verdict::Info,
            format!(
                "dirty_ratio {ratio}% lets up to about {} GiB of dirty page cache build up, and a \
                 thread writing past it sleeps in balance_dirty_pages (a ROS log write \
                 included). Set vm.dirty_bytes and vm.dirty_background_bytes",
                total_kb.wrapping_mul(ratio) / 100 / 1024 / 1024
            ),
        );
    }
}

fn audit(rep: &mut Report, fs: &Fs, procs: &[Task]) {
    let param = boot_param(&fs.read("/proc/cmdline").unwrap_or_default(), "audit");
    if param.as_deref() == Some("0") {
        rep.add("audit", Verdict::Ok, "audit=0 on the boot line");
    } else if running(procs, "auditd") || param.as_deref() == Some("1") {
        rep.add(
            "audit",
            Verdict::Info,
            "audit is on: once enabled, every new task takes the syscall audit path even with no \
             rules, and a full backlog makes the task that writes a record sleep up to \
             backlog_wait_time. Add -a never,task, and check auditctl -s",
        );
    } else {
        rep.add(
            "audit",
            Verdict::Unknown,
            "no audit=1 and no auditd; whether audit is enabled needs auditctl -s as root",
        );
    }
}

fn console(rep: &mut Report, fs: &Fs) {
    let Some(consoles) = fs.read("/proc/consoles") else {
        rep.add("console", Verdict::Unknown, "cannot read /proc/consoles");
        return;
    };
    let serial: Vec<String> = consoles
        .lines()
        .filter_map(|l| words(l).into_iter().next())
        .filter(|w| w.len() > 3 && w.starts_with("tty") && w.as_bytes()[3].is_ascii_alphabetic())
        .collect();
    let level = words(
        &fs.read("/proc/sys/kernel/printk")
            .unwrap_or_else(|| "?".to_owned()),
    )
    .into_iter()
    .next()
    .unwrap_or_else(|| "?".to_owned());
    if serial.is_empty() {
        rep.add("console", Verdict::Ok, "no serial console");
    } else if preempt_rt(fs) {
        rep.add(
            "console",
            Verdict::Ok,
            format!(
                "{}: PREEMPT_RT prints from its own threads",
                list_some(&serial, 3)
            ),
        );
    } else {
        rep.add(
            "console",
            Verdict::Info,
            format!(
                "serial console {} at console_loglevel {level}: a kernel message is written out \
                 in the context of whoever logged it, at serial speed. Lower the loglevel or drop \
                 the console= entry",
                list_some(&serial, 3)
            ),
        );
    }
}

fn clocksource(rep: &mut Report, fs: &Fs) {
    let Some(cs) = fs.read("/sys/devices/system/clocksource/clocksource0/current_clocksource")
    else {
        rep.add(
            "clocksource",
            Verdict::Unknown,
            "cannot read current_clocksource",
        );
        return;
    };
    let name = trimmed(&cs);
    if matches!(name.as_str(), "tsc" | "arch_sys_counter" | "kvm-clock") {
        rep.add(
            "clocksource",
            Verdict::Ok,
            format!("clocksource {name} reads through the vDSO"),
        );
    } else {
        rep.add(
            "clocksource",
            if name == "hpet" || name == "acpi_pm" {
                Verdict::Warn
            } else {
                Verdict::Info
            },
            format!(
                "clocksource {name}: clock_gettime leaves the vDSO, and on hpet or acpi_pm one \
                 read costs about a microsecond"
            ),
        );
    }
}

fn virtualization(rep: &mut Report, fs: &Fs) {
    let cpuinfo = fs.read("/proc/cpuinfo").unwrap_or_default();
    let flags = cpuinfo
        .lines()
        .find(|l| l.starts_with("flags"))
        .unwrap_or_default();
    let guest = format!(" {flags} ").contains(" hypervisor ")
        || !trimmed(&fs.read("/sys/hypervisor/type").unwrap_or_default()).is_empty()
        || fs.exists("/proc/device-tree/hypervisor");
    if guest {
        rep.add(
            "virtualization",
            Verdict::Info,
            "this is a virtual machine: the host schedules its vcpus, so latency measured here \
             says nothing about bare metal",
        );
    } else {
        rep.add("virtualization", Verdict::Ok, "no hypervisor seen");
    }
}

fn power_policy(rep: &mut Report, fs: &Fs, procs: &[Task]) {
    let mut owners: Vec<String> = ["power-profiles-daemon", "tuned", "thermald"]
        .into_iter()
        .filter(|d| running(procs, d))
        .map(str::to_owned)
        .collect();
    if let Some(profile) = fs.read("/sys/firmware/acpi/platform_profile") {
        owners.push(format!("ACPI platform_profile {}", trimmed(&profile)));
    }
    if fs.exists("/etc/nvpmodel.conf") {
        owners.push("Jetson nvpmodel".to_owned());
    }
    if owners.is_empty() {
        rep.add("power-policy", Verdict::Ok, "no power policy owner seen");
    } else {
        rep.add(
            "power-policy",
            Verdict::Info,
            format!(
                "{} can change governors, EPP, clocks or online cpus after preflight; pin its \
                 profile or stop it",
                list_some(&owners, 4)
            ),
        );
    }
}

fn memory_lock(rep: &mut Report, fs: &Fs, tid: i32) {
    let path = format!("{}/status", proc_dir(tid));
    let Some(status) = fs.read(&path) else {
        rep.add(
            "memory-lock",
            Verdict::Unknown,
            format!("cannot read {path}"),
        );
        return;
    };
    match field(&status, "VmLck") {
        None => rep.add(
            "memory-lock",
            Verdict::Ok,
            "a kernel thread: no user memory to fault",
        ),
        Some(v) if number(words(&v).first().map(String::as_str), 0) > 0 => {
            rep.add("memory-lock", Verdict::Ok, format!("VmLck={v}"));
        }
        Some(_) => rep.add(
            "memory-lock",
            Verdict::Warn,
            "no locked memory: any page fault is an unbounded stall; lock and pre-fault the \
             working set (mlockall(MCL_CURRENT | MCL_FUTURE))",
        ),
    }
}

fn kernel_thread(fs: &Fs, tid: i32) -> bool {
    fs.read(&format!("{}/status", proc_dir(tid)))
        .is_some_and(|s| field(&s, "VmSize").is_none())
}

/// The host's findings for thread `tid` (0: the caller) asking for `opts`, appended to `rep`.
pub fn preflight_into(
    rep: &mut Report,
    fs: &Fs,
    tid: i32,
    opts: &Options,
    control: i32,
    strict: Strictness,
) {
    let rt = opts.policy.is_rt();
    let hard = strict == Strictness::Hard;
    if rt {
        permission(rep, fs, opts);
        rt_throttle(rep, fs, opts);
        priority_order(rep, opts, control);
        priority_band(rep, opts);
    }
    let procs = tasks(fs, false);
    if !opts.cpus.is_empty() {
        cpu_online(rep, fs, opts);
        cpu_isolation(rep, fs, opts);
        cpuset(rep, fs, tid, opts);
        cpu_governor(rep, fs, opts);
        cpufreq(rep, fs, opts);
        rcu_offload(rep, fs, opts);
        irq_affinity(rep, fs, opts);
        irq_default(rep, fs, opts);
        irqbalance(rep, &procs);
        cpu_idle(rep, fs, opts);
        workqueue(rep, fs, opts, hard);
        kthreads(rep, &procs, opts, hard);
        smt(rep, fs, opts, hard);
        capacity(rep, fs, opts);
        softlockup(rep, fs, opts, hard);
    }
    kernel_preemption(rep, fs);
    preempt_mode(rep, fs, opts);
    sched_ext(rep, fs, opts);
    memory_kernel(rep, fs);
    audit(rep, fs, &procs);
    console(rep, fs);
    clocksource(rep, fs);
    virtualization(rep, fs);
    power_policy(rep, fs, &procs);
    memory_lock(rep, fs, tid);
    if !kernel_thread(fs, tid) {
        cgroup_limits(rep, fs, tid, opts, &procs);
        secure_exec(rep, fs, tid);
        bind_now(rep, fs, tid);
    }
}

fn comm_is(comm: &str, full: &str) -> bool {
    comm == full || (full.len() > 15 && comm.as_bytes() == &full.as_bytes()[..15])
}

fn matched(s: &Stage, t: &Task, process: &BTreeMap<i32, String>) -> bool {
    if !s.matcher.irq.is_empty() {
        let Some(dash) = t.comm.find('-') else {
            return false;
        };
        return t.comm.starts_with("irq/")
            && comm_is(&t.comm, &format!("{}{}", &t.comm[..=dash], s.matcher.irq));
    }
    !s.matcher.thread.is_empty()
        && comm_is(&t.comm, &s.matcher.thread)
        && process
            .get(&t.pid)
            .is_some_and(|p| comm_is(p, &s.matcher.process))
}

fn native(p: Policy) -> i32 {
    match p {
        Policy::Fifo => 1,
        Policy::RoundRobin => 2,
        Policy::Inherit | Policy::Other => 0,
    }
}

struct Holders {
    threads: BTreeSet<(i32, i32)>,
    processes: BTreeSet<i32>,
}

fn holders() -> Holders {
    let mut h = Holders {
        threads: BTreeSet::new(),
        processes: BTreeSet::new(),
    };
    for proc in record::read_live() {
        for e in proc.entries {
            h.threads.insert((e.pid, e.tid));
            h.processes.insert(e.pid);
        }
    }
    h
}

fn explained(spec: &Spec, t: &Task, h: &Holders, process: &BTreeMap<i32, String>) -> bool {
    if h.threads.contains(&(t.pid, t.tid)) {
        return true;
    }
    spec.stages.iter().any(|s| {
        if !s.matcher.is_empty() {
            return matched(s, t, process);
        }
        if s.external {
            return s.expect_priority > 0 && s.expect_priority == t.rt_priority;
        }
        s.opts.children == Children::Inherit
            && h.processes.contains(&t.pid)
            && native(s.opts.policy) == t.policy
            && s.opts.priority == t.rt_priority
    })
}

fn foreign_rt(rep: &mut Report, spec: &Spec, all: &[Task]) {
    let h = holders();
    let process: BTreeMap<i32, String> = all
        .iter()
        .filter(|t| t.pid == t.tid)
        .map(|t| (t.pid, t.comm.clone()))
        .collect();
    let mut any = false;
    for s in &spec.stages {
        if s.external || !s.is_rt() || s.opts.cpus.is_empty() {
            continue;
        }
        let above: Vec<String> = all
            .iter()
            .filter(|t| (t.policy == 1 || t.policy == 2) && t.rt_priority >= s.lowest_priority())
            .filter(|t| overlap(&t.cpus, &s.opts.cpus) && !t.comm.starts_with("migration/"))
            .filter(|t| !explained(spec, t, &h, &process))
            .map(|t| {
                format!(
                    "{} (tid {}, {}{})",
                    t.comm,
                    t.tid,
                    if t.policy == 1 { "FIFO " } else { "RR " },
                    t.rt_priority
                )
            })
            .collect();
        if above.is_empty() {
            continue;
        }
        any = true;
        rep.add(
            "foreign-rt-thread",
            Verdict::Warn,
            format!(
                "stage {} ({} on cpus {}) can be preempted by RT threads the file does not \
                 declare: {}. Declare them (external or match), move them off the stage cpus, or \
                 lower them",
                s.spelled(),
                s.opts.priority,
                join(&s.opts.cpus),
                list_some(&above, 4)
            ),
        );
    }
    if !any {
        rep.add(
            "foreign-rt-thread",
            Verdict::Ok,
            "no undeclared RT thread runs at or above a stage on its cpus",
        );
    }
}

fn stage_cpus(spec: &Spec) -> Cpus {
    let mut out = Cpus::new();
    for s in &spec.stages {
        for &c in &s.opts.cpus {
            if !contains(&out, c) {
                out.push(c);
            }
        }
    }
    out
}

fn deadline(rep: &mut Report, spec: &Spec, all: &[Task]) {
    let used = stage_cpus(spec);
    let dl: Vec<String> = all
        .iter()
        .filter(|t| t.policy == SCHED_DEADLINE && overlap(&t.cpus, &used))
        .map(|t| format!("{} (cpus {})", t.comm, join(&t.cpus)))
        .collect();
    if dl.is_empty() {
        rep.add(
            "deadline-task",
            Verdict::Ok,
            "no SCHED_DEADLINE task on the stage cpus",
        );
    } else {
        rep.add(
            "deadline-task",
            Verdict::Warn,
            format!(
                "SCHED_DEADLINE tasks run above every FIFO stage on its cpus: {}{}",
                list_some(&dl, 4),
                if dl.iter().any(|d| d.starts_with("sugov:")) {
                    ". sugov:N is schedutil's slow path; the performance governor removes it"
                } else {
                    ""
                }
            ),
        );
    }
}

fn housekeeping(rep: &mut Report, fs: &Fs, spec: &Spec) {
    let all = online(fs);
    if all.is_empty() {
        rep.add(
            "housekeeping",
            Verdict::Unknown,
            "cannot read /sys/devices/system/cpu/online",
        );
        return;
    }
    let mut taken = isolated_cpus(fs);
    for s in &spec.stages {
        if s.strict == Strictness::Hard && s.is_rt() && s.kind == Kind::Worker {
            taken.extend(&s.opts.cpus);
        }
    }
    let left: Cpus = all.into_iter().filter(|&c| !contains(&taken, c)).collect();
    if left.is_empty() {
        rep.add(
            "housekeeping",
            Verdict::Fail,
            "isolated cpus and hard stage cpus cover every online cpu: nothing is left for the \
             kernel's housekeeping, the reset children, or the rest of the system",
        );
    } else {
        rep.add(
            "housekeeping",
            Verdict::Ok,
            format!("cpus {} stay for housekeeping", join(&left)),
        );
    }
}

fn nohz_single(rep: &mut Report, fs: &Fs, spec: &Spec) {
    let nohz = parse_cpu_list(
        &fs.read("/sys/devices/system/cpu/nohz_full")
            .unwrap_or_default(),
    );
    let mut crowded = Vec::new();
    for c in nohz {
        let on: Vec<String> = spec
            .stages
            .iter()
            .filter(|s| contains(&s.opts.cpus, c))
            .map(Stage::spelled)
            .collect();
        if on.len() > 1 {
            crowded.push(format!("{}: {}", cpu_word(c), list_some(&on, 3)));
        }
    }
    if crowded.is_empty() {
        rep.add(
            "nohz-single-task",
            Verdict::Ok,
            "no nohz_full cpu carries two stages",
        );
    } else {
        rep.add(
            "nohz-single-task",
            Verdict::Warn,
            format!(
                "the tick stops only on a nohz_full cpu with one runnable task, and these carry \
                 two or more stages: {}",
                list_some(&crowded, 3)
            ),
        );
    }
}

// The kernel moves an RT task only to a cpu running something strictly lower, so threads at one
// priority on different cpus keep no order between them. The five levels meet that from two
// stages; capa_edf gives the first four jobs priorities of their own, so from six.
fn deadline_group_cpus(rep: &mut Report, spec: &Spec) {
    let mut groups: BTreeMap<i32, Vec<&Stage>> = BTreeMap::new();
    for s in &spec.stages {
        if s.deadline_group >= 0 {
            groups.entry(s.deadline_group).or_default().push(s);
        }
    }
    let mut any = false;
    for (group, members) in &groups {
        let Some(first) = members.first() else {
            continue;
        };
        if members.len() < 2 || first.deadline_group_cpus == 1 {
            continue;
        }
        any = true;
        let mut cpus = Cpus::new();
        let mut names = Vec::new();
        for s in members {
            names.push(s.spelled());
            for &c in &s.opts.cpus {
                if !contains(&cpus, c) {
                    cpus.push(c);
                }
            }
        }
        cpus.sort_unstable();
        let edf_too = members.len() >= 6;
        rep.add(
            "deadline-group-cpus",
            if edf_too {
                Verdict::Warn
            } else {
                Verdict::Info
            },
            format!(
                "deadline group {group} ({}) {}: threads at one of the five levels{}",
                list_some(&names, 8),
                if first.deadline_group_cpus == 0 {
                    "may run on any cpu".to_owned()
                } else {
                    format!("runs on cpus {}", join(&cpus))
                },
                if edf_too {
                    ", and with capa_edf the jobs ranked fifth and later, are not ordered against \
                     each other on different cpus"
                } else {
                    " on different cpus are not ordered against each other"
                }
            ),
        );
    }
    if !any {
        rep.add(
            "deadline-group-cpus",
            Verdict::Ok,
            "no deadline group of two or more stages runs on more than one cpu",
        );
    }
}

fn llc(rep: &mut Report, fs: &Fs, spec: &Spec) {
    let domains = |s: &Stage| -> BTreeSet<String> {
        s.opts
            .cpus
            .iter()
            .filter_map(|&c| {
                fs.read(&sysfs_cpu(c, "cache/index3/shared_cpu_list"))
                    .or_else(|| fs.read(&sysfs_cpu(c, "cpufreq/related_cpus")))
            })
            .map(|d| trimmed(&d))
            .collect()
    };
    let mut crossings = Vec::new();
    let mut known = false;
    for chain in &spec.chains {
        for pair in chain.windows(2) {
            let (Some(a), Some(b)) = (spec.stages.get(pair[0]), spec.stages.get(pair[1])) else {
                continue;
            };
            if a.opts.cpus.is_empty() || b.opts.cpus.is_empty() {
                continue;
            }
            let (da, db) = (domains(a), domains(b));
            if da.is_empty() || db.is_empty() {
                continue;
            }
            known = true;
            if da.is_disjoint(&db) {
                crossings.push(format!("{} -> {}", a.spelled(), b.spelled()));
            }
        }
    }
    if !known {
        rep.add(
            "llc-handoff",
            Verdict::Unknown,
            "no adjacent pinned stages, or no cache topology in sysfs",
        );
    } else if crossings.is_empty() {
        rep.add(
            "llc-handoff",
            Verdict::Ok,
            "adjacent stages share a last-level cache",
        );
    } else {
        rep.add(
            "llc-handoff",
            Verdict::Info,
            format!(
                "these handoffs cross last-level caches, so each moves its cache lines between \
                 clusters: {}",
                list_some(&crossings, 3)
            ),
        );
    }
}

fn smt_neighbor(rep: &mut Report, fs: &Fs, spec: &Spec) {
    let rt_worker = |s: &Stage| !s.external && s.is_rt() && s.kind == Kind::Worker;
    let mut pairs = Vec::new();
    for (i, a) in spec.stages.iter().enumerate() {
        if !rt_worker(a) || a.strict != Strictness::Hard {
            continue;
        }
        for &c in &a.opts.cpus {
            let sibs = parse_cpu_list(
                &fs.read(&sysfs_cpu(c, "topology/thread_siblings_list"))
                    .unwrap_or_default(),
            );
            for sib in sibs {
                for (j, b) in spec.stages.iter().enumerate() {
                    if i == j || !rt_worker(b) || sib == c {
                        continue;
                    }
                    if contains(&b.opts.cpus, sib) && !contains(&a.opts.cpus, sib) {
                        pairs.push(format!("{} / {}", a.spelled(), b.spelled()));
                    }
                }
            }
        }
    }
    if pairs.is_empty() {
        rep.add(
            "smt-neighbor",
            Verdict::Ok,
            "no hard RT worker shares a physical core with another RT worker",
        );
    } else {
        rep.add(
            "smt-neighbor",
            Verdict::Warn,
            format!(
                "hard RT workers on SMT siblings of one core: {}. They share the core's pipeline \
                 and caches",
                list_some(&pairs, 3)
            ),
        );
    }
}

fn taint(rep: &mut Report, fs: &Fs) {
    let Some(text) = fs.read("/proc/sys/kernel/tainted") else {
        rep.add(
            "taint",
            Verdict::Unknown,
            "cannot read /proc/sys/kernel/tainted",
        );
        return;
    };
    let bits = number(Some(&text), 0);
    let mut bad = Vec::new();
    if (bits >> 9) & 1 != 0 {
        bad.push("W (a kernel warning fired)".to_owned());
    }
    if (bits >> 14) & 1 != 0 {
        bad.push("L (a soft lockup was seen)".to_owned());
    }
    if bad.is_empty() {
        rep.add("taint", Verdict::Ok, format!("tainted={bits}, no W or L"));
    } else {
        rep.add(
            "taint",
            Verdict::Warn,
            format!(
                "tainted={bits}: {}; read dmesg for the warning or the starved cpu",
                list_some(&bad, 2)
            ),
        );
    }
}

/// Findings about the host as the whole file uses it: what no single stage's preflight can see.
pub fn preflight_spec(fs: &Fs, spec: &Spec) -> Report {
    let mut rep = Report::default();
    let all = tasks(fs, true);
    housekeeping(&mut rep, fs, spec);
    foreign_rt(&mut rep, spec, &all);
    deadline(&mut rep, spec, &all);
    nohz_single(&mut rep, fs, spec);
    deadline_group_cpus(&mut rep, spec);
    smt_neighbor(&mut rep, fs, spec);
    llc(&mut rep, fs, spec);
    taint(&mut rep, fs);
    rep
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bracketed_choice_is_read_out() {
        assert_eq!(bracketed("always [madvise] never\n"), "madvise");
        assert_eq!(bracketed("madvise\n"), "madvise");
        assert_eq!(parenthesized("none voluntary (full) lazy"), "full");
        assert_eq!(parenthesized("full"), "");
    }

    #[test]
    fn a_comm_matches_its_first_fifteen_bytes() {
        assert!(comm_is("irq/190-3550000", "irq/190-3550000.usb"));
        assert!(comm_is("recvUC", "recvUC"));
        assert!(!comm_is("recv", "recvUC"));
    }

    #[test]
    fn strtoull_reads_leading_hex() {
        assert_eq!(hex_u64("000001ffffffffff\n"), 0x1ff_ffff_ffff);
        assert_eq!(hex_u64("zz"), 0);
    }

    #[test]
    fn this_hosts_preflight_names_every_check_once() {
        let mut rep = Report::default();
        let opts = Options {
            policy: Policy::Fifo,
            priority: 10,
            cpus: vec![0],
            children: Children::Reset,
        };
        preflight_into(&mut rep, &Fs::new(""), 0, &opts, 20, Strictness::Hard);
        let ids: BTreeSet<&str> = rep.findings.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids.len(), rep.findings.len());
        for id in [
            "policy-permission",
            "priority-order",
            "cpu-online",
            "memory-lock",
        ] {
            assert!(ids.contains(id), "{id}");
        }
        assert_eq!(
            rep.find("priority-order").map(|f| f.verdict),
            Some(Verdict::Ok)
        );
    }
}
