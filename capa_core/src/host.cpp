#include "host.hpp"

#include "ffi.hpp"
#include "parse_number.hpp"

#include <fcntl.h>
#include <unistd.h>

#include <algorithm>
#include <sstream>
#include <string_view>

namespace capa::host
{

namespace
{
auto contains(const Cpus & set, std::uint32_t cpu) -> bool
{
  return std::find(set.begin(), set.end(), cpu) != set.end();
}
}  // namespace

auto Fs::read(const std::string & p) const -> std::optional<std::string>
{
  const int fd = ::open((root_ + p).c_str(), O_RDONLY | O_CLOEXEC);
  if (fd < 0) {
    return std::nullopt;
  }
  std::string out;
  char buf[4096];
  ssize_t n = 0;
  while ((n = ::read(fd, buf, sizeof buf)) > 0) {
    out.append(buf, static_cast<std::size_t>(n));
  }
  ::close(fd);
  if (n < 0) {
    return std::nullopt;
  }
  return out;
}

auto trimmed(std::string s) -> std::string
{
  while (!s.empty() && (s.back() == '\n' || s.back() == ' ' || s.back() == '\t')) {
    s.pop_back();
  }
  std::size_t i = 0;
  while (i < s.size() && (s[i] == ' ' || s[i] == '\t')) {
    ++i;
  }
  return s.substr(i);
}

auto parse_cpu_list(const std::string & text) -> Cpus
{
  Cpus out;
  std::istringstream items(trimmed(text));
  std::string item;
  while (std::getline(items, item, ',')) {
    const std::string_view range(item);
    const auto dash = range.find('-');
    const auto first = detail::parse_number<std::uint32_t>(range.substr(0, dash));
    const auto last = dash == std::string_view::npos
                        ? first
                        : detail::parse_number<std::uint32_t>(range.substr(dash + 1));
    if (!first || !last) {
      break;
    }
    for (std::uint64_t c = *first; c <= *last; ++c) {
      out.push_back(static_cast<std::uint32_t>(c));
    }
  }
  return out;
}

auto overlap(const Cpus & a, const Cpus & b) -> bool
{
  return std::any_of(a.begin(), a.end(), [&](auto c) { return contains(b, c); });
}

auto list_some(const std::vector<std::string> & items, std::size_t most) -> std::string
{
  std::string out;
  for (std::size_t i = 0; i < items.size() && i < most; ++i) {
    out += (out.empty() ? "" : ", ") + items[i];
  }
  if (items.size() > most) {
    out += ", ... (" + std::to_string(items.size()) + " in all)";
  }
  return out;
}

auto blocking_layers() -> std::string
{
  char * s = capa_host_blocking_layers();
  std::string out = s;
  capa_string_free(s);
  return out;
}

void preflight_into(
  Report & rep, const Fs & fs, int tid, const Options & opts, int control, Strictness strict)
{
  const capa_options o = ffi::options(opts);
  capa_report * r = nullptr;
  ffi::expect_ok(capa_host_preflight(
    ffi::view(fs.root()), tid, &o, control, static_cast<std::uint32_t>(strict), &r));
  ffi::append(rep, r);
}

auto preflight_spec(const Fs & fs, const Spec & spec) -> Report
{
  std::vector<capa_stage> stages;
  stages.reserve(spec.stages().size());
  for (const Stage & s : spec.stages()) {
    stages.push_back(ffi::stage(s));
  }
  std::vector<std::size_t> items;
  std::vector<std::size_t> lens;
  for (const auto & chain : detail::chains(spec)) {
    items.insert(items.end(), chain.begin(), chain.end());
    lens.push_back(chain.size());
  }
  capa_report * r = nullptr;
  ffi::expect_ok(capa_host_preflight_spec(
    ffi::view(fs.root()), stages.data(), stages.size(), items.data(), lens.data(), lens.size(),
    &r));
  Report rep;
  ffi::append(rep, r);
  return rep;
}

void verify_now(Report & rep, const Fs & fs, int tid, const ThreadState & st)
{
  const capa_thread_state s = ffi::thread_state(st);
  capa_report * r = nullptr;
  ffi::expect_ok(capa_host_verify_now(ffi::view(fs.root()), tid, &s, &r));
  ffi::append(rep, r);
}

void verify_window(Report & rep, const Stage & stage, int tid, std::chrono::milliseconds window)
{
  const capa_stage s = ffi::stage(stage);
  capa_report * r = nullptr;
  ffi::expect_ok(capa_host_verify_window(&s, tid, window.count(), &r));
  ffi::append(rep, r);
}

}  // namespace capa::host

namespace capa
{

auto preflight(const Spec & spec) -> Report
{
  return host::preflight_spec(host::Fs{}, spec);
}

auto detail::preflight_at(const std::string & root, const Spec & spec) -> Report
{
  return host::preflight_spec(host::Fs(root), spec);
}

}  // namespace capa
