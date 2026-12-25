#include "record.hpp"

#include "capa_ffi.h"

#include <memory>
#include <string>

// The records are the Rust core's (capa_core/core/src/record.rs); these convert the types.

namespace capa::record
{

namespace
{

auto view(const std::string & s) -> capa_str
{
  return {s.data(), s.size()};
}

auto text(capa_str s) -> std::string
{
  return s.len == 0 ? std::string() : std::string(s.ptr, s.len);
}

auto last_error() -> std::string
{
  return capa_last_error();
}

}  // namespace

auto task_starttime(int pid, int tid) -> std::uint64_t
{
  return capa_task_starttime(pid, tid);
}

auto tasks_of(int pid) -> std::vector<Task>
{
  const std::unique_ptr<capa_tasks, decltype(&capa_tasks_free)> t(
    capa_record_tasks_of(pid), capa_tasks_free);
  const std::size_t n = capa_tasks_len(t.get());
  std::vector<Task> out;
  out.reserve(n);
  const capa_task * data = capa_tasks_data(t.get());
  for (std::size_t i = 0; i < n; ++i) {
    // NOLINTNEXTLINE(cppcoreguidelines-pro-bounds-pointer-arithmetic): capa_tasks_len items
    out.emplace_back(data[i].tid, data[i].start);
  }
  return out;
}

auto daemon_dir(std::string & why) -> std::string
{
  char * d = nullptr;
  if (capa_record_daemon_dir(&d) != CAPA_OK) {
    why = last_error();
    return {};
  }
  why.clear();
  std::string out = d;
  capa_string_free(d);
  return out;
}

auto publish(Writer writer, const std::vector<Entry> & entries) -> std::string
{
  std::vector<std::vector<capa_task>> earlier(entries.size());
  std::vector<capa_record_entry> lines;
  lines.reserve(entries.size());
  for (std::size_t i = 0; i < entries.size(); ++i) {
    const Entry & e = entries[i];
    for (const auto & [tid, start] : e.earlier) {
      earlier[i].push_back({tid, start});
    }
    lines.push_back(
      {view(e.node), view(e.group), view(e.name), e.pid, e.tid, e.tid_start, e.ask,
       earlier[i].data(), earlier[i].size()});
  }
  const std::uint32_t w = writer == Writer::Bind ? CAPA_WRITER_BIND : CAPA_WRITER_DAEMON;
  if (capa_record_publish(w, lines.data(), lines.size()) != CAPA_OK) {
    return last_error();
  }
  return {};
}

void forget_after_fork() noexcept
{
  capa_record_forget_after_fork();
}

auto read_live() -> std::vector<Process>
{
  const std::unique_ptr<capa_record_live, decltype(&capa_record_live_free)> live(
    capa_record_read_live(), capa_record_live_free);
  std::vector<Process> out;
  for (std::size_t i = 0; i < capa_record_live_len(live.get()); ++i) {
    Process proc;
    std::size_t n = 0;
    if (!capa_record_live_process(live.get(), i, &proc.pid, &n)) {
      break;
    }
    for (std::size_t j = 0; j < n; ++j) {
      capa_record_entry e{};
      if (!capa_record_live_entry(live.get(), i, j, &e)) {
        break;
      }
      Entry en{text(e.node), text(e.group), text(e.name), e.pid, e.tid, e.tid_start, e.ask, {}};
      en.earlier.reserve(e.earlier_len);
      for (std::size_t k = 0; k < e.earlier_len; ++k) {
        // NOLINTNEXTLINE(cppcoreguidelines-pro-bounds-pointer-arithmetic): earlier_len items
        en.earlier.emplace_back(e.earlier[k].tid, e.earlier[k].start);
      }
      proc.entries.push_back(std::move(en));
    }
    out.push_back(std::move(proc));
  }
  return out;
}

}  // namespace capa::record
