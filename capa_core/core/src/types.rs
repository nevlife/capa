//! The types of the C++ headers `capa/rt.hpp` and `capa/spec.hpp`, with their order kept: the C ABI
//! passes the enums as these numbers.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Policy {
    /// Leave the thread's scheduling class alone.
    #[default]
    Inherit = 0,
    /// `SCHED_OTHER`: explicit return to the default class.
    Other,
    /// `SCHED_FIFO`: static priority, runs until it blocks or is preempted.
    Fifo,
    /// `SCHED_RR`: `SCHED_FIFO` plus a timeslice among equal priorities.
    RoundRobin,
}

impl Policy {
    /// How messages name it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::Other => "SCHED_OTHER",
            Self::Fifo => "SCHED_FIFO",
            Self::RoundRobin => "SCHED_RR",
        }
    }

    pub fn is_rt(self) -> bool {
        matches!(self, Self::Fifo | Self::RoundRobin)
    }

    pub fn from_u32(v: u32) -> Option<Self> {
        [Self::Inherit, Self::Other, Self::Fifo, Self::RoundRobin]
            .get(v as usize)
            .copied()
    }
}

/// Reset is `SCHED_RESET_ON_FORK`. Affinity is inherited either way: the kernel has no flag for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Children {
    /// Children start `SCHED_OTHER`.
    #[default]
    Reset = 0,
    /// Children run as the parent, for fork-join helpers doing the parent's work.
    Inherit,
}

impl Children {
    pub fn from_u32(v: u32) -> Option<Self> {
        [Self::Reset, Self::Inherit].get(v as usize).copied()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub policy: Policy,
    /// 1..99 with Fifo/RoundRobin, else 0.
    pub priority: i32,
    /// Pin to these cores; empty leaves affinity alone.
    pub cpus: Vec<u32>,
    /// Takes effect only with Fifo/RoundRobin.
    pub children: Children,
}

/// Matches glibc `CPU_SETSIZE`.
pub const MAX_CPUS: u32 = 1024;

impl Options {
    pub fn validate(&self) -> crate::Result<()> {
        let invalid = |why: String| Err(crate::Error::invalid(format!("capa: {why}")));
        let rt = self.policy.is_rt();
        let name = self.policy.name();
        if rt && !(1..=99).contains(&self.priority) {
            return invalid(format!(
                "{name} needs priority 1..99, got {}",
                self.priority
            ));
        }
        if !rt && self.priority != 0 {
            return invalid(format!(
                "priority {} with policy {name} would be ignored; set policy=Fifo or RoundRobin, \
                 or drop the priority",
                self.priority
            ));
        }
        if !rt && self.children == Children::Inherit {
            return invalid(format!(
                "children=inherit with policy {name} would be ignored; only an RT policy passes \
                 anything on to children"
            ));
        }
        if let Some(c) = self.cpus.iter().find(|&&c| c >= MAX_CPUS) {
            return invalid(format!("cpu id {c} exceeds the kernel set size {MAX_CPUS}"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadState {
    pub policy: i32,
    pub priority: i32,
    pub cpus: Vec<u32>,
    /// `SCHED_RESET_ON_FORK`, split out of the kernel's policy value.
    pub reset_on_fork: bool,
}

/// Info is a fact worth knowing that blocks nothing, at any strictness.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Verdict {
    Ok = 0,
    Warn,
    Fail,
    #[default]
    Unknown,
    Info,
}

impl Verdict {
    pub fn word(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
            Self::Unknown => "unknown",
            Self::Info => "info",
        }
    }

    pub fn from_u32(v: u32) -> Option<Self> {
        [Self::Ok, Self::Warn, Self::Fail, Self::Unknown, Self::Info]
            .get(v as usize)
            .copied()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Strictness {
    /// Warn findings are returned, and the apply goes on.
    #[default]
    Soft = 0,
    /// Warn findings block the apply.
    Hard,
}

impl Strictness {
    pub fn from_u32(v: u32) -> Option<Self> {
        [Self::Soft, Self::Hard].get(v as usize).copied()
    }
}

/// `id` is a stable slug; tests and tooling key on it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Finding {
    pub id: String,
    pub verdict: Verdict,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub findings: Vec<Finding>,
}

impl Report {
    pub fn add(&mut self, id: &str, verdict: Verdict, detail: impl Into<String>) {
        self.findings.push(Finding {
            id: id.to_owned(),
            verdict,
            detail: detail.into(),
        });
    }

    /// No Fail findings.
    pub fn ok(&self) -> bool {
        self.findings.iter().all(|f| f.verdict != Verdict::Fail)
    }

    pub fn find(&self, id: &str) -> Option<&Finding> {
        self.findings.iter().find(|f| f.id == id)
    }

    pub fn has_warn(&self) -> bool {
        self.findings.iter().any(|f| f.verdict == Verdict::Warn)
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for x in &self.findings {
            writeln!(f, "{}: {} - {}", x.id, x.verdict.word(), x.detail)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Worker = 0,
    Release,
}

impl Kind {
    pub fn from_u32(v: u32) -> Option<Self> {
        [Self::Worker, Self::Release].get(v as usize).copied()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Match {
    /// /sys/kernel/irq/<n>/actions, e.g. "3550000.usb".
    pub irq: String,
    /// /proc/<pid>/comm of the owning process.
    pub process: String,
    /// One whole element of /proc/<pid>/cmdline of the owning process.
    pub arg: String,
    /// /proc/<pid>/task/<tid>/comm.
    pub thread: String,
}

impl Match {
    pub fn is_empty(&self) -> bool {
        self.irq.is_empty()
            && self.process.is_empty()
            && self.arg.is_empty()
            && self.thread.is_empty()
    }
}

/// Names a callback group by what it holds, for groups that have no name of their own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Holds {
    /// Resolved topic name.
    pub subscription: String,
    /// Resolved service name.
    pub service: String,
}

impl Holds {
    pub fn is_empty(&self) -> bool {
        self.subscription.is_empty() && self.service.is_empty()
    }
}

/// C++ `capa::Stage`; the fields mean what its comments say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stage {
    pub node: String,
    pub group: String,
    pub holds: Holds,
    pub name: String,
    pub kind: Kind,
    pub external: bool,
    pub expect_priority: i32,
    pub matcher: Match,
    pub children_cpus: Vec<u32>,
    pub opts: Options,
    pub strict: Strictness,
    /// Milliseconds; 0 or less: none. Signed, as C++ `std::chrono::milliseconds`.
    pub deadline_ms: i64,
    /// Nanoseconds of time left that are worth one priority.
    pub deadline_step_ns: i64,
    /// -1: none.
    pub deadline_group: i32,
    pub deadline_group_cpus: i32,
    pub chain: String,
}

impl Default for Stage {
    fn default() -> Self {
        Self {
            node: String::new(),
            group: String::new(),
            holds: Holds::default(),
            name: String::new(),
            kind: Kind::Worker,
            external: false,
            expect_priority: 0,
            matcher: Match::default(),
            children_cpus: Vec::new(),
            opts: Options::default(),
            strict: Strictness::Soft,
            deadline_ms: 0,
            deadline_step_ns: 0,
            deadline_group: -1,
            deadline_group_cpus: 0,
            chain: String::new(),
        }
    }
}

/// Five levels over half the longest deadline were as good as 30 in simulation.
pub const DEADLINE_LEVELS: i32 = 5;
/// A deadline stage's own priority and the 6 below, which `capa_edf`'s jobs and reordering take.
pub const DEADLINE_BAND: i32 = 7;

impl Stage {
    /// How messages spell a stage: `node`, `node/group`, or `name`.
    pub fn spelled(&self) -> String {
        if !self.name.is_empty() {
            return self.name.clone();
        }
        if self.group.is_empty() {
            self.node.clone()
        } else {
            format!("{}/{}", self.node, self.group)
        }
    }

    pub fn by_deadline(&self) -> bool {
        self.deadline_ms > 0
    }

    /// The priority the file gives it: `expect_priority` for an external stage.
    pub fn priority(&self) -> i32 {
        if self.external {
            self.expect_priority
        } else {
            self.opts.priority
        }
    }

    /// The lowest priority the stage reserves; its own without a deadline.
    pub fn lowest_priority(&self) -> i32 {
        self.priority()
            - if self.by_deadline() {
                DEADLINE_BAND - 1
            } else {
                0
            }
    }

    /// A `SCHED_OTHER` thread takes no part in RT priority, so it sits outside every ordering rule.
    pub fn is_rt(&self) -> bool {
        if self.external {
            self.expect_priority > 0
        } else {
            self.opts.policy.is_rt()
        }
    }
}

/// The chain file as loaded: its stages, and each chain's stages as indices in flow order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spec {
    pub stages: Vec<Stage>,
    pub chains: Vec<Vec<usize>>,
}
