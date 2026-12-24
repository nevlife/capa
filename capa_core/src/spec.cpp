#include "capa/spec.hpp"

#include "capa_edf.h"
#include "host.hpp"
#include "parse_number.hpp"
#include "record.hpp"

#include <dirent.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <sys/ioctl.h>
#include <unistd.h>
#include <yaml-cpp/yaml.h>

#include <algorithm>
#include <atomic>
#include <cerrno>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
#include <mutex>
#include <optional>
#include <set>
#include <system_error>
#include <thread>
#include <utility>

namespace capa
{

namespace detail
{

auto chains(const Spec & spec) -> const std::vector<std::vector<std::size_t>> &
{
  return spec.chains_;
}

auto stage_name(const Stage & stage) -> std::string
{
  if (!stage.name.empty()) {
    return stage.name;
  }
  return stage.node + (stage.group.empty() ? "" : "/" + stage.group);
}

auto reject_external(const Stage & stage, const char * caller) -> Result<void>
{
  if (!stage.external) {
    return {};
  }
  return Error{
    ErrorKind::InvalidArgument, "capa: stage " + stage_name(stage) +
                                  " is declared external, so capa does not set it; do not hand it "
                                  "to " +
                                  caller};
}

auto lowest_priority(const Stage & stage) -> int
{
  const int own = stage.external ? stage.expect_priority : stage.opts.priority;
  return own - (stage.deadline.count() > 0 ? kDeadlineBand - 1 : 0);
}

}  // namespace detail

namespace
{

auto fail(const std::string & why) -> Error
{
  return {ErrorKind::Failed, "capa: spec: " + why};
}

// Every key a node may carry is listed, and anything else is refused. That is why the file has no
// version field: a version number announces a schema change but says nothing about `priorty`.
auto reject_unknown_keys(
  const YAML::Node & map, const std::set<std::string> & known,
  const std::string & where) -> Result<void>
{
  for (const auto & kv : map) {
    const auto key = kv.first.as<std::string>();
    if (known.count(key) == 0) {
      return fail("unknown key '" + key + "' in " + where);
    }
  }
  return {};
}

auto parse_policy(const std::string & s, const std::string & where) -> Result<Policy>
{
  if (s == "inherit") {
    return Policy::Inherit;
  }
  if (s == "other") {
    return Policy::Other;
  }
  if (s == "fifo") {
    return Policy::Fifo;
  }
  if (s == "rr") {
    return Policy::RoundRobin;
  }
  return fail("unknown policy '" + s + "' in " + where + " (inherit / other / fifo / rr)");
}

auto parse_kind(const std::string & s, const std::string & where) -> Result<Kind>
{
  if (s == "worker") {
    return Kind::Worker;
  }
  if (s == "release") {
    return Kind::Release;
  }
  return fail("unknown kind '" + s + "' in " + where + " (worker / release)");
}

auto parse_children(const std::string & s, const std::string & where) -> Result<Children>
{
  if (s == "reset") {
    return Children::Reset;
  }
  if (s == "inherit") {
    return Children::Inherit;
  }
  return fail("unknown children '" + s + "' in " + where + " (reset / inherit)");
}

auto parse_target(const YAML::Node & chain, const std::string & where) -> Result<Strictness>
{
  if (!chain["target"]) {
    return fail("chain " + where + " has no target (hard / soft)");
  }
  const auto t = chain["target"].as<std::string>();
  if (t == "hard") {
    return Strictness::Hard;
  }
  if (t == "soft") {
    return Strictness::Soft;
  }
  return fail("unknown target '" + t + "' in chain " + where + " (hard / soft)");
}

// A SCHED_OTHER thread takes no part in RT priority, so it sits outside every ordering rule.
// Requiring it to keep climbing would reject a soft consumer at the end of a chain.
auto is_rt(const Stage & s) -> bool
{
  if (s.external) {
    return s.expect_priority > 0;
  }
  return s.opts.policy == Policy::Fifo || s.opts.policy == Policy::RoundRobin;
}

auto priority(const Stage & s) -> int
{
  return s.external ? s.expect_priority : s.opts.priority;
}

auto by_deadline(const Stage & s) -> bool
{
  return s.deadline.count() > 0;
}

// Two stages whose levels are compared with each other: any order between them is by deadline.
auto same_levels(const Stage & a, const Stage & b) -> bool
{
  return by_deadline(a) && by_deadline(b) && priority(a) == priority(b);
}

// No cpus means any cpu, and an external stage's cpus are not in the file: both may land on any
// core, so both are treated as sharing every one.
auto share_a_cpu(const Stage & a, const Stage & b) -> bool
{
  if (a.external || b.external || a.opts.cpus.empty() || b.opts.cpus.empty()) {
    return true;
  }
  for (auto c : a.opts.cpus) {
    if (std::find(b.opts.cpus.begin(), b.opts.cpus.end(), c) != b.opts.cpus.end()) {
      return true;
    }
  }
  return false;
}

auto parse_holds(const YAML::Node & h, Stage & st, const std::string & chain) -> Result<void>
{
  const std::string where = detail::stage_name(st) + " in chain " + chain;
  if (!h.IsMap()) {
    return fail("stage " + where + ": holds is not a mapping");
  }
  if (auto r = reject_unknown_keys(h, {"subscription", "service"}, "the holds of stage " + where);
      !r) {
    return r;
  }
  if (h["subscription"]) {
    st.holds.subscription = h["subscription"].as<std::string>();
  }
  if (h["service"]) {
    st.holds.service = h["service"].as<std::string>();
  }
  const std::string name = st.holds.subscription.empty() ? st.holds.service : st.holds.subscription;
  if (h.size() != 1 || name.empty() || name.front() != '/') {
    return fail(
      "stage " + where +
      ": holds is {subscription: <topic>} or {service: <name>}, one resolved name starting with "
      "'/'");
  }
  if (st.group.empty()) {
    return fail(
      "stage " + where +
      ": holds needs a group label; the label names the stage, holds finds its group");
  }
  return {};
}

auto parse_stage(const YAML::Node & n, const std::string & chain) -> Result<Stage>
{
  if (!n.IsMap()) {
    return fail("a stage in chain " + chain + " is not a mapping");
  }
  if (auto r = reject_unknown_keys(
        n,
        {"node", "group", "holds", "name", "kind", "external", "expect_priority", "policy",
         "priority", "cpus", "children", "match", "children_cpus"},
        "a stage of chain " + chain);
      !r) {
    return r.error();
  }

  Stage st;
  st.chain = chain;
  if (n["node"] && n["name"]) {
    return fail("a stage in chain " + chain + " has both node and name");
  }
  if (n["name"]) {
    st.name = n["name"].as<std::string>();
    if (st.name.empty() || st.name.front() == '/') {
      return fail(
        "stage name '" + st.name + "' in chain " + chain +
        " must be non-empty and must not start with '/', which is how node stages are spelled");
    }
    if (n["group"] || n["holds"]) {
      return fail("stage " + st.name + " in chain " + chain + " is a name, not a node");
    }
  } else if (n["node"]) {
    st.node = n["node"].as<std::string>();
    if (st.node.empty() || st.node.front() != '/') {
      return fail(
        "stage node '" + st.node + "' in chain " + chain + " must be a fully-qualified name");
    }
    if (n["group"]) {
      st.group = n["group"].as<std::string>();
    }
    if (n["holds"]) {
      if (auto r = parse_holds(n["holds"], st, chain); !r) {
        return r.error();
      }
    }
  } else {
    return fail("a stage in chain " + chain + " has neither node nor name");
  }
  const std::string where = detail::stage_name(st);

  if (n["kind"]) {
    auto kind = parse_kind(n["kind"].as<std::string>(), where);
    if (!kind) {
      return kind.error();
    }
    st.kind = *kind;
  }

  st.external = n["external"] && n["external"].as<bool>();
  if (st.external) {
    if (n["policy"] || n["priority"] || n["cpus"] || n["children"] || n["children_cpus"]) {
      return fail(
        "external stage " + where +
        " must not carry policy/priority/cpus/children; capa does not set it. Use "
        "expect_priority to record what it should already be running at");
    }
    if (n["match"] || n["holds"]) {
      return fail(
        "external stage " + where +
        " must not carry match or holds: both pick a thread to set, and external says nobody "
        "sets it");
    }
    if (n["expect_priority"]) {
      st.expect_priority = n["expect_priority"].as<int>();
    }
    if (st.expect_priority < 0 || st.expect_priority > 99) {
      return fail(
        "external stage " + where + ": expect_priority " + std::to_string(st.expect_priority) +
        " is outside 1..99 (0 = not declared)");
    }
    return st;
  }

  if (n["expect_priority"]) {
    return fail(
      "stage " + where +
      " is not external, so expect_priority does not apply; capa sets this thread and reads "
      "back what it got");
  }
  if (n["policy"]) {
    auto policy = parse_policy(n["policy"].as<std::string>(), where);
    if (!policy) {
      return policy.error();
    }
    st.opts.policy = *policy;
  }
  if (n["priority"]) {
    st.opts.priority = n["priority"].as<int>();
  }
  if (n["cpus"]) {
    for (const auto & c : n["cpus"]) {
      st.opts.cpus.push_back(c.as<std::uint32_t>());
    }
  }
  if (n["children"]) {
    auto children = parse_children(n["children"].as<std::string>(), where);
    if (!children) {
      return children.error();
    }
    st.opts.children = *children;
  }
  if (auto valid = st.opts.validate(); !valid) {
    return fail("stage " + where + ": " + valid.error().what);
  }
  if (n["match"]) {
    const YAML::Node & m = n["match"];
    if (!m.IsMap()) {
      return fail("stage " + where + ": match is not a mapping");
    }
    if (auto r = reject_unknown_keys(
          m, {"irq", "process", "arg", "thread"}, "the match of stage " + where);
        !r) {
      return r.error();
    }
    for (const auto & [key, field] :
         {std::pair{"irq", &st.match.irq},
          {"process", &st.match.process},
          {"arg", &st.match.arg},
          {"thread", &st.match.thread}}) {
      if (!m[key]) {
        continue;
      }
      *field = m[key].as<std::string>();
      // The daemon's state file is one line per thread, tab-separated.
      if (field->find_first_of("\t\n") != std::string::npos) {
        return fail("stage " + where + ": match " + key + " holds a tab or newline");
      }
    }
    const bool by_irq = !st.match.irq.empty();
    const bool by_process =
      !st.match.thread.empty() && (!st.match.process.empty() || !st.match.arg.empty());
    if (by_irq == by_process || (by_irq && (m["process"] || m["arg"] || m["thread"]))) {
      return fail(
        "stage " + where +
        ": match is either {irq: <name>} or {process: <comm>, arg: <argv element>, thread: "
        "<comm>} with thread and at least one of process and arg");
    }
    if (n["holds"]) {
      return fail(
        "stage " + where +
        ": holds picks a group thread that binds itself, and match one the daemon sets");
    }
    if (st.opts.policy == Policy::Inherit && st.opts.cpus.empty()) {
      return fail(
        "stage " + where +
        ": a matched stage with no policy and no cpus gives the daemon nothing to set");
    }
  }
  if (n["children_cpus"]) {
    for (const auto & c : n["children_cpus"]) {
      st.children_cpus.push_back(c.as<std::uint32_t>());
    }
    if (st.opts.cpus.empty() || st.opts.children != Children::Reset) {
      return fail(
        "stage " + where +
        ": children_cpus moves reset children off the stage's cpus, so it needs cpus and "
        "children: reset");
    }
    for (auto c : st.children_cpus) {
      if (c >= 1024) {
        return fail(
          "stage " + where + ": children_cpus " + std::to_string(c) + " is past the cpu set");
      }
      if (std::find(st.opts.cpus.begin(), st.opts.cpus.end(), c) != st.opts.cpus.end()) {
        return fail(
          "stage " + where + ": children_cpus includes cpu " + std::to_string(c) +
          ", one of the stage's own; the children would stay where they are");
      }
    }
  }
  return st;
}

auto same_declaration(const Stage & a, const Stage & b) -> bool
{
  return a.kind == b.kind && a.external == b.external && a.expect_priority == b.expect_priority &&
         a.opts.policy == b.opts.policy && a.opts.priority == b.opts.priority &&
         a.opts.cpus == b.opts.cpus && a.opts.children == b.opts.children &&
         a.match.irq == b.match.irq && a.match.process == b.match.process &&
         a.match.arg == b.match.arg && a.match.thread == b.match.thread &&
         a.holds.subscription == b.holds.subscription && a.holds.service == b.holds.service &&
         a.children_cpus == b.children_cpus;
}

struct Chain
{
  std::string name;
  std::vector<std::size_t> members;  // indices into the spec's stages, in flow order
  std::chrono::milliseconds deadline{0};
};

auto at(const Stage & s) -> std::string
{
  return detail::stage_name(s) + " (" +
         (by_deadline(s) ? std::to_string(detail::lowest_priority(s)) + " to " : std::string()) +
         std::to_string(priority(s)) + ")";
}

// A SCHED_OTHER stage that wakes the RT stages after it on a cpu they share is preempted by the
// first one it wakes and, not being RT, is not pushed to a free cpu: the rest wait out that
// stage's work. This was measured only with both stages pinned, so unpinned ones are left out.
auto check_other_feeds_rt(const std::vector<Stage> & stages, const Chain & chain, std::size_t i)
  -> Result<void>
{
  const Stage & up = stages[chain.members[i]];
  if (
    up.kind != Kind::Worker || up.external || up.opts.policy != Policy::Other ||
    up.opts.cpus.empty()) {
    return {};
  }
  for (std::size_t j = i + 1; j < chain.members.size(); ++j) {
    const Stage & down = stages[chain.members[j]];
    if (
      down.kind != Kind::Worker || !is_rt(down) || down.opts.cpus.empty() ||
      !share_a_cpu(up, down)) {
      continue;
    }
    return fail(
      "chain " + chain.name + ": " + detail::stage_name(up) + " is not RT and feeds " + at(down) +
      " on a cpu they share. The first stage it wakes there preempts it, and the stages it has "
      "not woken yet wait for that one's work; make it RT or move it off that cpu");
  }
  return {};
}

// Upstream must not preempt downstream where the two can meet on a cpu: a new instance's early
// stage would overtake the previous instance's late one. Equal is fine, since FIFO does not
// preempt at equal priority. Stages on disjoint cpus never preempt each other, so no rule binds
// them.
auto check_flow(const std::vector<Stage> & stages, const Chain & chain) -> Result<void>
{
  for (std::size_t i = 0; i < chain.members.size(); ++i) {
    const Stage & up = stages[chain.members[i]];
    if (auto r = check_other_feeds_rt(stages, chain, i); !r) {
      return r;
    }
    if (up.kind != Kind::Worker || !is_rt(up)) {
      continue;
    }
    for (std::size_t j = i + 1; j < chain.members.size(); ++j) {
      const Stage & down = stages[chain.members[j]];
      if (down.kind != Kind::Worker || !is_rt(down) || !share_a_cpu(up, down)) {
        continue;
      }
      if (!same_levels(up, down) && detail::lowest_priority(down) < priority(up)) {
        return fail(
          "chain " + chain.name + ": " + at(up) + " runs above " + at(down) +
          ", which is downstream of it on a cpu they share. An upstream stage that preempts a "
          "downstream one starves it");
      }
    }
  }
  return {};
}

// A release thread only hands work on. Below the worker it feeds on the same cpu, the work is
// released late or a timer job is skipped.
auto check_release(const std::vector<Stage> & stages, const Chain & chain) -> Result<void>
{
  for (auto ri : chain.members) {
    const Stage & r = stages[ri];
    if (r.kind != Kind::Release || !is_rt(r)) {
      continue;
    }
    for (auto wi : chain.members) {
      const Stage & w = stages[wi];
      if (w.kind != Kind::Worker || !is_rt(w) || !share_a_cpu(r, w)) {
        continue;
      }
      if (priority(r) <= priority(w)) {
        return fail(
          "chain " + chain.name + ": release stage " + at(r) + " does not run above worker " +
          at(w) +
          " on a cpu they share. A release thread below the work it releases hands it "
          "on late");
      }
    }
  }
  return {};
}

// On a shared cpu the more critical chain comes first, whole. A stage's criticality is the
// highest among the chains it sits on.
auto check_criticality(const std::vector<Stage> & stages, const std::vector<int> & crit)
  -> Result<void>
{
  for (std::size_t a = 0; a < stages.size(); ++a) {
    for (std::size_t b = 0; b < stages.size(); ++b) {
      if (a == b || crit[a] <= crit[b]) {
        continue;
      }
      if (!is_rt(stages[a]) || !is_rt(stages[b]) || !share_a_cpu(stages[a], stages[b])) {
        continue;
      }
      if (detail::lowest_priority(stages[a]) <= priority(stages[b])) {
        return fail(
          at(stages[a]) + " sits on a chain of criticality " + std::to_string(crit[a]) +
          " and does not run above " + at(stages[b]) + " (criticality " + std::to_string(crit[b]) +
          ") on a cpu they share. The more critical chain comes first on a shared cpu");
      }
    }
  }
  return {};
}

// A deadline stage runs its frames in the priorities below its own: its five levels, or capa_edf's
// jobs and the one below them that capa_edf moves jobs through. Another stage there on a shared cpu
// would run among those frames as if it had a deadline. Two deadline stages of different
// priorities on a shared cpu are kept apart by the order rules already, and refused here if not.
auto check_deadline_bands(const std::vector<Stage> & stages) -> Result<void>
{
  for (const Stage & s : stages) {
    if (!by_deadline(s)) {
      continue;
    }
    for (const Stage & t : stages) {
      if (&t == &s || !is_rt(t) || same_levels(s, t) || !share_a_cpu(s, t)) {
        continue;
      }
      const int low = detail::lowest_priority(s);
      if (priority(t) >= low && priority(t) < priority(s)) {
        return fail(
          at(t) + " runs inside the band of " + at(s) +
          " on a cpu they share. A stage with "
          "deadline_ms runs its frames in the " +
          std::to_string(kDeadlineBand - 1) +
          " priorities below its own, which no other stage may take; give " +
          detail::stage_name(t) + " a priority outside " + std::to_string(low) + " to " +
          std::to_string(priority(s) - 1));
      }
    }
  }
  return {};
}

// Gives the workers of each chain with a deadline that deadline, the shortest where a stage sits on
// several. A matched thread runs code capa cannot enter, so it keeps its one priority.
auto set_deadlines(std::vector<Stage> & stages, const std::vector<Chain> & chains) -> Result<void>
{
  for (const Chain & chain : chains) {
    if (chain.deadline.count() == 0) {
      continue;
    }
    bool any = false;
    for (auto i : chain.members) {
      Stage & s = stages[i];
      if (s.external || s.kind != Kind::Worker || !s.match.empty() || !is_rt(s)) {
        continue;
      }
      if (s.opts.policy != Policy::Fifo) {
        return fail(
          "chain " + chain.name + " has deadline_ms, and " + detail::stage_name(s) +
          " is rr: the timeslice would mix frames of one level. Use fifo");
      }
      if (s.opts.children == Children::Inherit) {
        return fail(
          "chain " + chain.name + " has deadline_ms, and " + detail::stage_name(s) +
          " has children: inherit. A child would keep the priority of the moment it was started");
      }
      if (s.opts.priority < kDeadlineBand) {
        return fail(
          "chain " + chain.name + " has deadline_ms, which reserves the " +
          std::to_string(kDeadlineBand - 1) + " priorities below " + at(s) + "; give it " +
          std::to_string(kDeadlineBand) + " or more");
      }
      s.deadline = by_deadline(s) ? std::min(s.deadline, chain.deadline) : chain.deadline;
      any = true;
    }
    if (!any) {
      return fail(
        "chain " + chain.name + " has deadline_ms, but no worker that capa sets to fifo to use it");
    }
  }
  return {};
}

// On a shared cpu, levels order frames only among stages that have the same ones: the same
// priority, and the same time to a level, so that comes from the longest deadline of them all.
auto set_deadline_steps(std::vector<Stage> & stages, const std::vector<int> & crit) -> Result<void>
{
  for (std::size_t a = 0; a < stages.size(); ++a) {
    for (std::size_t b = a + 1; b < stages.size(); ++b) {
      const Stage & x = stages[a];
      const Stage & y = stages[b];
      if (
        by_deadline(x) && by_deadline(y) && crit[a] == crit[b] && share_a_cpu(x, y) &&
        priority(x) != priority(y)) {
        return fail(
          at(x) + " and " + at(y) +
          " are ordered by their chains' deadline_ms on a cpu they share, so they need the same "
          "priority");
      }
    }
  }
  std::vector<std::chrono::nanoseconds> longest;
  longest.reserve(stages.size());
  for (const Stage & s : stages) {
    longest.emplace_back(s.deadline);
  }
  // Stages that meet on no cpu may both meet a third, hence the passes; each raises one or ends it.
  for (bool raised = true; raised;) {
    raised = false;
    for (std::size_t a = 0; a < stages.size(); ++a) {
      for (std::size_t b = 0; b < stages.size(); ++b) {
        if (
          longest[a] < longest[b] && same_levels(stages[a], stages[b]) &&
          share_a_cpu(stages[a], stages[b])) {
          longest[a] = longest[b];
          raised = true;
        }
      }
    }
  }
  for (std::size_t i = 0; i < stages.size(); ++i) {
    stages[i].deadline_step = longest[i] / (2 * kDeadlineLevels);
  }
  return {};
}

// The stages set_deadline_steps links, numbered by component in file order, so every process that
// loads the file numbers them alike, and the cpus each group pins.
void set_deadline_groups(std::vector<Stage> & stages)
{
  int next = 0;
  std::vector<std::size_t> todo;
  std::vector<std::size_t> members;
  for (std::size_t first = 0; first < stages.size(); ++first) {
    if (!by_deadline(stages[first]) || stages[first].deadline_group >= 0) {
      continue;
    }
    stages[first].deadline_group = next;
    todo.assign(1, first);
    members.assign(1, first);
    while (!todo.empty()) {
      const std::size_t a = todo.back();
      todo.pop_back();
      for (std::size_t b = 0; b < stages.size(); ++b) {
        if (
          stages[b].deadline_group < 0 && same_levels(stages[a], stages[b]) &&
          share_a_cpu(stages[a], stages[b])) {
          stages[b].deadline_group = next;
          todo.push_back(b);
          members.push_back(b);
        }
      }
    }
    std::vector<std::uint32_t> cpus;
    bool any = false;
    for (auto m : members) {
      any = any || stages[m].opts.cpus.empty();
      for (auto c : stages[m].opts.cpus) {
        if (std::find(cpus.begin(), cpus.end(), c) == cpus.end()) {
          cpus.push_back(c);
        }
      }
    }
    for (auto m : members) {
      stages[m].deadline_group_cpus = any ? 0 : static_cast<int>(cpus.size());
    }
    ++next;
  }
}

auto rt_worker(const Stage & s) -> bool
{
  return !s.external && s.kind == Kind::Worker && is_rt(s);
}

auto pinned_together(const Stage & a, const Stage & b) -> bool
{
  for (auto c : a.opts.cpus) {
    if (std::find(b.opts.cpus.begin(), b.opts.cpus.end(), c) != b.opts.cpus.end()) {
      return true;
    }
  }
  return false;
}

// SCHED_FIFO has no timeslice, so of two RT workers pinned to one core the first there holds it
// until it blocks; splitting them into groups was meant to stop exactly that. It also breaks
// nohz_full, whose condition is at most one runnable task. Refused only when a hard chain is
// involved: under soft RT two RT threads on one core is ordinary Linux. Release threads are short
// and block at once, so they do not count.
auto check_cpu_exclusivity(const std::vector<Stage> & stages) -> Result<void>
{
  for (std::size_t i = 0; i < stages.size(); ++i) {
    for (std::size_t j = i + 1; j < stages.size(); ++j) {
      const Stage & a = stages[i];
      const Stage & b = stages[j];
      if (!rt_worker(a) || !rt_worker(b) || !pinned_together(a, b)) {
        continue;
      }
      if (a.strict != Strictness::Hard && b.strict != Strictness::Hard) {
        continue;
      }
      return fail(
        "stages " + detail::stage_name(a) + " and " + detail::stage_name(b) +
        " are both RT workers pinned to the same cpu. SCHED_FIFO has no timeslice, so one holds "
        "the core until it blocks; a hard chain gets one RT worker per core. Give them separate "
        "cpus, or declare the chain soft");
    }
  }
  return {};
}

}  // namespace

auto Spec::load(const std::string & path) -> Result<Spec>
{
  // yaml-cpp reports through exceptions; none leaves this function.
  YAML::Node root;
  try {
    root = YAML::LoadFile(path);
  } catch (const std::exception & e) {
    return fail("cannot read '" + path + "': " + e.what());
  }
  if (!root.IsMap()) {
    return fail("'" + path + "' is not a mapping");
  }

  Spec spec;
  std::vector<Chain> chains;
  std::vector<int> crit;
  try {
    if (root["chains"]) {
      return fail("'" + path + "': chains moved under capa: (capa: {chains: ...})");
    }
    // orma's diagnostic rules may share the file under `orma`; capa does not read them.
    if (auto r = reject_unknown_keys(root, {"capa", "orma"}, "the file root"); !r) {
      return r.error();
    }
    const YAML::Node capa = root["capa"];
    if (!capa || !capa.IsMap()) {
      return fail("'" + path + "' has no capa mapping");
    }
    if (auto r = reject_unknown_keys(capa, {"chains"}, "capa"); !r) {
      return r.error();
    }
    if (!capa["chains"] || !capa["chains"].IsMap()) {
      return fail("'" + path + "' has no capa.chains mapping");
    }
    for (const auto & kv : capa["chains"]) {
      Chain chain{kv.first.as<std::string>(), {}, {}};
      const YAML::Node & body = kv.second;
      if (!body.IsMap()) {
        return fail("chain " + chain.name + " is not a mapping");
      }
      if (auto r = reject_unknown_keys(
            body, {"target", "stages", "criticality", "deadline_ms"}, "chain " + chain.name);
          !r) {
        return r.error();
      }
      auto target = parse_target(body, chain.name);
      if (!target) {
        return target.error();
      }
      const Strictness strict = *target;
      const int criticality = body["criticality"] ? body["criticality"].as<int>() : 0;
      if (criticality < 0) {
        return fail("chain " + chain.name + ": criticality must be 0 or more");
      }
      if (body["deadline_ms"]) {
        chain.deadline = std::chrono::milliseconds(body["deadline_ms"].as<int>());
        if (chain.deadline.count() <= 0) {
          return fail("chain " + chain.name + ": deadline_ms must be more than 0");
        }
        if (strict == Strictness::Hard) {
          return fail(
            "chain " + chain.name +
            " is hard, so each of its workers has a cpu to itself and deadline_ms has no other "
            "stage to order it with; declare the chain soft or drop deadline_ms");
        }
      }
      if (!body["stages"] || !body["stages"].IsSequence() || body["stages"].size() == 0) {
        return fail("chain " + chain.name + " has no stages sequence");
      }

      for (const auto & n : body["stages"]) {
        auto parsed = parse_stage(n, chain.name);
        if (!parsed) {
          return parsed.error();
        }
        Stage st = *std::move(parsed);
        st.strict = strict;
        auto dup = std::find_if(spec.stages_.begin(), spec.stages_.end(), [&](const Stage & s) {
          return s.node == st.node && s.group == st.group && s.name == st.name;
        });
        if (dup == spec.stages_.end()) {
          chain.members.push_back(spec.stages_.size());
          crit.push_back(criticality);
          spec.stages_.push_back(std::move(st));
          continue;
        }
        // One stage on two chains is normal (a camera feeding control and logging). Two chains
        // asking it to run differently is the conflict, and only a file holding both sees it.
        if (!same_declaration(*dup, st)) {
          return fail(
            "stage " + detail::stage_name(st) + " is declared differently by chains " + dup->chain +
            " and " + st.chain);
        }
        const auto index = static_cast<std::size_t>(dup - spec.stages_.begin());
        if (strict == Strictness::Hard) {
          dup->strict = Strictness::Hard;
        }
        crit[index] = std::max(crit[index], criticality);
        chain.members.push_back(index);
      }
      chains.push_back(std::move(chain));
    }
  } catch (const YAML::Exception & e) {
    return fail("'" + path + "': " + e.what());
  }

  // Messages, the claims of this process, the records and the daemon all name a stage by how it
  // is spelled, so two stages spelled alike would be taken for one.
  std::map<std::string, const Stage *> spelled;
  for (const Stage & st : spec.stages_) {
    const auto [it, fresh] = spelled.emplace(detail::stage_name(st), &st);
    if (fresh) {
      continue;
    }
    auto which = [](const Stage & x) {
      return "node " + x.node + (x.group.empty() ? " (default group)" : " group " + x.group);
    };
    return fail(
      "two stages are both named " + it->first + ": " + which(*it->second) + " and " + which(st) +
      "; rename one so each stage has its own name");
  }

  for (std::size_t i = 0; i < spec.stages_.size(); ++i) {
    for (std::size_t j = i + 1; j < spec.stages_.size(); ++j) {
      const Stage & a = spec.stages_[i];
      const Stage & b = spec.stages_[j];
      if (
        a.holds.empty() || a.node != b.node || a.holds.subscription != b.holds.subscription ||
        a.holds.service != b.holds.service) {
        continue;
      }
      return fail(
        "stages " + detail::stage_name(a) + " and " + detail::stage_name(b) +
        " hold the same thing, so both would name one group");
    }
  }

  if (auto r = set_deadlines(spec.stages_, chains); !r) {
    return r.error();
  }
  if (auto r = set_deadline_steps(spec.stages_, crit); !r) {
    return r.error();
  }
  set_deadline_groups(spec.stages_);
  for (const auto & chain : chains) {
    if (auto r = check_flow(spec.stages_, chain); !r) {
      return r.error();
    }
    if (auto r = check_release(spec.stages_, chain); !r) {
      return r.error();
    }
  }
  if (auto r = check_criticality(spec.stages_, crit); !r) {
    return r.error();
  }
  if (auto r = check_deadline_bands(spec.stages_); !r) {
    return r.error();
  }
  if (auto r = check_cpu_exclusivity(spec.stages_); !r) {
    return r.error();
  }
  for (auto & chain : chains) {
    spec.chains_.push_back(std::move(chain.members));
  }
  return spec;
}

auto Spec::load() -> Result<Spec>
{
  const char * path = std::getenv("CAPA_SPEC");
  if (path == nullptr || *path == '\0') {
    return Spec{};
  }
  return load(path);
}

auto Spec::find(const std::string & target, const std::string & group) const noexcept
  -> const Stage *
{
  const bool node = !target.empty() && target.front() == '/';
  for (const auto & st : stages_) {
    if (node ? (st.node == target && st.group == group) : (st.name == target && group.empty())) {
      return &st;
    }
  }
  return nullptr;
}

auto Spec::stage(const std::string & target, const std::string & group) const
  -> Result<const Stage *>
{
  const Stage * st = find(target, group);
  if (st == nullptr) {
    return fail(
      "no stage '" + target + (group.empty() ? "" : "/" + group) +
      "' in the spec; a label the file never names is a typo, and applying nothing would hide it");
  }
  return st;
}

namespace
{
auto holds_it(const GroupContent & g, const Holds & h) -> bool
{
  const auto & names = h.subscription.empty() ? g.services : g.subscriptions;
  const auto & name = h.subscription.empty() ? h.service : h.subscription;
  return std::find(names.begin(), names.end(), name) != names.end();
}
}  // namespace

auto Spec::declared(const std::string & node, const std::vector<GroupContent> & groups) const
  -> Result<std::vector<const Stage *>>
{
  std::vector<const Stage *> out(groups.size(), nullptr);
  for (const Stage & st : stages_) {
    if (st.node != node || st.external || !st.match.empty()) {
      continue;
    }
    if (st.holds.empty() && !st.group.empty()) {
      continue;
    }
    std::vector<std::size_t> hit;
    for (std::size_t g = 0; g < groups.size(); ++g) {
      const bool mine = st.holds.empty() ? groups[g].is_default : holds_it(groups[g], st.holds);
      if (mine) {
        hit.push_back(g);
      }
    }
    if (hit.size() > 1) {
      return fail(
        "stage " + detail::stage_name(st) + " names " + std::to_string(hit.size()) +
        " callback groups of " + node + "; refusing to guess");
    }
    if (hit.empty()) {
      continue;
    }
    if (out[hit[0]] != nullptr) {
      return fail(
        "stages " + detail::stage_name(*out[hit[0]]) + " and " + detail::stage_name(st) +
        " both name one callback group of " + node + "; one group is one thread");
    }
    out[hit[0]] = &st;
  }
  return out;
}

auto Spec::external() const -> std::vector<const Stage *>
{
  std::vector<const Stage *> out;
  for (const auto & st : stages_) {
    if (st.external) {
      out.push_back(&st);
    }
  }
  return out;
}

namespace
{

// Which live thread holds each stage. Leaked so a thread still exiting after main has returned
// does not release into a destroyed map.
struct Hold
{
  int tid = 0;
  std::string node;
  std::string group;
  std::string name;
  std::vector<record::Task> earlier;  // the process's threads before the bind: not its children
  bool ask = false;                   // waiting for, or set by, the daemon
};
struct Claims
{
  std::mutex m;
  std::map<std::string, Hold> by_stage;
  // The capa_edf device, opened on first use and kept open: the module ties each registration to
  // the file it came through, and drops them all when that file is released.
  int edf = -1;
};
auto claims() -> Claims &
{
  static Claims * c = new Claims;
  return *c;
}

// Called with claims().m held. The record is what other processes read; this process's own
// checks use the map.
auto republish_locked() -> std::string
{
  std::vector<record::Entry> entries;
  for (const auto & [stage, h] : claims().by_stage) {
    entries.push_back(
      {h.node, h.group, h.name, ::getpid(), h.tid, record::task_starttime(::getpid(), h.tid), h.ask,
       h.earlier});
  }
  return record::publish(record::Writer::Bind, entries);
}

// What the threads of one stage met, by stage name. Never erased, so a thread may point at its own.
struct StageCounts
{
  std::string name;
  std::atomic<std::uint64_t> unstamped{0};
  std::atomic<std::uint64_t> late{0};
  std::atomic<std::uint64_t> refused_raises{0};
  std::atomic<bool> far{false};    // a stamp kFarDeadlines deadlines old was seen
  std::atomic<bool> stuck{false};  // the stage's thread runs below where its scopes put it
};
auto counts_of(const std::string & stage) -> StageCounts &
{
  static std::mutex m;
  static std::map<std::string, StageCounts> by_stage;
  const std::lock_guard<std::mutex> lock(m);
  // Named once, before any thread holds it: refused() reads the name without the lock.
  auto [it, fresh] = by_stage.try_emplace(stage);
  if (fresh) {
    it->second.name = stage;
  }
  return it->second;
}

std::atomic<std::uint64_t> edf_fallbacks{0};

void count_fallback() noexcept
{
  if (edf_fallbacks.fetch_add(1, std::memory_order_relaxed) == 0) {
    std::fputs(
      "capa: a thread left capa_edf and sets its own five levels from here on; "
      "capa::deadline_order_fallbacks() counts such threads\n",
      stderr);
  }
}

// What a DeadlineScope on this thread works with; a priority of 0 is none.
struct Deadline
{
  int priority = 0;
  int level = 0;  // how far below `priority` the thread runs now; -1: not known
  int want = 0;   // where the open scopes put it
  std::chrono::nanoseconds deadline{};
  std::chrono::nanoseconds step{};
  StageCounts * counts = nullptr;
  int edf = -1;  // the capa_edf file this thread registered through; -1: it sets its levels
  std::int64_t job = -1;  // with edf: the deadline of the job the module runs, -1 none
  bool stuck = false;     // a raise was refused and no later move got it where it is wanted
  int open = 0;           // DeadlineScopes open on this thread, with a stage or without
  std::optional<std::chrono::nanoseconds> left;  // the innermost one's left()

  // The module puts the thread back where it was when it registered: the stage as bound.
  void unregister() noexcept
  {
    if (edf < 0) {
      return;
    }
    // Refused only for a thread that is not registered, so nothing to undo.
    (void)::ioctl(std::exchange(edf, -1), CAPA_EDF_UNREGISTER);
    job = -1;
  }

  // A capa_edf call failed: the thread sets its own levels from here on, from its stage's priority.
  // A refused UNREGISTER is a thread the module no longer holds, so where it runs is not known.
  void leave_edf() noexcept
  {
    count_fallback();
    job = -1;
    level = ::ioctl(std::exchange(edf, -1), CAPA_EDF_UNREGISTER) == 0 ? 0 : -1;
  }

  // Keeps the policy and SCHED_RESET_ON_FORK as bind set them. A refusal keeps the thread where it
  // is, and the next move tries again.
  void move_to(int to) noexcept
  {
    if (priority == 0) {
      return;
    }
    if (to != level) {
      sched_param param{};
      param.sched_priority = priority - to;
      if (::sched_setparam(0, &param) != 0) {
        refused();
        return;
      }
      level = to;
    }
    if (stuck) {
      stuck = false;
      counts->stuck.store(false, std::memory_order_relaxed);
    }
  }

  // The thread leaves the stage; a raise refused for it says nothing of the next thread.
  void release() noexcept
  {
    if (stuck) {
      counts->stuck.store(false, std::memory_order_relaxed);
    }
  }

  // Lowering is never refused for want of permission, so a refusal is a raise.
  void refused() noexcept
  {
    if (counts->refused_raises.fetch_add(1, std::memory_order_relaxed) == 0) {
      std::fprintf(
        stderr,
        "capa: stage %s: the kernel refused to raise the thread back to %d (%s); it stays below "
        "until a later scope raises it, and capa::refused_raises() counts such refusals\n",
        counts->name.c_str(), priority, std::strerror(errno));
    }
    if (!stuck) {
      stuck = true;
      counts->stuck.store(true, std::memory_order_relaxed);
    }
  }
};
thread_local Deadline by_deadline_here;

// The stage this thread holds, released when the thread exits so a respawned thread can take it.
struct Held
{
  std::string name;
  Held() = default;
  Held(const Held &) = delete;
  auto operator=(const Held &) -> Held & = delete;
  ~Held()
  {
    by_deadline_here.unregister();
    by_deadline_here.release();
    if (name.empty()) {
      return;
    }
    std::lock_guard<std::mutex> lock(claims().m);
    claims().by_stage.erase(name);
    republish_locked();
  }
};
thread_local Held held;

// A forked child has one thread and none of the parent's stages, and the parent's record is not
// its to write. Nor is the parent's capa_edf file: a registration through it would outlive the
// child, so the child opens its own. Holding the lock across fork keeps the child from inheriting
// a locked mutex.
void on_fork_prepare()
{
  claims().m.lock();
}
void on_fork_parent()
{
  claims().m.unlock();
}
void on_fork_child()
{
  claims().by_stage.clear();
  held.name.clear();
  by_deadline_here = {};
  if (claims().edf >= 0) {
    (void)::close(std::exchange(claims().edf, -1));
  }
  record::forget_after_fork();
  claims().m.unlock();
}

}  // namespace

namespace
{
// capad reads the records once a second (its default --interval), so this leaves it a few passes.
constexpr auto kDelegateWait = std::chrono::seconds(5);
constexpr auto kDelegatePoll = std::chrono::milliseconds(20);

auto blocks(const Finding & f, Strictness strict) -> bool
{
  return f.verdict == Verdict::Fail || (strict == Strictness::Hard && f.verdict == Verdict::Warn);
}

// The preflight, when the one thing in the way is this process's own permission, which capad has.
auto refused_for_permission_only(const Stage & stage) -> Result<std::optional<Report>>
{
  const Options & o = stage.opts;
  // capad could set a stage with a deadline, but the thread could not raise itself back after a
  // frame: it needs the permission itself.
  if ((o.policy == Policy::Inherit && o.cpus.empty()) || by_deadline(stage)) {
    return std::optional<Report>();
  }
  auto pre = detail::preflight_to(0, o, 0, stage.strict);
  if (!pre) {
    return pre.error();
  }
  bool refused = false;
  for (const auto & f : pre->findings) {
    if (!blocks(f, stage.strict)) {
      continue;
    }
    if (f.id != "policy-permission") {
      return std::optional<Report>();
    }
    refused = true;
  }
  if (!refused) {
    return std::optional<Report>();
  }
  return std::optional<Report>(*std::move(pre));
}

// Marks the stage's record as asking capad, then waits for the thread to run as declared. capad
// sets only what the chain file declares, so the request carries no values. Called with the claim
// of `name` taken by this thread.
auto delegate(const Stage & stage, const std::string & name, Report pre) -> Result<Report>
{
  {
    std::lock_guard<std::mutex> lock(claims().m);
    claims().by_stage[name].ask = true;
    const std::string why = republish_locked();
    if (!why.empty()) {
      return Error{
        ErrorKind::Failed,
        "capa: stage " + name +
          " needs a permission this process does not have, and the request to capad could not be "
          "recorded (" +
          why + ")\n" + pre.to_string()};
    }
  }
  const auto end = std::chrono::steady_clock::now() + kDelegateWait;
  std::string off = detail::mismatch(stage.opts, current());
  while (!off.empty() && std::chrono::steady_clock::now() < end) {
    std::this_thread::sleep_for(kDelegatePoll);
    off = detail::mismatch(stage.opts, current());
  }
  // Not left running at another priority than the file says, whatever the chain's target: the
  // refusal is the one this process got before capad could be asked.
  if (!off.empty()) {
    return Error{
      ErrorKind::Failed,
      "capa: stage " + name +
        " needs a permission this process does not have, and capad did not set it within 5 s. Run "
        "capad with this chain file, or give the process RLIMIT_RTPRIO.\n" +
        pre.to_string()};
  }
  for (auto & f : pre.findings) {
    if (f.id == "policy-permission") {
      f = {"policy-permission", Verdict::Ok, "this process may not set it; capad set it"};
    }
  }
  return pre;
}

// Registers this thread with the capa_edf module, which then sets the priorities of its group's
// jobs in deadline order. Without it the thread keeps setting its own levels.
auto register_edf(const Stage & stage, Deadline & here) -> Finding
{
  const char * env = std::getenv("CAPA_EDF_DEVICE");
  const std::string path = env != nullptr && *env != '\0' ? env : "/dev/capa_edf";
  // The kernel moves an RT task only to a cpu running something strictly lower, so threads at one
  // priority on different cpus keep no order between them. The verdict stays: one stage cannot
  // tell how many share its group, and preflight(spec) judges that.
  std::string spread;
  if (stage.deadline_group >= 0 && stage.deadline_group_cpus != 1) {
    spread = stage.deadline_group_cpus == 0
               ? "; the group may run on any cpu"
               : "; the group runs on " + std::to_string(stage.deadline_group_cpus) + " cpus";
  }
  const std::string own =
    ": five levels set by the thread itself" +
    (spread.empty()
       ? ""
       : spread + ": threads at one level on different cpus are not ordered against each other");
  int fd = -1;
  int err = 0;
  {
    std::lock_guard<std::mutex> lock(claims().m);
    if (claims().edf < 0) {
      claims().edf = ::open(path.c_str(), O_RDWR | O_CLOEXEC);
      err = errno;
    }
    fd = claims().edf;
  }
  if (fd < 0) {
    if (err == ENOENT) {
      return {"deadline-order", Verdict::Info, "no " + path + own};
    }
    return {"deadline-order", Verdict::Warn, path + ": " + std::strerror(err) + own};
  }
  const int top = stage.opts.priority - 1;
  const std::string at =
    "capa_edf group " + std::to_string(stage.deadline_group) + ", top " + std::to_string(top);
  if (
    stage.deadline_group < 0 || stage.deadline_group >= CAPA_EDF_GROUPS || top > CAPA_EDF_TOP_MAX) {
    return {
      "deadline-order", Verdict::Warn,
      at + " is outside the module's groups 0 to " + std::to_string(CAPA_EDF_GROUPS - 1) +
        " and top " + std::to_string(CAPA_EDF_TOP_MIN) + " to " + std::to_string(CAPA_EDF_TOP_MAX) +
        own};
  }
  capa_edf_register r{};
  r.size = sizeof r;
  r.group = static_cast<std::uint32_t>(stage.deadline_group);
  r.top = static_cast<std::uint32_t>(top);
  if (::ioctl(fd, CAPA_EDF_REGISTER, &r) != 0) {
    err = errno;
    return {"deadline-order", Verdict::Warn, at + ": " + std::strerror(err) + own};
  }
  here.edf = fd;
  if (spread.empty()) {
    return {"deadline-order", Verdict::Ok, at};
  }
  return {
    "deadline-order", Verdict::Ok,
    at + spread + ": jobs ranked fifth and later share priority " + std::to_string(top - 4) +
      " and are in deadline order only among those on one cpu"};
}
}  // namespace

// One stage names one thread. Two threads under one declaration would leave the file describing
// neither, so the second is refused while the first is alive.
auto apply_checked(const Stage & stage) -> Result<Report>
{
  if (auto r = detail::reject_external(stage, "apply_checked()"); !r) {
    return r.error();
  }
  if (!stage.match.empty()) {
    return Error{
      ErrorKind::InvalidArgument,
      "capa: stage " + detail::stage_name(stage) +
        " carries match, so the daemon sets it; binding it here would give it two owners"};
  }
  const std::string name = detail::stage_name(stage);
  if (by_deadline_here.open > 0) {
    return Error{
      ErrorKind::InvalidArgument,
      "capa: stage " + name +
        " is applied inside an open DeadlineScope; end the scope first, since it would end on "
        "the new stage's state"};
  }
  static std::once_flag atfork;
  std::call_once(atfork, [] { ::pthread_atfork(on_fork_prepare, on_fork_parent, on_fork_child); });

  // Taken before the thread is set, so a thread it starts afterwards is never among them.
  std::vector<record::Task> earlier = record::tasks_of(::getpid());
  const int self = this_tid();
  earlier.erase(
    std::remove_if(
      earlier.begin(), earlier.end(), [&](const record::Task & t) { return t.first == self; }),
    earlier.end());
  Claims & c = claims();
  // A failed apply leaves the thread as it was, so its claim goes back to what it was.
  std::optional<std::pair<std::string, Hold>> before;
  {
    std::lock_guard<std::mutex> lock(c.m);
    if (auto h = c.by_stage.find(held.name); h != c.by_stage.end()) {
      before.emplace(*h);
    }
    auto it = c.by_stage.find(name);
    if (it != c.by_stage.end() && name != held.name) {
      return Error{
        ErrorKind::InvalidArgument, "capa: stage " + name + " is already applied on thread " +
                                      std::to_string(it->second.tid) +
                                      "; one stage declares one thread"};
    }
    // The same thread again: what it started since the first bind is still its children.
    if (it != c.by_stage.end()) {
      earlier = std::move(it->second.earlier);
    }
    if (!held.name.empty()) {
      c.by_stage.erase(held.name);
    }
    c.by_stage[name] = Hold{self, stage.node, stage.group, stage.name, std::move(earlier)};
    held.name = name;
  }
  // The module would restore the thread to what it ran at when it registered, over this stage.
  const bool registered = by_deadline_here.edf >= 0;
  by_deadline_here.unregister();
  auto applied = [&]() -> Result<Report> {
    auto pre = refused_for_permission_only(stage);
    if (!pre) {
      return pre.error();
    }
    if (*pre) {
      return delegate(stage, name, std::move(**pre));
    }
    return apply_checked(stage.opts, stage.strict);
  }();
  if (!applied) {
    // Back on its stage as bound, by its own levels.
    if (registered) {
      count_fallback();
    }
    std::lock_guard<std::mutex> lock(c.m);
    c.by_stage.erase(name);
    held.name.clear();
    if (before) {
      held.name = before->first;
      c.by_stage[before->first] = std::move(before->second);
    }
    // A request delegate() recorded must not outlive the refusal.
    (void)republish_locked();
    return applied;
  }
  Report rep = *std::move(applied);
  by_deadline_here.release();
  by_deadline_here = {};
  if (by_deadline(stage)) {
    by_deadline_here.priority = stage.opts.priority;
    by_deadline_here.deadline = stage.deadline;
    by_deadline_here.step = stage.deadline_step;
    by_deadline_here.counts = &counts_of(name);
    rep.findings.push_back(register_edf(stage, by_deadline_here));
  }
  for (auto & f : rep.findings) {
    if (f.id == "priority-order") {
      f = {"priority-order", Verdict::Ok, "checked against the whole chain file at load"};
    }
  }
  std::lock_guard<std::mutex> lock(c.m);
  const std::string why = republish_locked();
  if (!why.empty()) {
    rep.findings.push_back(
      {"record", Verdict::Unknown,
       "applied but not recorded (" + why +
         "): other processes, the CLI included, cannot see "
         "this thread hold " +
         name});
  }
  return rep;
}

namespace
{
using std::chrono::nanoseconds;

auto saturated_sub(nanoseconds a, nanoseconds b) noexcept -> nanoseconds
{
  nanoseconds::rep r = 0;
  if (__builtin_sub_overflow(a.count(), b.count(), &r)) {
    return b.count() < 0 ? nanoseconds::max() : nanoseconds::min();
  }
  return nanoseconds(r);
}

auto saturated_add(nanoseconds a, nanoseconds b) noexcept -> nanoseconds
{
  nanoseconds::rep r = 0;
  if (__builtin_add_overflow(a.count(), b.count(), &r)) {
    return b.count() > 0 ? nanoseconds::max() : nanoseconds::min();
  }
  return nanoseconds(r);
}
}  // namespace

DeadlineScope::DeadlineScope(std::chrono::nanoseconds age) noexcept
: outer_(by_deadline_here.want),
  outer_job_(by_deadline_here.job),
  outer_left_(by_deadline_here.left)
{
  Deadline & here = by_deadline_here;
  ++here.open;
  if (here.priority == 0) {
    return;
  }
  const auto left = saturated_sub(here.deadline, age);
  if (here.edf >= 0) {
    // steady_clock is CLOCK_MONOTONIC on Linux, the module's clock. A second BEGIN replaces the
    // deadline of the job the outer scope began.
    capa_edf_begin b{};
    b.size = sizeof b;
    b.deadline_ns = std::max<std::int64_t>(
      0, saturated_add(std::chrono::steady_clock::now().time_since_epoch(), left).count());
    if (::ioctl(here.edf, CAPA_EDF_BEGIN, &b) == 0) {
      here.job = b.deadline_ns;
      left_ = std::chrono::nanoseconds(b.left_ns);
      here.left = left_;
      return;
    }
    here.leave_edf();
  }
  const int was = here.level;
  here.want = static_cast<int>(
    std::clamp<std::chrono::nanoseconds::rep>(left / here.step, 0, kDeadlineLevels - 1));
  here.move_to(here.want);
  // The kernel puts a thread that lowers itself first among its new equals, ahead of a frame that
  // was there before it.
  if (here.level > was) {
    ::sched_yield();
  }
  left_ = left;
  here.left = left_;
}

DeadlineScope::~DeadlineScope()
{
  Deadline & here = by_deadline_here;
  --here.open;
  here.left = outer_left_;
  if (here.edf >= 0) {
    // Back to the outer scope's deadline; only the outermost ends the job.
    capa_edf_begin b{};
    b.size = sizeof b;
    b.deadline_ns = outer_job_;
    const int r =
      outer_job_ >= 0 ? ::ioctl(here.edf, CAPA_EDF_BEGIN, &b) : ::ioctl(here.edf, CAPA_EDF_END);
    if (r == 0) {
      here.job = outer_job_;
      return;
    }
    here.leave_edf();
  }
  here.want = outer_;
  here.move_to(outer_);
}

auto deadline_left() noexcept -> std::optional<std::chrono::nanoseconds>
{
  return by_deadline_here.left;
}

auto refused_raises(const Stage & stage) -> std::uint64_t
{
  return counts_of(detail::stage_name(stage)).refused_raises.load(std::memory_order_relaxed);
}

auto deadline_order_fallbacks() -> std::uint64_t
{
  return edf_fallbacks.load(std::memory_order_relaxed);
}

namespace detail
{

auto oldest_stamp(std::optional<std::uint64_t> oldest, std::optional<std::uint64_t> stamp) noexcept
  -> std::optional<std::uint64_t>
{
  if (!stamp || *stamp == 0) {
    return oldest;
  }
  return oldest && *oldest < *stamp ? oldest : stamp;
}

StampScope::StampScope(std::optional<std::uint64_t> stamp_ns, std::int64_t now_ns) noexcept
{
  StageCounts * counts = by_deadline_here.counts;
  if (!stamp_ns) {
    if (counts != nullptr) {
      first_unstamped_ = counts->unstamped.fetch_add(1, std::memory_order_relaxed) == 0;
    }
    return;
  }
  // Compared unsigned, so a stamp past the int64 range is ahead of now too.
  const bool past = now_ns > 0 && *stamp_ns < static_cast<std::uint64_t>(now_ns);
  const auto age =
    std::chrono::nanoseconds(past ? now_ns - static_cast<std::int64_t>(*stamp_ns) : 0);
  scope_.emplace(age);
  if (counts == nullptr) {
    return;
  }
  if (scope_->left() && *scope_->left() < std::chrono::nanoseconds(0)) {
    counts->late.fetch_add(1, std::memory_order_relaxed);
  }
  if (
    age / kFarDeadlines > by_deadline_here.deadline &&
    !counts->far.load(std::memory_order_relaxed)) {
    first_far_ = !counts->far.exchange(true, std::memory_order_relaxed);
  }
}

auto unstamped(const Stage & stage) -> std::uint64_t
{
  return counts_of(stage_name(stage)).unstamped.load(std::memory_order_relaxed);
}

auto late(const Stage & stage) -> std::uint64_t
{
  return counts_of(stage_name(stage)).late.load(std::memory_order_relaxed);
}

}  // namespace detail

auto bindings() -> std::vector<Binding>
{
  std::vector<Binding> out;
  for (const auto & proc : record::read_live()) {
    for (const auto & e : proc.entries) {
      out.push_back({e.node, e.group, e.name, e.pid, e.tid});
    }
  }
  return out;
}

auto detail::task_starttime(int pid, int tid) -> std::uint64_t
{
  return record::task_starttime(pid, tid);
}

auto detail::record_bindings(const std::vector<Binding> & held) -> std::string
{
  std::vector<record::Entry> entries;
  entries.reserve(held.size());
  for (const auto & b : held) {
    entries.push_back(
      {b.node, b.group, b.name, b.pid, b.tid, record::task_starttime(b.pid, b.tid), false, {}});
  }
  return record::publish(record::Writer::Daemon, entries);
}

auto detail::verify_now_at(const std::string & root, int tid, const ThreadState & st) -> Report
{
  Report rep;
  host::verify_now(rep, host::Fs(root), tid, st);
  return rep;
}

auto detail::daemon_dir() -> Result<std::string>
{
  std::string why;
  std::string d = record::daemon_dir(why);
  if (!why.empty()) {
    return Error{ErrorKind::Failed, "capa: " + why};
  }
  return d;
}

auto detail::held_stages() -> std::vector<detail::HeldStage>
{
  std::vector<HeldStage> out;
  for (const auto & proc : record::read_live()) {
    for (const auto & e : proc.entries) {
      out.push_back({{e.node, e.group, e.name, e.pid, e.tid}, e.earlier, e.ask});
    }
  }
  return out;
}

auto bind(const std::string & target, const std::string & group) -> Result<Report>
{
  const auto spec = Spec::load();
  if (!spec) {
    return spec.error();
  }
  if (spec->empty()) {
    return Report{};
  }
  const auto stage = spec->stage(target, group);
  if (!stage) {
    return stage.error();
  }
  return apply_checked(**stage);
}

auto bind_declared(const std::string & target, const std::string & group)
  -> Result<std::optional<Report>>
{
  const auto spec = Spec::load();
  if (!spec) {
    return spec.error();
  }
  const Stage * st = spec->find(target, group);
  if (st == nullptr || st->external || !st->match.empty()) {
    return std::optional<Report>();
  }
  auto rep = apply_checked(*st);
  if (!rep) {
    return rep.error();
  }
  return std::optional<Report>(*std::move(rep));
}

namespace
{

auto sched_name(int policy) -> const char *
{
  switch (policy) {
    case SCHED_OTHER:
      return "SCHED_OTHER";
    case SCHED_FIFO:
      return "SCHED_FIFO";
    case SCHED_RR:
      return "SCHED_RR";
    case SCHED_BATCH:
      return "SCHED_BATCH";
    case SCHED_IDLE:
      return "SCHED_IDLE";
    default:
      return "an unnamed policy";
  }
}

auto cpu_list(const std::vector<std::uint32_t> & cpus) -> std::string
{
  if (cpus.empty()) {
    return "every cpu";
  }
  std::string out;
  for (auto c : cpus) {
    out += (out.empty() ? "" : ",") + std::to_string(c);
  }
  return out;
}

void add(Report & rep, const char * id, Verdict v, std::string detail)
{
  rep.findings.push_back(Finding{id, v, std::move(detail)});
}

auto sched_policy(Policy p) -> int
{
  return p == Policy::Fifo ? SCHED_FIFO : p == Policy::RoundRobin ? SCHED_RR : SCHED_OTHER;
}

auto within(
  const std::vector<std::uint32_t> & observed, const std::vector<std::uint32_t> & declared) -> bool
{
  return std::all_of(observed.begin(), observed.end(), [&](auto c) {
    return std::find(declared.begin(), declared.end(), c) != declared.end();
  });
}

auto runs_as(const Stage & stage, const ThreadState & st) -> bool
{
  if (stage.external) {
    return stage.expect_priority > 0 && stage.expect_priority == st.priority;
  }
  if (sched_policy(stage.opts.policy) != st.policy || stage.opts.priority != st.priority) {
    return false;
  }
  return stage.opts.cpus.empty() || within(st.cpus, stage.opts.cpus);
}

// The thread holding a stage is explained by it, whatever it runs at: a holder that drifted is
// verify()'s finding, not an unexplained thread. A child of a stage whose children inherit is
// explained while it runs at that stage's scheduling. Any other thread at a stage's values got
// there without capa.
auto explains(
  const Stage & stage, const ThreadState & st, int tid,
  const std::map<std::string, int> & held_by) -> bool
{
  auto it = held_by.find(detail::stage_name(stage));
  if (it != held_by.end() && it->second == tid) {
    return true;
  }
  if (!runs_as(stage, st)) {
    return false;
  }
  return stage.external || stage.opts.children == Children::Inherit;
}

}  // namespace

auto verify(const Stage & stage, int tid, std::chrono::milliseconds window) -> Report
{
  const std::string where = detail::stage_name(stage);
  Report rep;

  auto seen = observe(tid);
  if (!seen) {
    // Not an omitted finding: a stage whose thread cannot be read is the case where a declaration
    // silently covers nothing, which is what declaring it was for.
    add(
      rep, "observed-thread", Verdict::Fail,
      "stage " + where + " cannot be read: " + seen.error().what);
    return rep;
  }
  ThreadState st = *std::move(seen);

  // An external stage says only what priority it should already be at, so a claim about policy
  // has to be derived from that: a nonzero RT priority is only reachable under an RT policy.
  const bool rt_expected = is_rt(stage);
  const int want_priority = priority(stage);
  const bool observed_rt = st.policy == SCHED_FIFO || st.policy == SCHED_RR;

  if (stage.external) {
    if (!rt_expected) {
      add(
        rep, "observed-policy", Verdict::Unknown,
        "external stage " + where +
          " declares no expect_priority, so the file claims nothing about its policy; it runs " +
          sched_name(st.policy));
    } else if (!observed_rt) {
      add(
        rep, "observed-policy", Verdict::Fail,
        "external stage " + where + " is expected at RT priority " + std::to_string(want_priority) +
          ", but its thread runs " + sched_name(st.policy));
    } else {
      add(rep, "observed-policy", Verdict::Ok, where + " runs " + sched_name(st.policy));
    }
  } else if (stage.opts.policy == Policy::Inherit) {
    add(
      rep, "observed-policy", Verdict::Unknown,
      "stage " + where + " asks for no policy, so there is nothing to check; it runs " +
        sched_name(st.policy));
  } else {
    const int want = sched_policy(stage.opts.policy);
    add(
      rep, "observed-policy", want == st.policy ? Verdict::Ok : Verdict::Fail,
      "stage " + where + " declares " + sched_name(want) + " and its thread runs " +
        sched_name(st.policy));
  }

  if (!rt_expected) {
    add(
      rep, "observed-priority", Verdict::Unknown,
      "stage " + where + " declares no RT priority; its thread reports " +
        std::to_string(st.priority));
  } else {
    add(
      rep, "observed-priority",
      st.priority >= detail::lowest_priority(stage) && st.priority <= want_priority ? Verdict::Ok
                                                                                    : Verdict::Fail,
      "stage " + where + " declares priority " +
        (by_deadline(stage) ? std::to_string(detail::lowest_priority(stage)) + " to "
                            : std::string()) +
        std::to_string(want_priority) + " and its thread runs at " + std::to_string(st.priority));
  }
  // Only the thread's own process knows where its scopes want it.
  if (by_deadline(stage) && !stage.external) {
    if (record::task_starttime(::getpid(), tid) == 0) {
      add(
        rep, "deadline-raise", Verdict::Unknown,
        "stage " + where +
          ": its thread is not of this process, and only that process sees a refused raise");
    } else if (counts_of(where).stuck.load(std::memory_order_relaxed)) {
      add(
        rep, "deadline-raise", Verdict::Warn,
        "stage " + where + ": the kernel refused to raise its thread back to " +
          std::to_string(want_priority) + " (" + std::to_string(refused_raises(stage)) +
          " times in all); it runs at " + std::to_string(st.priority) +
          " until a later scope raises it");
    } else {
      add(rep, "deadline-raise", Verdict::Ok, "stage " + where + ": no refused raise outstanding");
    }
  }

  if (stage.external || !rt_expected) {
    add(
      rep, "observed-children", Verdict::Unknown,
      "stage " + where + " passes no RT policy on, so children are not checked");
  } else {
    const bool want_reset = stage.opts.children == Children::Reset;
    add(
      rep, "observed-children", want_reset == st.reset_on_fork ? Verdict::Ok : Verdict::Fail,
      "stage " + where + " declares children=" + (want_reset ? "reset" : "inherit") +
        " and its thread has SCHED_RESET_ON_FORK " + (st.reset_on_fork ? "set" : "clear"));
  }

  // Affinity is checked only where capa set it. The claim is observed within declared, the reading
  // apply_checked confirms: a cpuset may narrow the mask, and a thread on fewer of its declared
  // cpus has left none of them.
  if (stage.external || stage.opts.cpus.empty()) {
    add(
      rep, "observed-cpus", Verdict::Unknown,
      "stage " + where + " pins no cpu; its thread may run on " + cpu_list(st.cpus));
  } else {
    add(
      rep, "observed-cpus", within(st.cpus, stage.opts.cpus) ? Verdict::Ok : Verdict::Fail,
      "stage " + where + " declares cpus " + cpu_list(stage.opts.cpus) +
        " and its thread may run on " + cpu_list(st.cpus));
  }
  // It may have moved since it was observed; only above its own priority is it boosted.
  st.priority = by_deadline(stage) ? std::max(st.priority, want_priority) : st.priority;
  host::verify_now(rep, host::Fs{}, tid, st);
  if (window.count() > 0) {
    host::verify_window(rep, stage, tid, window);
  }
  return rep;
}

namespace
{

// A reset child keeps the stage's affinity. On a hard stage's cpu, or a nohz_full one, it is a
// second runnable task there; children_cpus is how it leaves.
void shared_stage_cpus(
  Report & rep, const Spec & spec, const std::map<std::string, int> & held_by,
  const std::vector<std::pair<int, ThreadState>> & fair)
{
  const auto nohz =
    host::parse_cpu_list(host::Fs{}.read("/sys/devices/system/cpu/nohz_full").value_or(""));
  std::vector<std::string> crowded;
  for (const auto & s : spec.stages()) {
    if (held_by.count(detail::stage_name(s)) == 0 || s.opts.cpus.empty()) {
      continue;
    }
    if (!s.children_cpus.empty() || s.opts.children != Children::Reset) {
      continue;
    }
    if (s.strict != Strictness::Hard && !host::overlap(s.opts.cpus, nohz)) {
      continue;
    }
    for (const auto & [tid, st] : fair) {
      const bool holder = std::any_of(
        held_by.begin(), held_by.end(), [t = tid](const auto & h) { return h.second == t; });
      if (!holder && !st.cpus.empty() && within(st.cpus, s.opts.cpus)) {
        crowded.push_back("tid " + std::to_string(tid) + " on " + detail::stage_name(s));
      }
    }
  }
  if (crowded.empty()) {
    add(
      rep, "stage-cpu-shared", Verdict::Ok,
      "no reset child stays on a hard or nohz_full stage cpu");
  } else {
    add(
      rep, "stage-cpu-shared", Verdict::Warn,
      "SCHED_OTHER threads left on a hard or nohz_full stage's cpus: " +
        host::list_some(crowded, 3) +
        ". They compete for the cpu and keep the tick on; give the stage children_cpus");
  }
}

auto scan_threads(
  const Spec & spec, const std::string & task_dir,
  const std::map<std::string, int> & held_by) -> Report
{
  Report rep;
  DIR * d = ::opendir(task_dir.c_str());
  if (d == nullptr) {
    add(
      rep, "observed-process", Verdict::Fail,
      "cannot read " + task_dir + ": " + std::strerror(errno) +
        ". A process that is gone must not read as one with nothing undeclared");
    return rep;
  }
  int found = 0;
  std::vector<std::pair<int, ThreadState>> fair;
  std::vector<std::string> uring;
  while (const dirent * e = ::readdir(d)) {
    const auto parsed = detail::parse_number<int>(e->d_name);
    if (!parsed) {
      continue;
    }
    const int tid = *parsed;
    auto seen = observe(tid);
    if (!seen) {
      continue;  // a thread that ended between the readdir and the read is not a finding
    }
    const ThreadState st = *std::move(seen);
    const std::string comm =
      host::trimmed(host::Fs{}.read(task_dir + "/" + e->d_name + "/comm").value_or(""));
    if (comm.rfind("iou-sqp-", 0) == 0 || comm.rfind("iou-wrk-", 0) == 0) {
      uring.push_back(comm + " (tid " + std::to_string(tid) + ", cpus " + cpu_list(st.cpus) + ")");
    }
    if (st.policy != SCHED_FIFO && st.policy != SCHED_RR) {
      fair.emplace_back(tid, st);
      continue;
    }
    const auto & stages = spec.stages();
    if (std::any_of(stages.begin(), stages.end(), [&](const Stage & s) {
          return explains(s, st, tid, held_by);
        })) {
      continue;
    }
    ++found;
    add(
      rep, "undeclared-rt-thread", Verdict::Warn,
      "tid " + std::to_string(tid) + " runs " + sched_name(st.policy) + " at priority " +
        std::to_string(st.priority) + " on cpus " + cpu_list(st.cpus) +
        ", which no stage of the file explains");
  }
  ::closedir(d);

  if (found == 0) {
    add(
      rep, "undeclared-rt-thread", Verdict::Ok,
      "every RT thread holds a stage or is a child a stage lets inherit");
  }
  if (uring.empty()) {
    add(rep, "io-uring", Verdict::Ok, "no io_uring helper thread");
  } else {
    add(
      rep, "io-uring", Verdict::Warn,
      "io_uring helper threads: " + host::list_some(uring, 3) +
        ". io-wq workers run SCHED_OTHER, and an SQPOLL thread without SQ_AFF inherits its "
        "creator's cpus, an isolated one included");
  }
  shared_stage_cpus(rep, spec, held_by, fair);
  return rep;
}

}  // namespace

auto verify_process(const Spec & spec) -> Report
{
  std::map<std::string, int> held_by;
  {
    std::lock_guard<std::mutex> lock(claims().m);
    for (const auto & [stage, h] : claims().by_stage) {
      held_by[stage] = h.tid;
    }
  }
  return scan_threads(spec, "/proc/self/task", held_by);
}

auto verify_process(const Spec & spec, int pid) -> Result<Report>
{
  if (pid <= 0) {
    return Error{
      ErrorKind::InvalidArgument, "capa: verify_process needs a pid; 0 would not name a process"};
  }
  if (pid == ::getpid()) {
    return verify_process(spec);
  }

  std::map<std::string, int> held_by;
  bool recorded = false;
  for (const auto & proc : record::read_live()) {
    if (proc.pid == pid) {
      recorded = true;
    }
    for (const auto & e : proc.entries) {
      if (e.pid != pid) {
        continue;
      }
      recorded = true;  // the daemon's record, for a process that binds nothing itself
      Stage key;
      key.node = e.node;
      key.group = e.group;
      key.name = e.name;
      held_by[detail::stage_name(key)] = e.tid;
    }
  }
  Report rep = scan_threads(spec, "/proc/" + std::to_string(pid) + "/task", held_by);
  if (!recorded) {
    add(
      rep, "record", Verdict::Unknown,
      "process " + std::to_string(pid) +
        " has no live record naming its threads, so which of them hold a stage is not known");
  }
  return rep;
}

}  // namespace capa
