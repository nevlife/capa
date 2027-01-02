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

  // The shortest deadline_ms of its chains, for a worker capa sets; zero: none.
  std::chrono::milliseconds deadline{0};
  std::chrono::nanoseconds deadline_step{0};  // the time left that is worth one priority
  // capa_edf group: deadline stages of one priority linked by shared cpus, from 0; -1: none.
  int deadline_group = -1;
  // The cpus the group's stages pin, counted. 0: no group, or one of them pins none (any cpu).
  int deadline_group_cpus = 0;

  std::string chain;  // which chain declared this, for error messages
};

// shortcut: 5 levels matched 30 in simulation; make them the file's once a host shows otherwise.
constexpr int kDeadlineLevels = 5;
// A deadline stage's own priority and the 6 below, which the jobs take in any deadline order.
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

  // For each of `groups`, the stage of `node` it holds, or nullptr: the default group takes the
  // stage with no group, a `holds` stage its group; label-only, external and matched stages are
  // skipped. Two claims on one group or stage are an error.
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

// bind(), but nullopt and nothing applied where the file has no stage a thread binds itself.
auto bind_declared(const std::string & target, const std::string & group = "")
  -> Result<std::optional<Report>>;

// Opened first in a callback with the frame's `age` (since the chain's source stamped it): the
// thread runs by the time left to deadline_ms until it ends. No-op without a deadline stage. Bound
// thread only; nests to the outer level. apply_checked(stage) and bind() refuse while one is open.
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
  std::int64_t outer_job_ = -1;  // the exact orders': the deadline the outer scope began, -1 none
  std::optional<std::chrono::nanoseconds> outer_left_;
  std::optional<std::chrono::nanoseconds> left_;
};

// left() of the innermost DeadlineScope open on this thread, for code a hook runs; none outside.
auto deadline_left() noexcept -> std::optional<std::chrono::nanoseconds>;

// Refused raises of `stage`'s thread after a frame, in this process: the thread stays low until a
// later scope raises it, verify() warns meanwhile, and the first goes to stderr.
auto refused_raises(const Stage & stage) -> std::uint64_t;

// Threads that left the exact order, capa_edf's or the shared table's, for their own five levels (a
// call for it or another stage's apply was refused); the first is written to stderr.
auto deadline_order_fallbacks() -> std::uint64_t;

namespace detail
{
// The older stamp, folded over a callback's frames from none; 0 is no stamp.
auto oldest_stamp(std::optional<std::uint64_t> oldest, std::optional<std::uint64_t> stamp) noexcept
  -> std::optional<std::uint64_t>;

// What capa::flux opens per callback of a deadline stage: a DeadlineScope aged now_ns - stamp_ns
// (oldest_stamp() of the frames, same clock; one ahead is age 0). Without a stamp it opens none
// and counts unstamped(); one begun past its deadline counts late().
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
  // The stage's first stamp kFarDeadlines deadlines old (likely another clock): logged once.
  [[nodiscard]] auto first_far() const noexcept -> bool { return first_far_; }

private:
  std::optional<DeadlineScope> scope_;
  bool first_unstamped_ = false;
  bool first_far_ = false;
};

constexpr int kFarDeadlines = 10;

// Callbacks a StampScope ran unstamped, and ones it began past their deadline, from any thread.
auto unstamped(const Stage & stage) -> std::uint64_t;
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

// The caller resolves `tid`; a nonzero `window` also judges counters read `window` apart.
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
// The daemon's record of `held` (other processes' threads) in daemon_dir().
auto record_bindings(const std::vector<Binding> & held) -> std::string;

// `earlier`: the process's threads (tid, start time) at the bind; none is the stage's child.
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

// CAPA_DAEMON_DIR (default /run/capa), created if missing; an error unless it is this user's alone.
auto daemon_dir() -> Result<std::string>;
// /proc/<pid>/task/<tid>/stat field 22, 0 when unreadable. Tells a thread from its tid's reuse.
auto task_starttime(int pid, int tid) -> std::uint64_t;
}  // namespace detail

}  // namespace capa

#endif  // CAPA_SPEC_HPP
