#include "capa/rt.hpp"

#include "ffi.hpp"

#include <string>
#include <vector>

// The Rust core's (core/src/rt.rs); these convert the types.

namespace capa
{

namespace
{

auto state(const capa_observed & o) -> ThreadState
{
  ThreadState st;
  st.policy = o.policy;
  st.priority = o.priority;
  st.reset_on_fork = o.reset_on_fork;
  st.cpus.assign(o.cpus, o.cpus + o.cpus_len);  // NOLINT: cpus_len of the array
  return st;
}

auto checked(capa_status status) -> Result<void>
{
  if (status != CAPA_OK) {
    return ffi::error(status);
  }
  return {};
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

auto taken(char * s) -> std::string
{
  std::string out = s;
  capa_string_free(s);
  return out;
}

}  // namespace

auto Options::validate() const -> Result<void>
{
  const capa_options o = ffi::options(*this);
  return checked(capa_options_validate(&o));
}

auto detail::apply_to(int tid, const Options & opts) -> Result<void>
{
  const capa_options o = ffi::options(opts);
  return checked(capa_apply_to(tid, &o));
}

auto detail::apply(const Options & opts) -> Result<void>
{
  return apply_to(0, opts);
}

auto current() -> ThreadState
{
  capa_observed o{};
  capa_current(&o);
  return state(o);
}

auto this_tid() noexcept -> int
{
  return capa_this_tid();
}

auto observe(int tid) -> Result<ThreadState>
{
  capa_observed o{};
  if (const capa_status s = capa_observe(tid, &o); s != CAPA_OK) {
    return ffi::error(s);
  }
  return state(o);
}

auto Report::ok() const -> bool
{
  for (const auto & f : findings) {
    if (f.verdict == Verdict::Fail) {
      return false;
    }
  }
  return true;
}

auto Report::find(const char * id) const -> const Finding *
{
  for (const auto & f : findings) {
    if (f.id == id) {
      return &f;
    }
  }
  return nullptr;
}

auto Report::to_string() const -> std::string
{
  std::vector<capa_finding> views;
  views.reserve(findings.size());
  for (const auto & f : findings) {
    views.push_back({ffi::view(f.id), static_cast<std::uint32_t>(f.verdict), ffi::view(f.detail)});
  }
  return taken(capa_report_text(views.data(), views.size()));
}

auto preflight(const Options & opts, int control_priority, Strictness strict) -> Result<Report>
{
  return detail::preflight_to(0, opts, control_priority, strict);
}

auto detail::preflight_to(int tid, const Options & opts, int control_priority, Strictness strict)
  -> Result<Report>
{
  return preflight_at("", tid, opts, control_priority, strict);
}

auto detail::preflight_at(
  const std::string & root, int tid, const Options & opts, int control_priority,
  Strictness strict) -> Result<Report>
{
  const capa_options o = ffi::options(opts);
  capa_report * r = nullptr;
  const capa_status s = capa_preflight_at(
    ffi::view(root), tid, &o, control_priority, static_cast<std::uint32_t>(strict), &r);
  return report(s, r);
}

auto detail::mismatch(const Options & opts, const ThreadState & got) -> std::string
{
  const capa_options o = ffi::options(opts);
  const capa_thread_state g = ffi::thread_state(got);
  return taken(capa_mismatch(&o, &g));
}

auto detail::apply_checked_to(
  int tid, const Options & opts, Strictness strict, int control_priority) -> Result<Report>
{
  const capa_options o = ffi::options(opts);
  capa_report * r = nullptr;
  const capa_status s =
    capa_apply_checked_to(tid, &o, static_cast<std::uint32_t>(strict), control_priority, &r);
  return report(s, r);
}

auto apply_checked(const Options & opts, Strictness strict, int control_priority) -> Result<Report>
{
  return detail::apply_checked_to(0, opts, strict, control_priority);
}

}  // namespace capa
