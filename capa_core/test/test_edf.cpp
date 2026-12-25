#include "capa/spec.hpp"
#include "edf_module_util.hpp"
#include "result_test_util.hpp"

#include <gtest/gtest.h>
#include <sched.h>
#include <unistd.h>

#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <optional>
#include <string>
#include <thread>

// capa on a loaded capa_edf module: where /dev/capa_edf (or CAPA_EDF_DEVICE) opens, a bound
// deadline stage registers, and the module sets its thread's priorities. A process of its own,
// since the other capa_core tests keep the module out (edf_test_util.hpp).

namespace
{

using namespace std::chrono_literals;

// `top` 19: a registered thread waits at 20, a single job runs at 19 (the module's README).
constexpr int kPriority = 20;
constexpr int kTop = kPriority - 1;
constexpr auto kDeadline = 40ms;
// Of the kernel's left time against the one capa asked for: the BEGIN and a busy host.
constexpr auto kSlack = 10ms;
// Groups are global to the host; the capa_core tests take the first free one from here.
constexpr int kFirstGroup = 40;

using capa_edf_test::counts;
using capa_edf_test::GroupCounts;

// /edf on `cpu` in capa_edf group `group`, and /plain without a deadline.
auto spec_text(int group, std::uint32_t cpu) -> std::string
{
  return "capa:\n  chains:\n" + capa_edf_test::pads(group) +
         "    edf:\n      target: soft\n      deadline_ms: 40\n      stages:\n"
         "        - {node: /edf, policy: fifo, priority: 20, cpus: [" +
         std::to_string(cpu) +
         "]}\n    plain:\n      target: soft\n      stages:\n"
         "        - {node: /plain, policy: fifo, priority: 21}\n";
}

class EdfModule : public ::testing::Test
{
protected:
  void SetUp() override
  {
    if (const std::string why = capa_edf_test::unusable(); !why.empty()) {
      GTEST_SKIP() << why;
    }
    group_ = capa_edf_test::free_group(kFirstGroup);
    if (group_ < 0) {
      GTEST_SKIP() << "capa-edf: no free capa_edf group from " << kFirstGroup;
    }
    path_ = "/tmp/capa_edf_" + std::to_string(::getpid()) + ".yaml";
    std::ofstream(path_) << spec_text(group_, capa::current().cpus.front());
    ::setenv("CAPA_SPEC", path_.c_str(), 1);
    spec_ = must(capa::Spec::load(path_));
    if (
      must(capa::preflight(stage().opts)).find("policy-permission")->verdict != capa::Verdict::Ok) {
      GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
    }
  }
  void TearDown() override
  {
    ::unsetenv("CAPA_SPEC");
    if (!path_.empty()) {
      std::remove(path_.c_str());
    }
  }

  [[nodiscard]] auto stage() const -> const capa::Stage & { return *spec_.find("/edf"); }
  [[nodiscard]] auto group() const -> int { return group_; }

private:
  int group_ = -1;
  std::string path_;
  capa::Spec spec_;
};

}  // namespace

TEST_F(EdfModule, ABoundDeadlineStageRegistersAndLeavesWhenItsThreadEnds)
{
  ASSERT_EQ(stage().deadline_group, group());
  capa::Finding found;
  capa::ThreadState waiting;
  GroupCounts held;
  std::thread([&] {
    const auto rep = must(capa::bind("/edf"));
    if (const capa::Finding * f = rep.find("deadline-order")) {
      found = *f;
    }
    waiting = capa::current();
    held = counts(group());
  }).join();
  EXPECT_EQ(found.verdict, capa::Verdict::Ok) << found.detail;
  EXPECT_EQ(
    found.detail, "capa_edf group " + std::to_string(group()) + ", top " + std::to_string(kTop));
  EXPECT_EQ(waiting.policy, SCHED_FIFO);
  EXPECT_EQ(waiting.priority, kTop + 1) << "registered, no job";
  EXPECT_EQ(held.registered, 1);
  EXPECT_EQ(counts(group()).registered, 0) << "the thread's exit unregisters it";
  EXPECT_EQ(capa::deadline_order_fallbacks(), 0U);
}

// A single job runs at `top`; its time left comes from the kernel and is the deadline less the
// age, give or take the call.
TEST_F(EdfModule, AJobRunsAtTopWithTheKernelsTimeLeft)
{
  int in_job = 0;
  int after = 0;
  std::optional<std::chrono::nanoseconds> left;
  std::optional<std::chrono::nanoseconds> seen;
  std::thread([&] {
    must(capa::bind("/edf"));
    {
      const capa::DeadlineScope scope(5ms);
      in_job = capa::current().priority;
      left = scope.left();
      seen = capa::deadline_left();
    }
    after = capa::current().priority;
  }).join();
  EXPECT_EQ(in_job, kTop);
  EXPECT_EQ(after, kTop + 1);
  ASSERT_TRUE(left.has_value());
  EXPECT_LE(*left, kDeadline - 5ms);
  EXPECT_GE(*left, kDeadline - 5ms - kSlack);
  EXPECT_EQ(seen, left);
}

// A frame older than its deadline: the module's job ends late and capa counts the callback late.
TEST_F(EdfModule, ALateJobIsCountedByTheModuleAndByCapa)
{
  const GroupCounts before = counts(group());
  const std::uint64_t late = capa::detail::late(stage());
  std::optional<std::chrono::nanoseconds> left;
  std::thread([&] {
    must(capa::bind("/edf"));
    constexpr std::int64_t now = 10'000'000'000;
    const capa::detail::StampScope scope(std::uint64_t(now - 50'000'000), now);
    left = capa::deadline_left();
  }).join();
  ASSERT_TRUE(left.has_value());
  EXPECT_LE(*left, kDeadline - 50ms);
  EXPECT_GE(*left, kDeadline - 50ms - kSlack);
  EXPECT_EQ(capa::detail::late(stage()) - late, 1U);
  EXPECT_EQ(counts(group()).late - before.late, 1);
}

// Applying another stage takes the thread out of the module before the new stage is set, so the
// module's restore does not overwrite it.
TEST_F(EdfModule, ApplyingAnotherStageLeavesTheModule)
{
  GroupCounts while_bound;
  GroupCounts after;
  capa::ThreadState now;
  std::thread([&] {
    must(capa::bind("/edf"));
    while_bound = counts(group());
    must(capa::bind("/plain"));
    after = counts(group());
    now = capa::current();
  }).join();
  EXPECT_EQ(while_bound.registered, 1);
  EXPECT_EQ(after.registered, 0);
  EXPECT_EQ(now.policy, SCHED_FIFO);
  EXPECT_EQ(now.priority, 21);
  EXPECT_EQ(capa::deadline_order_fallbacks(), 0U);
}
