//! The chain file's parser and rules, the one copy C++, Python and the daemon use.

use crate::types::{
    Children, DEADLINE_BAND, DEADLINE_LEVELS, Kind, Options, Policy, Spec, Stage, Strictness,
};
use crate::yaml::{self, Node, Refused};
use crate::{Error, Result};
use std::collections::BTreeMap;

fn fail(why: impl std::fmt::Display) -> Error {
    Error::failed(format!("capa: spec: {why}"))
}

/// A refusal of the file's rules, or a value yaml-cpp would not convert.
enum Bad {
    Rule(Error),
    Yaml(Refused),
}

impl From<Error> for Bad {
    fn from(e: Error) -> Self {
        Self::Rule(e)
    }
}

impl From<Refused> for Bad {
    fn from(r: Refused) -> Self {
        Self::Yaml(r)
    }
}

type Parsed<T> = std::result::Result<T, Bad>;

// Every key a node may carry is listed, and anything else is refused. That is why the file has no
// version field: a version number announces a schema change but says nothing about `priorty`.
fn reject_unknown_keys(map: &Node, known: &[&str], where_: &str) -> Parsed<()> {
    for (k, _) in map.entries() {
        let key = k.as_string()?;
        if !known.contains(&key.as_str()) {
            return Err(fail(format!("unknown key '{key}' in {where_}")).into());
        }
    }
    Ok(())
}

fn parse_policy(s: &str, where_: &str) -> Result<Policy> {
    match s {
        "inherit" => Ok(Policy::Inherit),
        "other" => Ok(Policy::Other),
        "fifo" => Ok(Policy::Fifo),
        "rr" => Ok(Policy::RoundRobin),
        _ => Err(fail(format!(
            "unknown policy '{s}' in {where_} (inherit / other / fifo / rr)"
        ))),
    }
}

fn parse_kind(s: &str, where_: &str) -> Result<Kind> {
    match s {
        "worker" => Ok(Kind::Worker),
        "release" => Ok(Kind::Release),
        _ => Err(fail(format!(
            "unknown kind '{s}' in {where_} (worker / release)"
        ))),
    }
}

fn parse_children(s: &str, where_: &str) -> Result<Children> {
    match s {
        "reset" => Ok(Children::Reset),
        "inherit" => Ok(Children::Inherit),
        _ => Err(fail(format!(
            "unknown children '{s}' in {where_} (reset / inherit)"
        ))),
    }
}

fn parse_target(chain: &Node, where_: &str) -> Parsed<Strictness> {
    let Some(t) = chain.get("target") else {
        return Err(fail(format!("chain {where_} has no target (hard / soft)")).into());
    };
    match t.as_string()?.as_str() {
        "hard" => Ok(Strictness::Hard),
        "soft" => Ok(Strictness::Soft),
        t => Err(fail(format!(
            "unknown target '{t}' in chain {where_} (hard / soft)"
        ))
        .into()),
    }
}

fn cpu_list(n: &Node) -> Parsed<Vec<u32>> {
    let mut out = Vec::new();
    for c in n.items()? {
        out.push(c.as_u32()?);
    }
    Ok(out)
}

/// No cpus means any cpu, and an external stage's cpus are not in the file: both may land on any
/// core, so both are treated as sharing every one.
fn share_a_cpu(a: &Stage, b: &Stage) -> bool {
    if a.external || b.external || a.opts.cpus.is_empty() || b.opts.cpus.is_empty() {
        return true;
    }
    a.opts.cpus.iter().any(|c| b.opts.cpus.contains(c))
}

/// Two stages whose levels are compared with each other: any order between them is by deadline.
fn same_levels(a: &Stage, b: &Stage) -> bool {
    a.by_deadline() && b.by_deadline() && a.priority() == b.priority()
}

fn parse_holds(h: &Node, st: &mut Stage, chain: &str) -> Parsed<()> {
    let where_ = format!("{} in chain {chain}", st.spelled());
    if !h.is_map() {
        return Err(fail(format!("stage {where_}: holds is not a mapping")).into());
    }
    reject_unknown_keys(
        h,
        &["subscription", "service"],
        &format!("the holds of stage {where_}"),
    )?;
    if let Some(s) = h.get("subscription") {
        st.holds.subscription = s.as_string()?;
    }
    if let Some(s) = h.get("service") {
        st.holds.service = s.as_string()?;
    }
    let name = if st.holds.subscription.is_empty() {
        &st.holds.service
    } else {
        &st.holds.subscription
    };
    if h.size() != 1 || !name.starts_with('/') {
        return Err(fail(format!(
            "stage {where_}: holds is {{subscription: <topic>}} or {{service: <name>}}, one \
             resolved name starting with '/'"
        ))
        .into());
    }
    if st.group.is_empty() {
        return Err(fail(format!(
            "stage {where_}: holds needs a group label; the label names the stage, holds finds \
             its group"
        ))
        .into());
    }
    Ok(())
}

fn parse_match(m: &Node, n: &Node, st: &mut Stage, where_: &str) -> Parsed<()> {
    if !m.is_map() {
        return Err(fail(format!("stage {where_}: match is not a mapping")).into());
    }
    reject_unknown_keys(
        m,
        &["irq", "process", "arg", "thread"],
        &format!("the match of stage {where_}"),
    )?;
    for (key, field) in [
        ("irq", &mut st.matcher.irq),
        ("process", &mut st.matcher.process),
        ("arg", &mut st.matcher.arg),
        ("thread", &mut st.matcher.thread),
    ] {
        let Some(v) = m.get(key) else {
            continue;
        };
        *field = v.as_string()?;
        // The daemon's state file is one line per thread, tab-separated.
        if field.contains(['\t', '\n']) {
            return Err(fail(format!(
                "stage {where_}: match {key} holds a tab or newline"
            ))
            .into());
        }
    }
    let by_irq = !st.matcher.irq.is_empty();
    let by_process = !st.matcher.thread.is_empty()
        && (!st.matcher.process.is_empty() || !st.matcher.arg.is_empty());
    let named = m.get("process").is_some() || m.get("arg").is_some() || m.get("thread").is_some();
    if by_irq == by_process || (by_irq && named) {
        return Err(fail(format!(
            "stage {where_}: match is either {{irq: <name>}} or {{process: <comm>, arg: <argv \
             element>, thread: <comm>}} with thread and at least one of process and arg"
        ))
        .into());
    }
    if n.get("holds").is_some() {
        return Err(fail(format!(
            "stage {where_}: holds picks a group thread that binds itself, and match one the \
             daemon sets"
        ))
        .into());
    }
    if st.opts.policy == Policy::Inherit && st.opts.cpus.is_empty() {
        return Err(fail(format!(
            "stage {where_}: a matched stage with no policy and no cpus gives the daemon nothing \
             to set"
        ))
        .into());
    }
    Ok(())
}

// One function per stage key, in the order the C++ parser read them: the first refusal is the one
// reported.
#[allow(clippy::too_many_lines)]
fn parse_stage(n: &Node, chain: &str) -> Parsed<Stage> {
    if !n.is_map() {
        return Err(fail(format!("a stage in chain {chain} is not a mapping")).into());
    }
    reject_unknown_keys(
        n,
        &[
            "node",
            "group",
            "holds",
            "name",
            "kind",
            "external",
            "expect_priority",
            "policy",
            "priority",
            "cpus",
            "children",
            "match",
            "children_cpus",
        ],
        &format!("a stage of chain {chain}"),
    )?;
    let has = |k: &str| n.get(k).is_some();
    let mut st = Stage {
        chain: chain.to_owned(),
        deadline_group: -1,
        ..Stage::default()
    };
    if has("node") && has("name") {
        return Err(fail(format!("a stage in chain {chain} has both node and name")).into());
    }
    if let Some(name) = n.get("name") {
        st.name = name.as_string()?;
        if st.name.is_empty() || st.name.starts_with('/') {
            return Err(fail(format!(
                "stage name '{}' in chain {chain} must be non-empty and must not start with '/', \
                 which is how node stages are spelled",
                st.name
            ))
            .into());
        }
        if has("group") || has("holds") {
            return Err(fail(format!(
                "stage {} in chain {chain} is a name, not a node",
                st.name
            ))
            .into());
        }
    } else if let Some(node) = n.get("node") {
        st.node = node.as_string()?;
        if !st.node.starts_with('/') {
            return Err(fail(format!(
                "stage node '{}' in chain {chain} must be a fully-qualified name",
                st.node
            ))
            .into());
        }
        if let Some(g) = n.get("group") {
            st.group = g.as_string()?;
        }
        if let Some(h) = n.get("holds") {
            parse_holds(h, &mut st, chain)?;
        }
    } else {
        return Err(fail(format!(
            "a stage in chain {chain} has neither node nor name"
        ))
        .into());
    }
    let where_ = st.spelled();

    if let Some(k) = n.get("kind") {
        st.kind = parse_kind(&k.as_string()?, &where_)?;
    }
    st.external = match n.get("external") {
        Some(e) => e.as_bool()?,
        None => false,
    };
    if st.external {
        if ["policy", "priority", "cpus", "children", "children_cpus"]
            .iter()
            .any(|k| has(k))
        {
            return Err(fail(format!(
                "external stage {where_} must not carry policy/priority/cpus/children; capa does \
                 not set it. Use expect_priority to record what it should already be running at"
            ))
            .into());
        }
        if has("match") || has("holds") {
            return Err(fail(format!(
                "external stage {where_} must not carry match or holds: both pick a thread to \
                 set, and external says nobody sets it"
            ))
            .into());
        }
        if let Some(p) = n.get("expect_priority") {
            st.expect_priority = p.as_i32()?;
        }
        if !(0..=99).contains(&st.expect_priority) {
            return Err(fail(format!(
                "external stage {where_}: expect_priority {} is outside 1..99 (0 = not declared)",
                st.expect_priority
            ))
            .into());
        }
        return Ok(st);
    }

    if has("expect_priority") {
        return Err(fail(format!(
            "stage {where_} is not external, so expect_priority does not apply; capa sets this \
             thread and reads back what it got"
        ))
        .into());
    }
    if let Some(p) = n.get("policy") {
        st.opts.policy = parse_policy(&p.as_string()?, &where_)?;
    }
    if let Some(p) = n.get("priority") {
        st.opts.priority = p.as_i32()?;
    }
    if let Some(c) = n.get("cpus") {
        st.opts.cpus = cpu_list(c)?;
    }
    if let Some(c) = n.get("children") {
        st.opts.children = parse_children(&c.as_string()?, &where_)?;
    }
    if let Err(e) = st.opts.validate() {
        return Err(fail(format!("stage {where_}: {}", e.what)).into());
    }
    if let Some(m) = n.get("match") {
        parse_match(m, n, &mut st, &where_)?;
    }
    if let Some(c) = n.get("children_cpus") {
        st.children_cpus = cpu_list(c)?;
        if st.opts.cpus.is_empty() || st.opts.children != Children::Reset {
            return Err(fail(format!(
                "stage {where_}: children_cpus moves reset children off the stage's cpus, so it \
                 needs cpus and children: reset"
            ))
            .into());
        }
        for &c in &st.children_cpus {
            if c >= 1024 {
                return Err(fail(format!(
                    "stage {where_}: children_cpus {c} is past the cpu set"
                ))
                .into());
            }
            if st.opts.cpus.contains(&c) {
                return Err(fail(format!(
                    "stage {where_}: children_cpus includes cpu {c}, one of the stage's own; the \
                     children would stay where they are"
                ))
                .into());
            }
        }
    }
    Ok(st)
}

fn cpu_set(cpus: &[u32]) -> Vec<u32> {
    let mut set = cpus.to_vec();
    set.sort_unstable();
    set.dedup();
    set
}

fn same_declaration(a: &Stage, b: &Stage) -> bool {
    let unordered = |o: &Options| Options {
        cpus: cpu_set(&o.cpus), // a set: the order a chain lists it in declares nothing
        ..o.clone()
    };
    a.kind == b.kind
        && a.external == b.external
        && a.expect_priority == b.expect_priority
        && unordered(&a.opts) == unordered(&b.opts)
        && a.matcher == b.matcher
        && a.holds == b.holds
        && cpu_set(&a.children_cpus) == cpu_set(&b.children_cpus)
}

struct Chain {
    name: String,
    /// Indices into the spec's stages, in flow order.
    members: Vec<usize>,
    deadline_ms: i64,
}

fn at(s: &Stage) -> String {
    format!(
        "{} ({}{})",
        s.spelled(),
        if s.by_deadline() {
            format!("{} to ", s.lowest_priority())
        } else {
            String::new()
        },
        s.priority()
    )
}

// A SCHED_OTHER stage that wakes the RT stages after it on a cpu they share is preempted by the
// first one it wakes and, not being RT, is not pushed to a free cpu: the rest wait out that
// stage's work. This was measured only with both stages pinned, so unpinned ones are left out.
fn check_other_feeds_rt(stages: &[Stage], chain: &Chain, i: usize) -> Result<()> {
    let up = &stages[chain.members[i]];
    if up.kind != Kind::Worker
        || up.external
        || up.opts.policy != Policy::Other
        || up.opts.cpus.is_empty()
    {
        return Ok(());
    }
    for &j in &chain.members[i + 1..] {
        let down = &stages[j];
        if down.kind != Kind::Worker
            || !down.is_rt()
            || down.opts.cpus.is_empty()
            || !share_a_cpu(up, down)
        {
            continue;
        }
        return Err(fail(format!(
            "chain {}: {} is not RT and feeds {} on a cpu they share. The first stage it wakes \
             there preempts it, and the stages it has not woken yet wait for that one's work; \
             make it RT or move it off that cpu",
            chain.name,
            up.spelled(),
            at(down)
        )));
    }
    Ok(())
}

// Upstream must not preempt downstream on a shared cpu, or a new instance's early stage would
// overtake the previous one's late stage. Equal is fine: FIFO does not preempt at equal priority.
fn check_flow(stages: &[Stage], chain: &Chain) -> Result<()> {
    for (i, &ui) in chain.members.iter().enumerate() {
        let up = &stages[ui];
        check_other_feeds_rt(stages, chain, i)?;
        if up.kind != Kind::Worker || !up.is_rt() {
            continue;
        }
        for &j in &chain.members[i + 1..] {
            let down = &stages[j];
            if down.kind != Kind::Worker || !down.is_rt() || !share_a_cpu(up, down) {
                continue;
            }
            if !same_levels(up, down) && down.lowest_priority() < up.priority() {
                return Err(fail(format!(
                    "chain {}: {} runs above {}, which is downstream of it on a cpu they share. \
                     An upstream stage that preempts a downstream one starves it",
                    chain.name,
                    at(up),
                    at(down)
                )));
            }
        }
    }
    Ok(())
}

// A release thread only hands work on. Below the worker it feeds on the same cpu, the work is
// released late or a timer job is skipped.
fn check_release(stages: &[Stage], chain: &Chain) -> Result<()> {
    for &ri in &chain.members {
        let r = &stages[ri];
        if r.kind != Kind::Release || !r.is_rt() {
            continue;
        }
        for &wi in &chain.members {
            let w = &stages[wi];
            if w.kind != Kind::Worker || !w.is_rt() || !share_a_cpu(r, w) {
                continue;
            }
            if r.priority() <= w.priority() {
                return Err(fail(format!(
                    "chain {}: release stage {} does not run above worker {} on a cpu they \
                     share. A release thread below the work it releases hands it on late",
                    chain.name,
                    at(r),
                    at(w)
                )));
            }
        }
    }
    Ok(())
}

// On a shared cpu the more critical chain comes first, whole. A stage's criticality is the
// highest among the chains it sits on.
fn check_criticality(stages: &[Stage], crit: &[i32]) -> Result<()> {
    for (a, sa) in stages.iter().enumerate() {
        for (b, sb) in stages.iter().enumerate() {
            if a == b || crit[a] <= crit[b] {
                continue;
            }
            if !sa.is_rt() || !sb.is_rt() || !share_a_cpu(sa, sb) {
                continue;
            }
            if sa.lowest_priority() <= sb.priority() {
                return Err(fail(format!(
                    "{} sits on a chain of criticality {} and does not run above {} (criticality \
                     {}) on a cpu they share. The more critical chain comes first on a shared cpu",
                    at(sa),
                    crit[a],
                    at(sb),
                    crit[b]
                )));
            }
        }
    }
    Ok(())
}

// A deadline stage runs its frames in the priorities below its own: its five levels, or capa_edf's
// jobs and the one below them that capa_edf moves jobs through. Another stage there on a shared cpu
// would run among those frames as if it had a deadline. Two deadline stages of different
// priorities on a shared cpu are kept apart by the order rules already, and refused here if not.
fn check_deadline_bands(stages: &[Stage]) -> Result<()> {
    for (i, s) in stages.iter().enumerate() {
        if !s.by_deadline() {
            continue;
        }
        for (j, t) in stages.iter().enumerate() {
            if i == j || !t.is_rt() || same_levels(s, t) || !share_a_cpu(s, t) {
                continue;
            }
            let low = s.lowest_priority();
            if t.priority() >= low && t.priority() < s.priority() {
                return Err(fail(format!(
                    "{} runs inside the band of {} on a cpu they share. A stage with deadline_ms \
                     runs its frames in the {} priorities below its own, which no other stage may \
                     take; give {} a priority outside {low} to {}",
                    at(t),
                    at(s),
                    DEADLINE_BAND - 1,
                    t.spelled(),
                    s.priority() - 1
                )));
            }
        }
    }
    Ok(())
}

// Gives the workers of each chain with a deadline that deadline, the shortest where a stage sits on
// several. A matched thread runs code capa cannot enter, so it keeps its one priority.
fn set_deadlines(stages: &mut [Stage], chains: &[Chain]) -> Result<()> {
    for chain in chains {
        if chain.deadline_ms == 0 {
            continue;
        }
        let mut any = false;
        for &i in &chain.members {
            let s = &mut stages[i];
            if s.external || s.kind != Kind::Worker || !s.matcher.is_empty() || !s.is_rt() {
                continue;
            }
            if s.opts.policy != Policy::Fifo {
                return Err(fail(format!(
                    "chain {} has deadline_ms, and {} is rr: the timeslice would mix frames of \
                     one level. Use fifo",
                    chain.name,
                    s.spelled()
                )));
            }
            if s.opts.children == Children::Inherit {
                return Err(fail(format!(
                    "chain {} has deadline_ms, and {} has children: inherit. A child would keep \
                     the priority of the moment it was started",
                    chain.name,
                    s.spelled()
                )));
            }
            if s.opts.priority < DEADLINE_BAND {
                return Err(fail(format!(
                    "chain {} has deadline_ms, which reserves the {} priorities below {}; give it \
                     {DEADLINE_BAND} or more",
                    chain.name,
                    DEADLINE_BAND - 1,
                    at(s)
                )));
            }
            s.deadline_ms = if s.by_deadline() {
                s.deadline_ms.min(chain.deadline_ms)
            } else {
                chain.deadline_ms
            };
            any = true;
        }
        if !any {
            return Err(fail(format!(
                "chain {} has deadline_ms, but no worker that capa sets to fifo to use it",
                chain.name
            )));
        }
    }
    Ok(())
}

// On a shared cpu, levels order frames only among stages that have the same ones: the same
// priority, and the same time to a level, so that comes from the longest deadline of them all.
fn set_deadline_steps(stages: &mut [Stage], crit: &[i32]) -> Result<()> {
    for (a, x) in stages.iter().enumerate() {
        for (b, y) in stages.iter().enumerate().skip(a + 1) {
            if x.by_deadline()
                && y.by_deadline()
                && crit[a] == crit[b]
                && share_a_cpu(x, y)
                && x.priority() != y.priority()
            {
                return Err(fail(format!(
                    "{} and {} are ordered by their chains' deadline_ms on a cpu they share, so \
                     they need the same priority",
                    at(x),
                    at(y)
                )));
            }
        }
    }
    let mut longest: Vec<i64> = stages.iter().map(|s| s.deadline_ms).collect();
    // Stages that meet on no cpu may both meet a third, hence the passes; each raises one or ends
    // it. At most one pass per stage raises anything, so the loop ends.
    let mut raised = true;
    while raised {
        raised = false;
        for a in 0..stages.len() {
            for b in 0..stages.len() {
                if longest[a] < longest[b]
                    && same_levels(&stages[a], &stages[b])
                    && share_a_cpu(&stages[a], &stages[b])
                {
                    longest[a] = longest[b];
                    raised = true;
                }
            }
        }
    }
    for (s, ms) in stages.iter_mut().zip(longest) {
        s.deadline_step_ns = ms.saturating_mul(1_000_000) / i64::from(2 * DEADLINE_LEVELS);
    }
    Ok(())
}

// The stages set_deadline_steps links, numbered by component in file order, so every process that
// loads the file numbers them alike, and the cpus each group pins.
fn set_deadline_groups(stages: &mut [Stage]) {
    let mut next = 0;
    for first in 0..stages.len() {
        if !stages[first].by_deadline() || stages[first].deadline_group >= 0 {
            continue;
        }
        stages[first].deadline_group = next;
        let mut todo = vec![first];
        let mut members = vec![first];
        while let Some(a) = todo.pop() {
            for b in 0..stages.len() {
                if stages[b].deadline_group < 0
                    && same_levels(&stages[a], &stages[b])
                    && share_a_cpu(&stages[a], &stages[b])
                {
                    stages[b].deadline_group = next;
                    todo.push(b);
                    members.push(b);
                }
            }
        }
        let mut cpus: Vec<u32> = Vec::new();
        let mut any = false;
        for &m in &members {
            any = any || stages[m].opts.cpus.is_empty();
            for &c in &stages[m].opts.cpus {
                if !cpus.contains(&c) {
                    cpus.push(c);
                }
            }
        }
        let count = if any {
            0
        } else {
            i32::try_from(cpus.len()).unwrap_or(i32::MAX)
        };
        for &m in &members {
            stages[m].deadline_group_cpus = count;
        }
        next += 1;
    }
}

fn rt_worker(s: &Stage) -> bool {
    !s.external && s.kind == Kind::Worker && s.is_rt()
}

fn pinned_together(a: &Stage, b: &Stage) -> bool {
    a.opts.cpus.iter().any(|c| b.opts.cpus.contains(c))
}

// Under SCHED_FIFO the first of two RT workers on one core holds it until it blocks, and nohz_full
// wants one runnable task. Refused only for a hard chain: under soft RT it is ordinary Linux.
// Release threads block at once and do not count.
fn check_cpu_exclusivity(stages: &[Stage]) -> Result<()> {
    for (i, a) in stages.iter().enumerate() {
        for b in &stages[i + 1..] {
            if !rt_worker(a) || !rt_worker(b) || !pinned_together(a, b) {
                continue;
            }
            if a.strict != Strictness::Hard && b.strict != Strictness::Hard {
                continue;
            }
            return Err(fail(format!(
                "stages {} and {} are both RT workers pinned to the same cpu. SCHED_FIFO has no \
                 timeslice, so one holds the core until it blocks; a hard chain gets one RT \
                 worker per core. Give them separate cpus, or declare the chain soft",
                a.spelled(),
                b.spelled()
            )));
        }
    }
    Ok(())
}

/// The stages and chains of the file's text, before the rules that need them all.
fn read_chains(
    root: &Node,
    path: &str,
    spec: &mut Spec,
    chains: &mut Vec<Chain>,
    crit: &mut Vec<i32>,
) -> Parsed<()> {
    if root.get("chains").is_some() {
        return Err(fail(format!(
            "'{path}': chains moved under capa: (capa: {{chains: ...}})"
        ))
        .into());
    }
    // orma's diagnostic rules may share the file under `orma`; capa does not read them.
    reject_unknown_keys(root, &["capa", "orma"], "the file root")?;
    let Some(capa) = root.get("capa").filter(|c| c.is_map()) else {
        return Err(fail(format!("'{path}' has no capa mapping")).into());
    };
    reject_unknown_keys(capa, &["chains"], "capa")?;
    let Some(all) = capa.get("chains").filter(|c| c.is_map()) else {
        return Err(fail(format!("'{path}' has no capa.chains mapping")).into());
    };
    for (k, body) in all.entries() {
        let mut chain = Chain {
            name: k.as_string()?,
            members: Vec::new(),
            deadline_ms: 0,
        };
        if !body.is_map() {
            return Err(fail(format!("chain {} is not a mapping", chain.name)).into());
        }
        reject_unknown_keys(
            body,
            &["target", "stages", "criticality", "deadline_ms"],
            &format!("chain {}", chain.name),
        )?;
        let strict = parse_target(body, &chain.name)?;
        let criticality = match body.get("criticality") {
            Some(c) => c.as_i32()?,
            None => 0,
        };
        if criticality < 0 {
            return Err(fail(format!(
                "chain {}: criticality must be 0 or more",
                chain.name
            ))
            .into());
        }
        if let Some(d) = body.get("deadline_ms") {
            chain.deadline_ms = i64::from(d.as_i32()?);
            if chain.deadline_ms <= 0 {
                return Err(fail(format!(
                    "chain {}: deadline_ms must be more than 0",
                    chain.name
                ))
                .into());
            }
            if strict == Strictness::Hard {
                return Err(fail(format!(
                    "chain {} is hard, so each of its workers has a cpu to itself and deadline_ms \
                     has no other stage to order it with; declare the chain soft or drop \
                     deadline_ms",
                    chain.name
                ))
                .into());
            }
        }
        let stages = body.get("stages").filter(|s| s.is_seq() && s.size() > 0);
        let Some(stages) = stages else {
            return Err(fail(format!("chain {} has no stages sequence", chain.name)).into());
        };
        for n in stages.items()? {
            let mut st = parse_stage(n, &chain.name)?;
            st.strict = strict;
            let dup = spec
                .stages
                .iter()
                .position(|s| s.node == st.node && s.group == st.group && s.name == st.name);
            let Some(index) = dup else {
                chain.members.push(spec.stages.len());
                crit.push(criticality);
                spec.stages.push(st);
                continue;
            };
            // One stage on two chains is normal (a camera feeding control and logging). Two chains
            // asking it to run differently is the conflict, and only a file holding both sees it.
            let earlier = &mut spec.stages[index];
            if !same_declaration(earlier, &st) {
                return Err(fail(format!(
                    "stage {} is declared differently by chains {} and {}",
                    st.spelled(),
                    earlier.chain,
                    st.chain
                ))
                .into());
            }
            if strict == Strictness::Hard {
                earlier.strict = Strictness::Hard;
            }
            crit[index] = crit[index].max(criticality);
            chain.members.push(index);
        }
        chains.push(chain);
    }
    Ok(())
}

impl Spec {
    pub fn load(path: &str) -> Result<Spec> {
        let text = std::fs::read(path)
            .map_err(|_| fail(format!("cannot read '{path}': bad file: {path}")))?;
        // yaml-rust2 reads a NUL as the end of the stream, which would drop the rest of the file
        // without an error; yaml-cpp read past one.
        if let Some(at) = text.iter().position(|&c| c == 0) {
            return Err(fail(format!(
                "cannot read '{path}': a NUL byte at byte {at}"
            )));
        }
        let root = yaml::load(&String::from_utf8_lossy(&text))
            .map_err(|e| fail(format!("cannot read '{path}': {e}")))?;
        if !root.is_map() {
            return Err(fail(format!("'{path}' is not a mapping")));
        }
        let mut spec = Spec::default();
        let mut chains = Vec::new();
        let mut crit = Vec::new();
        match read_chains(&root, path, &mut spec, &mut chains, &mut crit) {
            Ok(()) => {}
            Err(Bad::Rule(e)) => return Err(e),
            Err(Bad::Yaml(r)) => return Err(fail(format!("'{path}': {}", r.0))),
        }

        // Messages, the claims of this process, the records and the daemon all name a stage by
        // how it is spelled, so two stages spelled alike would be taken for one.
        let mut spelled: BTreeMap<String, usize> = BTreeMap::new();
        for (i, st) in spec.stages.iter().enumerate() {
            let name = st.spelled();
            if let Some(&first) = spelled.get(&name) {
                let which = |x: &Stage| {
                    format!(
                        "node {}{}",
                        x.node,
                        if x.group.is_empty() {
                            " (default group)".to_owned()
                        } else {
                            format!(" group {}", x.group)
                        }
                    )
                };
                return Err(fail(format!(
                    "two stages are both named {name}: {} and {}; rename one so each stage has its \
                     own name",
                    which(&spec.stages[first]),
                    which(st)
                )));
            }
            spelled.insert(name, i);
        }

        for (i, a) in spec.stages.iter().enumerate() {
            for b in &spec.stages[i + 1..] {
                if a.holds.is_empty() || a.node != b.node || a.holds != b.holds {
                    continue;
                }
                return Err(fail(format!(
                    "stages {} and {} hold the same thing, so both would name one group",
                    a.spelled(),
                    b.spelled()
                )));
            }
        }

        set_deadlines(&mut spec.stages, &chains)?;
        set_deadline_steps(&mut spec.stages, &crit)?;
        set_deadline_groups(&mut spec.stages);
        for chain in &chains {
            check_flow(&spec.stages, chain)?;
            check_release(&spec.stages, chain)?;
        }
        check_criticality(&spec.stages, &crit)?;
        check_deadline_bands(&spec.stages)?;
        check_cpu_exclusivity(&spec.stages)?;
        spec.chains = chains.into_iter().map(|c| c.members).collect();
        Ok(spec)
    }

    /// The file `CAPA_SPEC` names, or an empty spec when it names none.
    pub fn load_env() -> Result<Spec> {
        match std::env::var("CAPA_SPEC") {
            Ok(p) if !p.is_empty() => Spec::load(&p),
            _ => Ok(Spec::default()),
        }
    }

    pub fn find(&self, target: &str, group: &str) -> Option<usize> {
        let node = target.starts_with('/');
        self.stages.iter().position(|st| {
            if node {
                st.node == target && st.group == group
            } else {
                st.name == target && group.is_empty()
            }
        })
    }

    pub fn stage(&self, target: &str, group: &str) -> Result<usize> {
        self.find(target, group).ok_or_else(|| {
            fail(format!(
                "no stage '{target}{}' in the spec; a label the file never names is a typo, and \
                 applying nothing would hide it",
                if group.is_empty() {
                    String::new()
                } else {
                    format!("/{group}")
                }
            ))
        })
    }

    pub fn external(&self) -> Vec<usize> {
        (0..self.stages.len())
            .filter(|&i| self.stages[i].external)
            .collect()
    }

    /// The stage declared for each callback group of `node` in `groups` (C++ `Spec::declared`).
    pub fn declared(&self, node: &str, groups: &[GroupContent]) -> Result<Vec<Option<usize>>> {
        let mut out: Vec<Option<usize>> = vec![None; groups.len()];
        for (i, st) in self.stages.iter().enumerate() {
            if st.node != node || st.external || !st.matcher.is_empty() {
                continue;
            }
            if st.holds.is_empty() && !st.group.is_empty() {
                continue;
            }
            let hit: Vec<usize> = (0..groups.len())
                .filter(|&g| {
                    if st.holds.is_empty() {
                        groups[g].is_default
                    } else if st.holds.subscription.is_empty() {
                        groups[g].services.contains(&st.holds.service)
                    } else {
                        groups[g].subscriptions.contains(&st.holds.subscription)
                    }
                })
                .collect();
            if hit.len() > 1 {
                return Err(fail(format!(
                    "stage {} names {} callback groups of {node}; refusing to guess",
                    st.spelled(),
                    hit.len()
                )));
            }
            let Some(&g) = hit.first() else {
                continue;
            };
            if let Some(other) = out[g] {
                return Err(fail(format!(
                    "stages {} and {} both name one callback group of {node}; one group is one \
                     thread",
                    self.stages[other].spelled(),
                    st.spelled()
                )));
            }
            out[g] = Some(i);
        }
        Ok(out)
    }
}

/// What one callback group of a node holds, as `Spec::declared` reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupContent {
    pub is_default: bool,
    pub subscriptions: Vec<String>,
    pub services: Vec<String>,
}

impl Stage {
    /// Refuses an external stage, which capa does not set, naming the function it was handed to.
    pub fn reject_external(&self, caller: &str) -> Result<()> {
        if !self.external {
            return Ok(());
        }
        Err(Error::invalid(format!(
            "capa: stage {} is declared external, so capa does not set it; do not hand it to \
             {caller}",
            self.spelled()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_text(text: &str) -> Result<Spec> {
        let dir = std::env::temp_dir().join(format!("capa_spec_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let path = dir.join(format!(
            "{:x}.yaml",
            text.len() * 31 + text.bytes().map(usize::from).sum::<usize>()
        ));
        std::fs::write(&path, text).expect("the file writes");
        let r = Spec::load(path.to_str().expect("a UTF-8 path"));
        let _ = std::fs::remove_file(&path);
        r
    }

    fn error(text: &str) -> String {
        load_text(text).err().map(|e| e.what).unwrap_or_default()
    }

    #[test]
    fn a_shared_stage_takes_the_stricter_target_and_the_higher_criticality() {
        let spec = load_text(
            "capa:\n  chains:\n    a:\n      target: hard\n      criticality: 2\n      stages:\n\
             \x20       - {node: /cam, group: grab, policy: fifo, priority: 55, cpus: [2]}\n\
             \x20   b:\n      target: soft\n      stages:\n\
             \x20       - {node: /cam, group: grab, policy: fifo, priority: 55, cpus: [2]}\n\
             \x20       - {node: /log, policy: other}\n",
        )
        .expect("the file loads");
        assert_eq!(spec.stages.len(), 2);
        assert_eq!(spec.stages[0].strict, Strictness::Hard);
        assert_eq!(spec.chains, vec![vec![0], vec![0, 1]]);
        assert_eq!(spec.find("/cam", "grab"), Some(0));
        assert_eq!(spec.find("/log", ""), Some(1));
        assert!(spec.stage("/cam", "x").is_err());
    }

    #[test]
    fn a_shared_stage_may_list_its_cpus_in_another_order() {
        let two = |one: &str, other: &str, key: &str| {
            load_text(&format!(
                "capa:\n  chains:\n    a:\n      target: soft\n      stages:\n        \
                 - {{node: /s, policy: fifo, priority: 20, cpus: [0], {key}: {one}}}\n    \
                 b:\n      target: soft\n      stages:\n        \
                 - {{node: /s, policy: fifo, priority: 20, cpus: [0], {key}: {other}}}\n"
            ))
        };
        assert!(two("[2, 3]", "[3, 2]", "children_cpus").is_ok());
        assert!(two("[2, 3]", "[2, 4]", "children_cpus").is_err());
        let cpus = |one: &str, other: &str| {
            load_text(&format!(
                "capa:\n  chains:\n    a:\n      target: soft\n      stages:\n        \
                 - {{node: /s, policy: fifo, priority: 20, cpus: {one}}}\n    \
                 b:\n      target: soft\n      stages:\n        \
                 - {{node: /s, policy: fifo, priority: 20, cpus: {other}}}\n"
            ))
        };
        assert!(cpus("[2, 3]", "[3, 2]").is_ok());
        assert!(cpus("[2, 3]", "[2]").is_err());
    }

    #[test]
    fn deadline_steps_and_groups_come_from_the_file() {
        let spec = load_text(
            "capa:\n  chains:\n    a:\n      target: soft\n      deadline_ms: 40\n      stages:\n\
             \x20       - {node: /a, policy: fifo, priority: 20, cpus: [1]}\n\
             \x20   b:\n      target: soft\n      deadline_ms: 100\n      stages:\n\
             \x20       - {node: /b, policy: fifo, priority: 20, cpus: [1]}\n",
        )
        .expect("the file loads");
        assert_eq!(spec.stages[0].deadline_ms, 40);
        assert_eq!(spec.stages[0].deadline_step_ns, 10_000_000);
        assert_eq!(spec.stages[0].deadline_group, 0);
        assert_eq!(spec.stages[1].deadline_group, 0);
        assert_eq!(spec.stages[1].deadline_group_cpus, 1);
    }

    #[test]
    fn a_bad_value_names_the_file_and_its_place() {
        let e = error(
            "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n        - {node: /a, priority: x}\n",
        );
        assert!(e.contains("bad conversion"), "{e}");
        assert!(e.starts_with("capa: spec: '"), "{e}");
        assert!(error("[a, b]: 1\ncapa: {chains: {}}\n").contains("bad conversion"));
        assert!(error("a: [").starts_with("capa: spec: cannot read '"));
        let nul = error("capa:\n  chains: {}\n\0  x: 1\n");
        assert!(nul.contains("a NUL byte at byte 19"), "{nul}");
        let missing = Spec::load("/nonexistent/x.yaml").err().map(|e| e.what);
        assert_eq!(
            missing.as_deref(),
            Some("capa: spec: cannot read '/nonexistent/x.yaml': bad file: /nonexistent/x.yaml")
        );
    }

    #[test]
    fn declared_resolves_the_default_group_and_holds() {
        let spec = load_text(
            "capa:\n  chains:\n    c:\n      target: soft\n      stages:\n\
             \x20       - {node: /n}\n\
             \x20       - {node: /n, group: w, holds: {subscription: /t}}\n",
        )
        .expect("the file loads");
        let groups = [
            GroupContent {
                is_default: true,
                ..GroupContent::default()
            },
            GroupContent {
                subscriptions: vec!["/t".to_owned()],
                ..GroupContent::default()
            },
        ];
        assert_eq!(spec.declared("/n", &groups), Ok(vec![Some(0), Some(1)]));
        let twice = [groups[1].clone(), groups[1].clone()];
        assert!(spec.declared("/n", &twice).is_err());
    }
}
