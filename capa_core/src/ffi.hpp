#ifndef CAPA_FFI_HPP
#define CAPA_FFI_HPP

#include "capa/spec.hpp"
#include "capa_ffi.h"

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <memory>
#include <string>

// Conversions between the C++ structs and the C views of capa_ffi.h. A view points into the C++
// object, which outlives the call it is passed to.

namespace capa::ffi
{

inline auto view(const std::string & s) -> capa_str
{
  return {s.data(), s.size()};
}

inline auto text(capa_str s) -> std::string
{
  return s.len == 0 ? std::string() : std::string(s.ptr, s.len);
}

inline auto options(const Options & o) -> capa_options
{
  return {
    static_cast<std::uint32_t>(o.policy), o.priority, o.cpus.data(), o.cpus.size(),
    static_cast<std::uint32_t>(o.children)};
}

inline auto stage(const Stage & s) -> capa_stage
{
  return {
    view(s.node),
    view(s.group),
    view(s.holds.subscription),
    view(s.holds.service),
    view(s.name),
    static_cast<std::uint32_t>(s.kind),
    s.external,
    s.expect_priority,
    view(s.match.irq),
    view(s.match.process),
    view(s.match.arg),
    view(s.match.thread),
    s.children_cpus.data(),
    s.children_cpus.size(),
    options(s.opts),
    static_cast<std::uint32_t>(s.strict),
    static_cast<std::int64_t>(s.deadline.count()),
    static_cast<std::int64_t>(s.deadline_step.count()),
    s.deadline_group,
    s.deadline_group_cpus,
    view(s.chain)};
}

inline auto thread_state(const ThreadState & st) -> capa_thread_state
{
  return {st.policy, st.priority, st.cpus.data(), st.cpus.size(), st.reset_on_fork};
}

// The Error of a call that did not return CAPA_OK.
inline auto error(capa_status status) -> Error
{
  const ErrorKind kind = status == CAPA_INVALID_ARGUMENT ? ErrorKind::InvalidArgument
                         : status == CAPA_SYSTEM         ? ErrorKind::System
                                                         : ErrorKind::Failed;
  return {kind, capa_last_error(), capa_last_errno()};
}

using ReportPtr = std::unique_ptr<capa_report, decltype(&capa_report_free)>;

// The findings of `r`, which this frees, appended to `rep`.
inline void append(Report & rep, capa_report * r)
{
  const ReportPtr owned(r, capa_report_free);
  const std::size_t n = capa_report_len(r);
  rep.findings.reserve(rep.findings.size() + n);
  for (std::size_t i = 0; i < n; ++i) {
    capa_finding f{};
    if (!capa_report_finding(r, i, &f)) {
      break;
    }
    rep.findings.push_back({text(f.id), static_cast<Verdict>(f.verdict), text(f.detail)});
  }
}

// For the calls that fail only on an enum value C++ cannot hold: such a failure is a bug in this
// wrapper, so it ends the process with the reason.
inline void expect_ok(capa_status status)
{
  if (status != CAPA_OK) {
    std::fprintf(stderr, "capa: %s\n", capa_last_error());
    std::abort();
  }
}

}  // namespace capa::ffi

#endif  // CAPA_FFI_HPP
