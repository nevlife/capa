#include "capa/spec.hpp"

#include "capa_edf.h"
#include "ffi.hpp"
#include "host.hpp"
#include "parse_number.hpp"
#include "record.hpp"

#include <dirent.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <sys/ioctl.h>
#include <unistd.h>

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

// A Spec of the Rust core's file `h`, or the error of the load that made it.
auto adopt(capa_status status, capa_spec * h) -> Result<Spec>
{
  if (status != CAPA_OK) {
    return ffi::error(status);
  }
  return detail::SpecHandle::spec(h);
}

}  // namespace

auto detail::SpecHandle::spec(capa_spec * h) -> Spec
{
  Spec spec;
  if (h == nullptr) {
    return spec;
  }
  spec.handle_ = std::make_shared<const SpecHandle>(h);
  const std::size_t n = capa_spec_len(h);
  spec.stages_.reserve(n);
  for (std::size_t i = 0; i < n; ++i) {
    capa_stage s{};
    if (!capa_spec_stage(h, i, &s)) {
      break;
    }
    spec.stages_.push_back(ffi::from_stage(s));
  }
  for (std::size_t c = 0; c < capa_spec_chains(h); ++c) {
    const std::size_t * items = nullptr;
    std::size_t len = 0;
    if (!capa_spec_chain(h, c, &items, &len)) {
      break;
    }
    // NOLINTNEXTLINE(cppcoreguidelines-pro-bounds-pointer-arithmetic): len indices
    spec.chains_.emplace_back(items, items + len);
  }
  return spec;
}

auto detail::handle(const Spec & spec) -> const SpecHandle *
{
  return spec.handle_.get();
}

auto Spec::load(const std::string & path) -> Result<Spec>
{
  capa_spec * h = nullptr;
  const capa_status status = capa_spec_load(ffi::view(path), false, &h);
  return adopt(status, h);
}

auto Spec::load() -> Result<Spec>
{
  capa_spec * h = nullptr;
  const capa_status status = capa_spec_load(capa_str{nullptr, 0}, true, &h);
  return adopt(status, h);
}

auto Spec::find(const std::string & target, const std::string & group) const noexcept
  -> const Stage *
{
  const std::size_t i = capa_spec_find(ffi::raw(*this), ffi::view(target), ffi::view(group));
  return i < stages_.size() ? &stages_[i] : nullptr;
}

auto Spec::stage(const std::string & target, const std::string & group) const
  -> Result<const Stage *>
{
  std::size_t i = 0;
  const capa_status status =
    capa_spec_stage_index(ffi::raw(*this), ffi::view(target), ffi::view(group), &i);
  if (status != CAPA_OK) {
    return ffi::error(status);
  }
  return &stages_.at(i);
}

auto Spec::declared(const std::string & node, const std::vector<GroupContent> & groups) const
  -> Result<std::vector<const Stage *>>
{
  std::vector<std::vector<capa_str>> subscriptions(groups.size());
  std::vector<std::vector<capa_str>> services(groups.size());
  std::vector<capa_group_content> views;
  views.reserve(groups.size());
  for (std::size_t g = 0; g < groups.size(); ++g) {
    for (const auto & s : groups[g].subscriptions) {
      subscriptions[g].push_back(ffi::view(s));
    }
    for (const auto & s : groups[g].services) {
      services[g].push_back(ffi::view(s));
    }
    views.push_back(
      {groups[g].is_default, subscriptions[g].data(), subscriptions[g].size(), services[g].data(),
       services[g].size()});
  }
  std::vector<std::size_t> found(groups.size(), CAPA_NONE);
  const capa_status status =
    capa_spec_declared(ffi::raw(*this), ffi::view(node), views.data(), views.size(), found.data());
  if (status != CAPA_OK) {
    return ffi::error(status);
  }
  std::vector<const Stage *> out;
  out.reserve(found.size());
  for (const std::size_t i : found) {
    out.push_back(i < stages_.size() ? &stages_[i] : nullptr);
  }
  return out;
}

auto Spec::external() const -> std::vector<const Stage *>
{
  std::vector<std::size_t> found(stages_.size());
  found.resize(capa_spec_external(ffi::raw(*this), found.data()));
  std::vector<const Stage *> out;
  out.reserve(found.size());
  for (const std::size_t i : found) {
    out.push_back(&stages_.at(i));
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
