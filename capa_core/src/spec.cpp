#include "capa/spec.hpp"

#include "ffi.hpp"

#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <vector>

// The Rust core's (core/src/spec.rs, bind.rs, verify.rs); these convert the types.

namespace capa
{

namespace
{

auto taken(char * s) -> std::string
{
  std::string out = s;
  capa_string_free(s);
  return out;
}

auto report(capa_status status, capa_report * r) -> Result<Report>
{
  if (status != CAPA_OK) {
    return ffi::error(status);
  }
  Report rep;
  ffi::append(rep, r);
  return rep;
}

// For the calls that fail only on an enum value C++ cannot hold (ffi::expect_ok).
auto report_of(capa_status status, capa_report * r) -> Report
{
  ffi::expect_ok(status);
  Report rep;
  ffi::append(rep, r);
  return rep;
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

namespace detail
{

auto chains(const Spec & spec) -> const std::vector<std::vector<std::size_t>> &
{
  return spec.chains_;
}

auto stage_name(const Stage & stage) -> std::string
{
  const capa_stage s = ffi::stage(stage);
  return taken(capa_stage_name(&s));
}

auto reject_external(const Stage & stage, const char * caller) -> Result<void>
{
  const capa_stage s = ffi::stage(stage);
  if (const capa_status r = capa_stage_reject_external(&s, ffi::view(caller)); r != CAPA_OK) {
    return ffi::error(r);
  }
  return {};
}

auto lowest_priority(const Stage & stage) -> int
{
  const capa_stage s = ffi::stage(stage);
  return capa_stage_lowest_priority(&s);
}

}  // namespace detail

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
  const capa_status status = capa_spec_load(ffi::view(path), 0, &h);
  return adopt(status, h);
}

auto Spec::load() -> Result<Spec>
{
  capa_spec * h = nullptr;
  const capa_status status = capa_spec_load(capa_str{nullptr, 0}, 1, &h);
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

auto apply_checked(const Stage & stage) -> Result<Report>
{
  const capa_stage s = ffi::stage(stage);
  capa_report * r = nullptr;
  const capa_status status = capa_apply_checked_stage(&s, &r);
  return report(status, r);
}

DeadlineScope::DeadlineScope(std::chrono::nanoseconds age) noexcept
{
  capa_scope s{};
  capa_scope_begin(age.count(), &s);
  outer_ = s.outer;
  outer_job_ = s.outer_job;
  if (s.has_outer_left) {
    outer_left_ = std::chrono::nanoseconds(s.outer_left);
  }
  if (s.has_left) {
    left_ = std::chrono::nanoseconds(s.left);
  }
}

DeadlineScope::~DeadlineScope()
{
  const capa_scope s{
    outer_,
    outer_job_,
    outer_left_.has_value(),
    outer_left_ ? outer_left_->count() : 0,
    left_.has_value(),
    left_ ? left_->count() : 0};
  capa_scope_end(&s);
}

auto deadline_left() noexcept -> std::optional<std::chrono::nanoseconds>
{
  std::int64_t left = 0;
  if (!capa_deadline_left(&left)) {
    return std::nullopt;
  }
  return std::chrono::nanoseconds(left);
}

auto refused_raises(const Stage & stage) -> std::uint64_t
{
  const capa_stage s = ffi::stage(stage);
  return capa_refused_raises(&s);
}

auto deadline_order_fallbacks() -> std::uint64_t
{
  return capa_deadline_order_fallbacks();
}

namespace detail
{

auto oldest_stamp(std::optional<std::uint64_t> oldest, std::optional<std::uint64_t> stamp) noexcept
  -> std::optional<std::uint64_t>
{
  std::uint64_t out = 0;
  if (!capa_oldest_stamp(
        ffi::flag(oldest.has_value()), oldest.value_or(0), ffi::flag(stamp.has_value()),
        stamp.value_or(0), &out)) {
    return std::nullopt;
  }
  return out;
}

StampScope::StampScope(std::optional<std::uint64_t> stamp_ns, std::int64_t now_ns) noexcept
{
  std::int64_t age = 0;
  if (!capa_stamp_age(
        stamp_ns.has_value(), stamp_ns.value_or(0), now_ns, &age, &first_unstamped_)) {
    return;
  }
  scope_.emplace(std::chrono::nanoseconds(age));
  const auto left = scope_->left();
  first_far_ = capa_stamp_opened(age, ffi::flag(left.has_value()), left ? left->count() : 0);
}

auto unstamped(const Stage & stage) -> std::uint64_t
{
  const capa_stage s = ffi::stage(stage);
  return capa_unstamped(&s);
}

auto late(const Stage & stage) -> std::uint64_t
{
  const capa_stage s = ffi::stage(stage);
  return capa_late(&s);
}

auto held_stages() -> std::vector<HeldStage>
{
  const std::unique_ptr<capa_held, decltype(&capa_held_free)> held(
    capa_held_stages(), capa_held_free);
  const std::size_t n = capa_held_len(held.get());
  std::vector<HeldStage> out;
  out.reserve(n);
  for (std::size_t i = 0; i < n; ++i) {
    capa_record_entry e{};
    if (!capa_held_get(held.get(), i, &e)) {
      break;
    }
    HeldStage h{
      {ffi::text(e.node), ffi::text(e.group), ffi::text(e.name), e.pid, e.tid}, {}, e.ask};
    h.earlier.reserve(e.earlier_len);
    for (std::size_t k = 0; k < e.earlier_len; ++k) {
      // NOLINTNEXTLINE(cppcoreguidelines-pro-bounds-pointer-arithmetic): earlier_len items
      h.earlier.emplace_back(e.earlier[k].tid, e.earlier[k].start);
    }
    out.push_back(std::move(h));
  }
  return out;
}

auto task_starttime(int pid, int tid) -> std::uint64_t
{
  return capa_task_starttime(pid, tid);
}

auto record_bindings(const std::vector<Binding> & held) -> std::string
{
  std::vector<capa_binding> views;
  views.reserve(held.size());
  for (const auto & b : held) {
    views.push_back({ffi::view(b.node), ffi::view(b.group), ffi::view(b.name), b.pid, b.tid});
  }
  return taken(capa_record_bindings(views.data(), views.size()));
}

auto verify_now_at(const std::string & root, int tid, const ThreadState & st) -> Report
{
  const capa_thread_state s = ffi::thread_state(st);
  capa_report * r = nullptr;
  const capa_status status = capa_host_verify_now(ffi::view(root), tid, &s, &r);
  return report_of(status, r);
}

auto daemon_dir() -> Result<std::string>
{
  char * d = nullptr;
  if (const capa_status status = capa_daemon_dir(&d); status != CAPA_OK) {
    return ffi::error(status);
  }
  return taken(d);
}

auto preflight_at(const std::string & root, const Spec & spec) -> Report
{
  capa_report * r = nullptr;
  const capa_status status = capa_host_preflight_spec(ffi::view(root), ffi::raw(spec), &r);
  return report_of(status, r);
}

}  // namespace detail

auto bindings() -> std::vector<Binding>
{
  std::vector<Binding> out;
  for (auto & h : detail::held_stages()) {
    out.push_back(std::move(h.binding));
  }
  return out;
}

auto bind(const std::string & target, const std::string & group) -> Result<Report>
{
  capa_report * r = nullptr;
  const capa_status status = capa_bind(ffi::view(target), ffi::view(group), &r);
  return report(status, r);
}

auto bind_declared(const std::string & target, const std::string & group)
  -> Result<std::optional<Report>>
{
  capa_report * r = nullptr;
  const capa_status status = capa_bind_declared(ffi::view(target), ffi::view(group), &r);
  if (status != CAPA_OK) {
    return ffi::error(status);
  }
  if (r == nullptr) {
    return std::optional<Report>();
  }
  Report rep;
  ffi::append(rep, r);
  return std::optional<Report>(std::move(rep));
}

auto preflight(const Spec & spec) -> Report
{
  return detail::preflight_at("", spec);
}

auto verify(const Stage & stage, int tid, std::chrono::milliseconds window) -> Report
{
  const capa_stage s = ffi::stage(stage);
  capa_report * r = nullptr;
  const capa_status status = capa_verify(&s, tid, window.count(), &r);
  return report_of(status, r);
}

auto verify_process(const Spec & spec) -> Report
{
  capa_report * r = nullptr;
  const capa_status status = capa_verify_process(ffi::raw(spec), 0, 1, &r);
  return report_of(status, r);
}

auto verify_process(const Spec & spec, int pid) -> Result<Report>
{
  capa_report * r = nullptr;
  const capa_status status = capa_verify_process(ffi::raw(spec), pid, 0, &r);
  return report(status, r);
}

}  // namespace capa
