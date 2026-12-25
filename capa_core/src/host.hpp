#ifndef CAPA_HOST_HPP
#define CAPA_HOST_HPP

#include "capa/spec.hpp"

#include <chrono>
#include <cstdint>
#include <optional>
#include <string>
#include <vector>

// Reading the host. Preflight and the counters are the Rust core's (core/src/preflight.rs,
// counters.rs); the helpers below serve the C++ that verify_process() still is.

namespace capa::host
{

class Fs
{
public:
  explicit Fs(std::string root = {}) : root_(std::move(root)) {}

  [[nodiscard]] auto read(const std::string & path) const -> std::optional<std::string>;
  [[nodiscard]] auto root() const -> const std::string & { return root_; }

private:
  std::string root_;
};

using Cpus = std::vector<std::uint32_t>;

auto trimmed(std::string s) -> std::string;
auto parse_cpu_list(const std::string & text) -> Cpus;
auto overlap(const Cpus & a, const Cpus & b) -> bool;
auto list_some(const std::vector<std::string> & items, std::size_t most) -> std::string;

// Seccomp, LSM label and hidepid of this process: what can refuse an RT request besides
// permission. Empty when none applies.
auto blocking_layers() -> std::string;

void preflight_into(
  Report & rep, const Fs & fs, int tid, const Options & opts, int control, Strictness strict);
auto preflight_spec(const Fs & fs, const Spec & spec) -> Report;

void verify_now(Report & rep, const Fs & fs, int tid, const ThreadState & st);
void verify_window(Report & rep, const Stage & stage, int tid, std::chrono::milliseconds window);

}  // namespace capa::host

#endif  // CAPA_HOST_HPP
