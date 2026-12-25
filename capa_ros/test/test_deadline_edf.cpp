#include "../../capa_core/test/edf_module_util.hpp"
#include "../../capa_core/test/result_test_util.hpp"
#include "capa/flux.hpp"

#include <flux/partitioned_executor.hpp>
#include <flux/publisher.hpp>
#include <flux/subscription.hpp>
#include <rclcpp/rclcpp.hpp>

#include "sensor_msgs/flux/imu.hpp"

#include <gtest/gtest.h>
#include <unistd.h>

#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

// The flux callback hook on a loaded capa_edf module: the group's thread registers, and each flux
// callback is a job the module ranks by its frame's stamp. A process of its own, since the other
// capa_ros tests keep the module out (edf_test_util.hpp).

namespace
{

using namespace std::chrono_literals;
using Imu = sensor_msgs::flux_msg::Imu;

constexpr int kTop = 19;  // priority 20: a registered thread waits at 20, a single job runs at 19
constexpr auto kDeadline = 40ms;
constexpr auto kSlack = 10ms;
constexpr int kFirstGroup = 48;  // capa_core's suite starts at 40

struct Seen
{
  int priority = 0;
  std::chrono::nanoseconds left{0};
  bool has_left = false;
};

class DeadlineEdf : public ::testing::Test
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
    path_ = "/tmp/capa_dle_" + std::to_string(::getpid()) + ".yaml";
    std::ofstream(path_) << "capa:\n  chains:\n" + capa_edf_test::pads(group_) +
                              "    c:\n      target: soft\n      deadline_ms: 40\n      stages:\n"
                              "        - {node: /dle_node, group: work, policy: fifo, priority: "
                              "20, cpus: [" +
                              std::to_string(capa::current().cpus.front()) + "]}\n";
    ::setenv("CAPA_SPEC", path_.c_str(), 1);
    const auto spec = must(capa::Spec::load(path_));
    stage_ = *spec.find("/dle_node", "work");
    if (
      must(capa::preflight(stage_.opts)).find("policy-permission")->verdict != capa::Verdict::Ok) {
      GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
    }
    rclcpp::init(0, nullptr);
    node_ = std::make_shared<rclcpp::Node>("dle_node");
    group_ptr_ = node_->create_callback_group(rclcpp::CallbackGroupType::MutuallyExclusive, false);
  }
  void TearDown() override
  {
    node_.reset();
    if (rclcpp::ok()) {
      rclcpp::shutdown();
    }
    ::unsetenv("CAPA_SPEC");
    if (!path_.empty()) {
      std::remove(path_.c_str());
    }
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
  void record()
  {
    const auto left = capa::deadline_left();
    const std::lock_guard<std::mutex> lk(m_);
    seen_.push_back({capa::current().priority, left.value_or(0ns), left.has_value()});
  }
  auto ran(std::size_t n) -> bool
  {
    const auto end = std::chrono::steady_clock::now() + 5s;
    while (std::chrono::steady_clock::now() < end) {
      {
        const std::lock_guard<std::mutex> lk(m_);
        if (seen_.size() >= n) {
          return true;
        }
      }
      std::this_thread::sleep_for(1ms);
    }
    return false;
  }
  auto seen() -> std::vector<Seen>
  {
    const std::lock_guard<std::mutex> lk(m_);
    return seen_;
  }

  [[nodiscard]] auto node() const -> const rclcpp::Node::SharedPtr & { return node_; }
  [[nodiscard]] auto group() const -> int { return group_; }
  [[nodiscard]] auto callback_group() const -> const rclcpp::CallbackGroup::SharedPtr &
  {
    return group_ptr_;
  }
  [[nodiscard]] auto stage() const -> const capa::Stage & { return stage_; }

private:
  int group_ = -1;
  std::string path_;
  capa::Stage stage_;
  rclcpp::Node::SharedPtr node_;
  rclcpp::CallbackGroup::SharedPtr group_ptr_;
  std::mutex m_;
  std::vector<Seen> seen_;
};

}  // namespace

// A fresh frame is a job at `top` with the kernel's time left; a frame older than its deadline is
// counted late by capa and by the module. The group's thread leaves the module when it ends.
TEST_F(DeadlineEdf, AFluxCallbackIsAJobOfTheModule)
{
  const std::string topic = "/dle" + std::to_string(::getpid());
  flux::PublisherOptions o;
  o.slot_size = 4096;
  o.slot_count = 4;
  flux::Publisher pub(*node(), topic, o, Imu::kFingerprint);
  flux::Subscription sub(
    *node(), topic, 4, [this](const flux::Frame &) { record(); }, {}, Imu::kFingerprint);
  const std::uint64_t late = capa::flux::late(stage());
  const capa_edf_test::GroupCounts before = capa_edf_test::counts(group());
  capa_edf_test::GroupCounts spinning;
  {
    flux::PartitionedExecutor ex;
    ex.add(sub, callback_group());
    ex.add_node(node());
    must(capa::flux::bind(ex, *node(), callback_group(), "work"));
    std::thread spinner([&ex] { ex.spin(); });
    const auto end = std::chrono::steady_clock::now() + 5s;
    while (std::chrono::steady_clock::now() < end && !sub.attached()) {
      std::this_thread::sleep_for(1ms);
    }
    std::this_thread::sleep_for(50ms);
    send(pub, 0ms);
    ASSERT_TRUE(ran(1));
    send(pub, 50ms);
    ASSERT_TRUE(ran(2));
    spinning = capa_edf_test::counts(group());
    ex.cancel();
    spinner.join();
  }
  const auto at = seen();
  ASSERT_EQ(at.size(), 2U);
  EXPECT_EQ(at[0].priority, kTop);
  ASSERT_TRUE(at[0].has_left);
  EXPECT_LE(at[0].left, kDeadline);
  EXPECT_GE(at[0].left, kDeadline - kSlack);
  ASSERT_TRUE(at[1].has_left);
  EXPECT_LE(at[1].left, kDeadline - 50ms);
  EXPECT_GE(at[1].left, kDeadline - 50ms - kSlack);
  EXPECT_EQ(capa::flux::late(stage()) - late, 1U);
  EXPECT_EQ(spinning.registered, 1);
  EXPECT_EQ(capa_edf_test::counts(group()).late - before.late, 1);
  EXPECT_EQ(capa_edf_test::counts(group()).registered, 0) << "the group's thread ended";
}
