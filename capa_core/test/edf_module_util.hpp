#ifndef CAPA_EDF_MODULE_UTIL_HPP
#define CAPA_EDF_MODULE_UTIL_HPP

#include <fcntl.h>
#include <unistd.h>

#include <cerrno>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <sstream>
#include <string>

// For the tests that run capa on a loaded capa_edf module (test_edf.cpp of capa_core and
// capa_ros). Groups are global to the host, so each suite takes the first free one from its own
// number on, and gets it by padding the chain file with deadline groups that bind nothing.

namespace capa_edf_test
{

inline auto device() -> std::string
{
  const char * env = std::getenv("CAPA_EDF_DEVICE");
  return env != nullptr && *env != '\0' ? env : "/dev/capa_edf";
}

// Why the device cannot be used, or "" when it opens.
inline auto unusable() -> std::string
{
  const int fd = ::open(device().c_str(), O_RDWR | O_CLOEXEC);
  if (fd < 0) {
    return "capa-edf: no usable capa_edf device (" + device() + ": " + std::strerror(errno) + ")";
  }
  ::close(fd);
  return {};
}

struct GroupCounts
{
  int registered = 0;
  long long late = 0;
};

// /proc/capa_edf: a header, then `group top registered running jobs late changes`.
inline auto counts(int group) -> GroupCounts
{
  std::ifstream in("/proc/capa_edf");
  std::string line;
  std::getline(in, line);
  while (std::getline(in, line)) {
    std::istringstream cols(line);
    int g = -1;
    int top = 0;
    long long running = 0;
    long long jobs = 0;
    GroupCounts c;
    if ((cols >> g >> top >> c.registered >> running >> jobs >> c.late) && g == group) {
      return c;
    }
  }
  return {};
}

inline auto free_group(int from) -> int
{
  for (int g = from; g < 64; ++g) {
    if (counts(g).registered == 0) {
      return g;
    }
  }
  return -1;
}

// `group` chains of one deadline stage each, on cpus nothing runs on: the next deadline group of
// the file is number `group`.
inline auto pads(int group) -> std::string
{
  std::string out;
  for (int i = 0; i < group; ++i) {
    out += "    pad" + std::to_string(i) +
           ":\n      target: soft\n      deadline_ms: 40\n      stages:\n        - {node: /pad" +
           std::to_string(i) + ", policy: fifo, priority: 20, cpus: [" + std::to_string(900 + i) +
           "]}\n";
  }
  return out;
}

}  // namespace capa_edf_test

#endif  // CAPA_EDF_MODULE_UTIL_HPP
