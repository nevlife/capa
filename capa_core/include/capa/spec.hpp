#ifndef CAPA_SPEC_HPP
#define CAPA_SPEC_HPP

#include "capa/result.hpp"
#include "capa/rt.hpp"

#include <chrono>
#include <cstddef>
#include <cstdint>
#include <future>
#include <memory>
#include <optional>
#include <string>
#include <system_error>
#include <thread>
#include <utility>
#include <vector>

// The one parser for C++ and Python, so the file rules cannot drift between languages.

namespace capa
{

enum class Kind : std::uint8_t { Worker = 0, Release };

struct Match
{
  std::string irq;      // /sys/kernel/irq/<n>/actions, e.g. "3550000.usb"
  std::string process;  // /proc/<pid>/comm of the owning process
  std::string arg;      // one whole element of /proc/<pid>/cmdline of the owning process
  std::string thread;   // /proc/<pid>/task/<tid>/comm

  [[nodiscard]] auto empty() const noexcept -> bool
  {
    return irq.empty() && process.empty() && arg.empty() && thread.empty();
  }
};

// Names a callback group by what it holds, for groups that have no name of their own.
struct Holds
{
  std::string subscription;  // resolved topic name
  std::string service;       // resolved service name

  [[nodiscard]] auto empty() const noexcept -> bool
  {
    return subscription.empty() && service.empty();
  }
};

// What one callback group of a node holds, as Spec::declared() reads it.
struct GroupContent
{
  bool is_default = false;
  std::vector<std::string> subscriptions;
  std::vector<std::string> services;
};

struct Stage
{
  std::string node;   // fully-qualified ROS node name; empty for a `name` stage
  std::string group;  // group label; empty means the node's default callback group
  Holds holds;        // set: the group is the one of `node` holding this
  std::string name;   // a non-ROS thread; empty for a `node` stage
  Kind kind = Kind::Worker;
  bool external = false;
  int expect_priority = 0;  // external only: what the thread is expected to already run at

  Match match;  // set: the daemon finds and sets this thread, and bind() refuses it
  std::vector<std::uint32_t> children_cpus;  // the daemon moves reset children here

  Options opts;                          // what capa applies (empty for external)
  Strictness strict = Strictness::Soft;  // the strictest `target` among the chains it sits on

  // Of a worker capa sets, on a chain with a deadline: the shortest among its chains. The thread
  // waits at opts.priority, and a DeadlineScope runs it up to kDeadlineLevels - 1 below. Zero:
  // none.
  std::chrono::milliseconds deadline{0};
  std::chrono::nanoseconds deadline_step{0};  // the time left that is worth one priority
  // The capa_edf group: deadline stages of one priority linked by shared cpus, numbered from 0 in
  // file order. -1: none.
  int deadline_group = -1;
  // The cpus the group's stages pin, counted. 0: no group, or one of them pins none (any cpu).
  int deadline_group_cpus = 0;

  std::string chain;  // which chain declared this, for error messages
};

// shortcut: 5 levels over half the longest deadline were as good as 30 in simulation, make them the
// file's once a host shows otherwise.
constexpr int kDeadlineLevels = 5;
// A deadline stage's own priority and the 6 below, which capa_edf's jobs and reordering take.
constexpr int kDeadlineBand = 7;

class Spec;

namespace detail
{
// How messages spell a stage: `node`, `node/group`, or `name`.
auto stage_name(const Stage & stage) -> std::string;
auto reject_external(const Stage & stage, const char * caller) -> Result<void>;
// The lowest priority the stage reserves; its own without a deadline.
auto lowest_priority(const Stage & stage) -> int;
// Each chain's stages, as indices into stages(), in flow order.
auto chains(const Spec & spec) -> const std::vector<std::vector<std::size_t>> &;
// The Rust core's copy of the file, which the functions taking a Spec read.
struct SpecHandle;
auto handle(const Spec & spec) -> const SpecHandle *;
}  // namespace detail

class Spec
{
public:
  Spec() = default;

  static auto load(const std::string & path) -> Result<Spec>;

  static auto load() -> Result<Spec>;

  [[nodiscard]] auto empty() const noexcept -> bool { return stages_.empty(); }
  [[nodiscard]] auto stages() const noexcept -> const std::vector<Stage> & { return stages_; }

  // Never nullptr; a stage the file does not name is an error. find() is the one that may miss.
  [[nodiscard]] auto stage(const std::string & target, const std::string & group = "") const
    -> Result<const Stage *>;

  [[nodiscard]] auto find(const std::string & target, const std::string & group = "") const noexcept
    -> const Stage *;

  [[nodiscard]] auto external() const -> std::vector<const Stage *>;

  // For each of `groups`, every callback group of `node`, the stage the file declares for it, or
  // nullptr: a stage with no group for the default one, a `holds` stage for the group that holds
  // its subscription or service. A stage named by label alone, an external one and a matched one
  // are not resolved here. An error when one group is claimed twice or one stage by two groups.
  [[nodiscard]] auto declared(const std::string & node, const std::vector<GroupContent> & groups)
    const -> Result<std::vector<const Stage *>>;

private:
  friend auto detail::chains(const Spec & spec) -> const std::vector<std::vector<std::size_t>> &;
  friend auto detail::handle(const Spec & spec) -> const detail::SpecHandle *;
  friend struct detail::SpecHandle;
  std::shared_ptr<const detail::SpecHandle> handle_;  // null for the empty spec
  std::vector<Stage> stages_;
  std::vector<std::vector<std::size_t>> chains_;
};

// Takes the stage whole: unpacking it into Options would drop the chain's strictness.
auto apply_checked(const Stage & stage) -> Result<Report>;

auto bind(const std::string & target, const std::string & group = "") -> Result<Report>;

// bind() for a caller that binds every thread it starts: nullopt, and nothing applied, when the
// file declares no stage there that a thread binds itself (none, external, or matched).
auto bind_declared(const std::string & target, const std::string & group = "")
  -> Result<std::optional<Report>>;

// The frame a callback works on, first in the callback: while it lives, the thread runs at a
// priority by the time left to its chain's deadline_ms, and at its stage's own after. `age` is how
// long ago the chain's source stamped the frame. On a thread that holds no stage with a deadline it
// does nothing. On the bound thread only; a scope inside another ends at the outer one's priority.
// While one is open, apply_checked(stage) and bind() on this thread are refused.
class DeadlineScope
{
public:
  explicit DeadlineScope(std::chrono::nanoseconds age) noexcept;
  ~DeadlineScope();
  DeadlineScope(const DeadlineScope &) = delete;
  auto operator=(const DeadlineScope &) -> DeadlineScope & = delete;
  DeadlineScope(DeadlineScope &&) = delete;
  auto operator=(DeadlineScope &&) -> DeadlineScope & = delete;

  // What was left of the deadline at the start, negative once past. None when the thread has none.
  [[nodiscard]] auto left() const noexcept -> std::optional<std::chrono::nanoseconds>
  {
    return left_;
  }

private:
  int outer_ = 0;                // the level the outer scope wants, 0 outside one
  std::int64_t outer_job_ = -1;  // with capa_edf: the deadline the outer scope began, -1 none
  std::optional<std::chrono::nanoseconds> outer_left_;
  std::optional<std::chrono::nanoseconds> left_;
};

// left() of the innermost DeadlineScope open on this thread; none outside one. For code a hook
// runs, which has no scope of its own to ask: a callback may skip a frame already past.
auto deadline_left() noexcept -> std::optional<std::chrono::nanoseconds>;

// How often the kernel refused to raise a thread of `stage` back after a frame, in this process.
// The thread stays where it was until a later scope begin or end raises it; verify() reports it
// meanwhile. The first refusal is written to stderr.
auto refused_raises(const Stage & stage) -> std::uint64_t;

// Threads of this process that left capa_edf for their own five levels: a capa_edf call refused
// after REGISTER, or a refused apply_checked() of another stage after the thread had registered.
// The first is written to stderr.
auto deadline_order_fallbacks() -> std::uint64_t;

namespace detail
{
// The older of two header stamps, folded over a callback's frames from none. 0 is no stamp: a
// header nobody filled.
auto oldest_stamp(std::optional<std::uint64_t> oldest, std::optional<std::uint64_t> stamp) noexcept
  -> std::optional<std::uint64_t>;

// The DeadlineScope capa::flux opens around each flux callback of a stage with a deadline.
// `stamp_ns` is oldest_stamp() over the frames the callback consumes, on the clock that read
// `now_ns`; one ahead of now is age 0. Without a stamp it opens none, so the callback runs at the
// stage's own priority, and counts the callback for the thread's stage (unstamped()). One that
// begins past its deadline is counted by late().
class StampScope
{
public:
  StampScope(std::optional<std::uint64_t> stamp_ns, std::int64_t now_ns) noexcept;
  StampScope(const StampScope &) = delete;
  auto operator=(const StampScope &) -> StampScope & = delete;
  StampScope(StampScope &&) = delete;
  auto operator=(StampScope &&) -> StampScope & = delete;
  ~StampScope() = default;

  // The stage's first callback without a stamp: the caller logs it, once.
  [[nodiscard]] auto first_unstamped() const noexcept -> bool { return first_unstamped_; }
  // The stage's first stamp more than kFarDeadlines deadlines old, likely of another clock: the
  // caller logs it, once.
  [[nodiscard]] auto first_far() const noexcept -> bool { return first_far_; }

private:
  std::optional<DeadlineScope> scope_;
  bool first_unstamped_ = false;
  bool first_far_ = false;
};

constexpr int kFarDeadlines = 10;

// The callbacks a StampScope ran at the stage's own priority for want of a stamp, from any thread.
auto unstamped(const Stage & stage) -> std::uint64_t;

// The callbacks a StampScope began past their deadline, from any thread.
auto late(const Stage & stage) -> std::uint64_t;
}  // namespace detail

template <class F>
auto spawn(const std::string & target, const std::string & group, F && fn) -> Result<std::thread>
{
  std::promise<Result<void>> ready;
  auto bound = ready.get_future();
  std::thread t;
  try {
    // Owned by the thread: the caller may return and drop its future while set_value still runs.
    t = std::thread([ready = std::move(ready), target, group, fn = std::forward<F>(fn)]() mutable {
      auto r = bind(target, group);
      const bool ok = r.ok();
      ready.set_value(ok ? Result<void>{} : Result<void>{r.error()});
      if (ok) {
        fn();
      }
    });
  } catch (const std::system_error & e) {
    return Error{ErrorKind::System, e.what(), e.code().value()};
  }
  auto r = bound.get();
  if (!r) {
    t.join();
    return r.error();
  }
  return t;
}

// Findings about the host as the whole file uses it: what no single stage's preflight can see.
auto preflight(const Spec & spec) -> Report;

// The caller resolves `tid`: nothing in the file maps a stage to a kernel thread. A nonzero
// `window` also reads the thread's and its cpus' counters twice, `window` apart, and judges the
// difference.
auto verify(const Stage & stage, int tid, std::chrono::milliseconds window = {}) -> Report;

auto verify_process(const Spec & spec) -> Report;

auto verify_process(const Spec & spec, int pid) -> Result<Report>;

struct Binding
{
  std::string node;
  std::string group;
  std::string name;
  int pid = 0;
  int tid = 0;
};

auto bindings() -> std::vector<Binding>;

namespace detail
{
// The daemon's record of `held`, threads of other processes, in daemon_dir(). A process that binds
// keeps its own record through apply_checked(stage).
auto record_bindings(const std::vector<Binding> & held) -> std::string;

// `earlier`: the threads (tid, start time) the process had when the stage was bound. None of them
// is a child of the stage.
struct HeldStage
{
  Binding binding;
  std::vector<std::pair<int, std::uint64_t>> earlier;
  bool ask = false;  // the thread may not set itself and asks the daemon to
};
auto held_stages() -> std::vector<HeldStage>;

// preflight(spec) with every /proc and /sys path read under `root`, for tests on host snapshots.
auto preflight_at(const std::string & root, const Spec & spec) -> Report;
// The findings verify() reads from /proc about thread `tid` in state `st`, under `root`.
auto verify_now_at(const std::string & root, int tid, const ThreadState & st) -> Report;

// CAPA_DAEMON_DIR (default /run/capa), created if missing. An error when it is not this user's or
// others can write it.
auto daemon_dir() -> Result<std::string>;
// /proc/<pid>/task/<tid>/stat field 22, 0 when unreadable. Tells a thread from its tid's reuse.
auto task_starttime(int pid, int tid) -> std::uint64_t;
}  // namespace detail

}  // namespace capa

#endif  // CAPA_SPEC_HPP
