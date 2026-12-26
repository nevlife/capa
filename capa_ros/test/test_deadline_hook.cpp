#include "../../capa_core/test/edf_test_util.hpp"
#include "../../capa_core/test/result_test_util.hpp"
#include "capa/flux.hpp"

#include <flux/join.hpp>
#include <flux/partitioned_executor.hpp>
#include <flux/publisher.hpp>
#include <flux/subscription.hpp>
#include <rclcpp/rclcpp.hpp>

#include "sensor_msgs/flux/imu.hpp"

#include <gtest/gtest.h>
#include <unistd.h>

#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

// A group bound to a stage with a deadline: its flux callbacks run in a DeadlineScope by their
// frames' header stamps, and none of them calls capa.

namespace
{

using namespace std::chrono_literals;
using Imu = sensor_msgs::flux_msg::Imu;

// One chain of 4 s on one stage: a step is 400 ms, so a fresh frame runs 4 below the stage's 20
// and one 3.8 s old at 20. Long, because a frame stays fresh only while it reaches its callback
// within 2.4 s, and the test thread that stamps and sends it may be descheduled on a busy host (a
// 40 ms deadline failed so under TSan).
constexpr const char * kSpec = R"(
capa:
  chains:
    c:
      target: soft
      deadline_ms: 4000
      stages:
        - {node: /dlh_node, group: work, policy: fifo, priority: 20}
)";

class DeadlineHook : public ::testing::Test
{
protected:
  void SetUp() override
  {
    path_ = "/tmp/capa_dlh_" + std::to_string(::getpid()) + ".yaml";
    std::ofstream(path_) << kSpec;
    ::setenv("CAPA_SPEC", path_.c_str(), 1);
    const auto spec = must(capa::Spec::load(path_));
    if (
      must(capa::preflight(spec.stages().front().opts)).find("policy-permission")->verdict !=
      capa::Verdict::Ok) {
      GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
    }
    stage_ = spec.stages().front();
    rclcpp::init(0, nullptr);
    node_ = std::make_shared<rclcpp::Node>("dlh_node");
    group_ = node_->create_callback_group(rclcpp::CallbackGroupType::MutuallyExclusive, false);
  }
  void TearDown() override
  {
    stop();
    node_.reset();
    if (rclcpp::ok()) {
      rclcpp::shutdown();
    }
    ::unsetenv("CAPA_SPEC");
    std::remove(path_.c_str());
  }

  static auto topic(const char * name) -> std::string
  {
    return "/dlh" + std::to_string(::getpid()) + "_" + name;
  }
  auto imu_pub(const char * name) -> flux::Publisher
  {
    flux::PublisherOptions o;
    o.slot_size = 4096;
    o.slot_count = 4;
    return flux::Publisher(*node_, topic(name), o, Imu::kFingerprint);
  }
  // A frame stamped `age` before the node's clock reads now.
  void send(flux::Publisher & pub, std::chrono::milliseconds age)
  {
    const rclcpp::Time at = node_->now() - rclcpp::Duration(age);
    auto b = Imu::build__(pub);
    b.set__header__stamp(
      static_cast<std::int32_t>(at.nanoseconds() / 1'000'000'000),
      static_cast<std::uint32_t>(at.nanoseconds() % 1'000'000'000));
    ASSERT_EQ(b.commit__(), flux::Published::Ok);
  }

  // Spins on a thread from here on: the frames are sent once the group's thread is bound, so their
  // age is not the thread's start.
  void spin(flux::PartitionedExecutor & ex, const std::vector<const flux::Subscription *> & subs)
  {
    spinner_ = std::thread([&ex] { ex.spin(); });
    ex_ = &ex;
    const auto end = std::chrono::steady_clock::now() + 5s;
    const auto attached = [&] {
      for (const flux::Subscription * s : subs) {
        if (!s->attached()) {
          return false;
        }
      }
      return true;
    };
    while (std::chrono::steady_clock::now() < end && !attached()) {
      std::this_thread::sleep_for(1ms);
    }
    std::this_thread::sleep_for(50ms);
  }
  void stop()
  {
    if (spinner_.joinable()) {
      ex_->cancel();
      spinner_.join();
    }
  }
  // Until `n` callbacks recorded, or 5 s.
  auto ran(std::size_t n) -> bool
  {
    const auto end = std::chrono::steady_clock::now() + 5s;
    while (std::chrono::steady_clock::now() < end && seen() < n) {
      std::this_thread::sleep_for(1ms);
    }
    return seen() >= n;
  }
  void record(int priority)
  {
    const std::lock_guard<std::mutex> lk(m_);
    at_.push_back(priority);
  }
  auto seen() -> std::size_t
  {
    const std::lock_guard<std::mutex> lk(m_);
    return at_.size();
  }
  auto at() -> std::vector<int>
  {
    const std::lock_guard<std::mutex> lk(m_);
    return at_;
  }

  [[nodiscard]] auto node() const -> const rclcpp::Node::SharedPtr & { return node_; }
  [[nodiscard]] auto group() const -> const rclcpp::CallbackGroup::SharedPtr & { return group_; }
  [[nodiscard]] auto stage() const -> const capa::Stage & { return stage_; }

private:
  std::string path_;
  std::thread spinner_;
  flux::PartitionedExecutor * ex_ = nullptr;
  capa::Stage stage_;
  rclcpp::Node::SharedPtr node_;
  rclcpp::CallbackGroup::SharedPtr group_;
  std::mutex m_;
  std::vector<int> at_;
};

}  // namespace

// The callback records the priority it runs at, then opens a scope of its own, which ends at the
// priority the outer one gave.
TEST_F(DeadlineHook, AFluxCallbackRunsAtThePriorityItsFramesStampGives)
{
  auto pub = imu_pub("sub");
  flux::Subscription sub(
    *node(), topic("sub"), 4,
    [this](const flux::Frame &) {
      record(capa::current().priority);
      {
        const capa::DeadlineScope inner(3800ms);
        record(capa::current().priority);
      }
      record(capa::current().priority);
    },
    {}, Imu::kFingerprint);
  flux::PartitionedExecutor ex;
  ex.add(sub, group());
  ex.add_node(node());
  must(capa::flux::bind(ex, *node(), group(), "work"));
  const std::uint64_t before = capa::flux::unstamped(stage());
  spin(ex, {&sub});
  send(pub, 0ms);
  ASSERT_TRUE(ran(3));
  send(pub, 3800ms);
  ASSERT_TRUE(ran(6));
  stop();
  EXPECT_EQ(at(), (std::vector<int>{16, 20, 16, 20, 20, 20}));
  EXPECT_EQ(capa::flux::unstamped(stage()), before);
}

TEST_F(DeadlineHook, AFrameWithoutAStampRunsAtTheStagesPriorityAndIsCounted)
{
  flux::PublisherOptions o;
  o.slot_size = 4096;
  o.slot_count = 4;
  flux::Publisher pub(*node(), topic("bare"), o);
  flux::Subscription sub(
    *node(), topic("bare"), 4, [this](const flux::Frame &) { record(capa::current().priority); },
    {});
  flux::PartitionedExecutor ex;
  ex.add(sub, group());
  ex.add_node(node());
  must(capa::flux::bind(ex, *node(), group(), "work"));
  const std::uint64_t before = capa::flux::unstamped(stage());
  spin(ex, {&sub});
  ASSERT_EQ(pub.publish("x", 1), flux::Published::Ok);
  ASSERT_EQ(pub.publish("y", 1), flux::Published::Ok);
  ASSERT_TRUE(ran(2));
  stop();
  EXPECT_EQ(at(), (std::vector<int>{20, 20}));
  EXPECT_EQ(capa::flux::unstamped(stage()) - before, 2U);
}

// A fresh frame beside one 3.8 s old: the old one decides.
TEST_F(DeadlineHook, AJoinRunsByItsOldestStamp)
{
  auto pa = imu_pub("join_a");
  auto pb = imu_pub("join_b");
  flux::Subscription a(*node(), topic("join_a"), 4, nullptr, {}, Imu::kFingerprint);
  flux::Subscription b(*node(), topic("join_b"), 4, nullptr, {}, Imu::kFingerprint);
  flux::Join join({a, b}, [this](std::vector<flux::Frame> &) { record(capa::current().priority); });
  flux::PartitionedExecutor ex;
  ex.add(join, group());
  ex.add_node(node());
  must(capa::flux::bind(ex, *node(), group(), "work"));
  spin(ex, {&a, &b});
  send(pa, 0ms);
  send(pb, 3800ms);
  ASSERT_TRUE(ran(1));
  send(pa, 0ms);
  send(pb, 0ms);
  ASSERT_TRUE(ran(2));
  stop();
  EXPECT_EQ(at(), (std::vector<int>{20, 16}));
}

// A Join's latest input hands the same frame to every run: its stamp says nothing of the run's
// age. A run whose consumed input has no stamp (one never set reads 0) is unstamped.
TEST_F(DeadlineHook, AJoinsLatestInputDoesNotSetTheAge)
{
  auto pa = imu_pub("latest_a");
  auto pp = imu_pub("latest_p");
  flux::Subscription a(*node(), topic("latest_a"), 4, nullptr, {}, Imu::kFingerprint);
  flux::Subscription pose(*node(), topic("latest_p"), 4, nullptr, {}, Imu::kFingerprint);
  flux::JoinOptions o;
  o.latest = {pose};
  flux::Join join({a}, [this](std::vector<flux::Frame> &) { record(capa::current().priority); }, o);
  flux::PartitionedExecutor ex;
  ex.add(join, group());
  ex.add_node(node());
  must(capa::flux::bind(ex, *node(), group(), "work"));
  const std::uint64_t before = capa::flux::unstamped(stage());
  spin(ex, {&a, &pose});
  send(pp, 20s);
  send(pa, 0ms);
  ASSERT_TRUE(ran(1));
  auto unset = Imu::build__(pa);
  unset.set__header__stamp(0, 0);
  ASSERT_EQ(unset.commit__(), flux::Published::Ok);
  ASSERT_TRUE(ran(2));
  stop();
  EXPECT_EQ(at(), (std::vector<int>{16, 20}));
  EXPECT_EQ(capa::flux::unstamped(stage()) - before, 1U);
}

// The group already has a callback hook, so capa's is refused: the thread is left as capa found
// it rather than bound without the hook.
TEST_F(DeadlineHook, ARefusedCallbackHookLeavesTheGroupUnbound)
{
  auto pub = imu_pub("refused");
  flux::Subscription sub(
    *node(), topic("refused"), 4, [this](const flux::Frame &) { record(capa::current().priority); },
    {}, Imu::kFingerprint);
  flux::PartitionedExecutor ex;
  ex.add(sub, group());
  ex.add_node(node());
  ex.on_callback(
    group(), [](const flux::Frame *, std::size_t, std::size_t, const auto & run) { run(); });
  const int unbound = capa::current().priority;
  EXPECT_EQ(
    kind_of(capa::flux::bind(ex, *node(), group(), "work")), capa::ErrorKind::InvalidArgument);
  spin(ex, {&sub});
  send(pub, 0ms);
  ASSERT_TRUE(ran(1));
  stop();
  EXPECT_EQ(at(), std::vector<int>{unbound});
}

// A frame past its deadline runs at the stage's priority and is counted; deadline_left() tells the
// callback, which may skip it.
TEST_F(DeadlineHook, ACallbackPastItsDeadlineIsCountedAndSeesItsTimeLeft)
{
  auto pub = imu_pub("late");
  flux::Subscription sub(
    *node(), topic("late"), 4,
    [this](const flux::Frame &) {
      record(capa::current().priority);
      const auto left = capa::deadline_left();
      record(!left ? 0 : *left < 0ns ? -1 : 1);
    },
    {}, Imu::kFingerprint);
  flux::PartitionedExecutor ex;
  ex.add(sub, group());
  ex.add_node(node());
  must(capa::flux::bind(ex, *node(), group(), "work"));
  const std::uint64_t before = capa::flux::late(stage());
  spin(ex, {&sub});
  send(pub, 1s);
  ASSERT_TRUE(ran(2));
  send(pub, 6s);
  ASSERT_TRUE(ran(4));
  stop();
  EXPECT_EQ(at(), (std::vector<int>{16, 1, 20, -1}));
  EXPECT_EQ(capa::flux::late(stage()) - before, 1U);
}
