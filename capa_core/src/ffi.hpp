#ifndef CAPA_FFI_HPP
#define CAPA_FFI_HPP

#include "capa/spec.hpp"
#include "capa_ffi.h"

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <memory>
#include <string>
#include <vector>

// Conversions between the C++ structs and the C views of capa_ffi.h. A view points into the C++
// object, which outlives the call it is passed to.

namespace capa::detail
{

// Owns the Rust core's loaded file. A Spec shares it with its copies.
struct SpecHandle
{
  explicit SpecHandle(capa_spec * h) : p(h) {}
  ~SpecHandle() { capa_spec_free(p); }
  SpecHandle(const SpecHandle &) = delete;
  auto operator=(const SpecHandle &) -> SpecHandle & = delete;
  SpecHandle(SpecHandle &&) = delete;
  auto operator=(SpecHandle &&) -> SpecHandle & = delete;

  // A Spec owning `h`, with C++ copies of its stages and chains; empty for NULL.
  static auto spec(capa_spec * h) -> Spec;

  capa_spec * p;
};

}  // namespace capa::detail

namespace capa::ffi
{

inline auto raw(const Spec & spec) -> const capa_spec *
{
  const detail::SpecHandle * h = detail::handle(spec);
  return h != nullptr ? h->p : nullptr;
}

inline auto view(const std::string & s) -> capa_str
{
  return {s.data(), s.size()};
}

// A flag argument: capa_ffi.h passes none narrower than 32 bits.
inline auto flag(bool b) -> std::int32_t
{
  return b ? 1 : 0;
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

inline auto cpus(const std::uint32_t * p, std::size_t n) -> std::vector<std::uint32_t>
{
  // NOLINTNEXTLINE(cppcoreguidelines-pro-bounds-pointer-arithmetic): n cpus
  return n == 0 ? std::vector<std::uint32_t>() : std::vector<std::uint32_t>(p, p + n);
}

inline auto from_stage(const capa_stage & s) -> Stage
{
  Stage st;
  st.node = text(s.node);
  st.group = text(s.group);
  st.holds.subscription = text(s.holds_subscription);
  st.holds.service = text(s.holds_service);
  st.name = text(s.name);
  st.kind = static_cast<Kind>(s.kind);
  st.external = s.external;
  st.expect_priority = s.expect_priority;
  st.match.irq = text(s.match_irq);
  st.match.process = text(s.match_process);
  st.match.arg = text(s.match_arg);
  st.match.thread = text(s.match_thread);
  st.children_cpus = cpus(s.children_cpus, s.children_cpus_len);
  st.opts.policy = static_cast<Policy>(s.opts.policy);
  st.opts.priority = s.opts.priority;
  st.opts.cpus = cpus(s.opts.cpus, s.opts.cpus_len);
  st.opts.children = static_cast<Children>(s.opts.children);
  st.strict = static_cast<Strictness>(s.strict);
  st.deadline = std::chrono::milliseconds(s.deadline_ms);
  st.deadline_step = std::chrono::nanoseconds(s.deadline_step_ns);
  st.deadline_group = s.deadline_group;
  st.deadline_group_cpus = s.deadline_group_cpus;
  st.chain = text(s.chain);
  return st;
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
