#include "../../capa_core/test/edf_test_util.hpp"
#include "../../capa_core/test/result_test_util.hpp"
#include "capa/flux.hpp"
#include "component_manager.hpp"

#include <class_loader/class_loader_core.hpp>
#include <composition_interfaces/srv/load_node.hpp>
#include <flux/publisher.hpp>
#include <rclcpp/rclcpp.hpp>

#include "sensor_msgs/flux/imu.hpp"
#include <std_msgs/msg/u_int64.hpp>

#include <gtest/gtest.h>
#include <rcutils/logging.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <future>
#include <map>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

namespace
{

using namespace std::chrono_literals;
using composition_interfaces::srv::LoadNode;

template <class P>
auto eventually(P done, std::chrono::milliseconds limit = 10000ms) -> bool
{
  const auto end = std::chrono::steady_clock::now() + limit;
  while (!done()) {
    if (std::chrono::steady_clock::now() > end) {
      return false;
    }
    std::this_thread::sleep_for(1ms);
  }
  return true;
}

std::mutex log_m;
std::vector<std::string> log_lines;
rcutils_logging_output_handler_t ros_handler = nullptr;

void capture(
  const rcutils_log_location_t * where, int severity, const char * name,
  rcutils_time_point_value_t stamp, const char * format, va_list * args)
{
  va_list copy;
  va_copy(copy, *args);
  char line[1024];
  std::vsnprintf(line, sizeof(line), format, copy);
  va_end(copy);
  {
    const std::lock_guard<std::mutex> lk(log_m);
    log_lines.emplace_back(line);
  }
  ros_handler(where, severity, name, stamp, format, args);
}

auto logged(const std::string & part) -> std::vector<std::string>
{
  const std::lock_guard<std::mutex> lk(log_m);
  std::vector<std::string> out;
  for (const auto & l : log_lines) {
    if (l.find(part) != std::string::npos) {
      out.push_back(l);
    }
  }
  return out;
}

// What each group thread of the planner ran with once the manager's hook returned, by the test
// topic the group holds.
class Manager : public capa::ComponentManager
{
public:
  explicit Manager(const std::string & name) : capa::ComponentManager(name) {}

  auto get_component_resources(const std::string & package, const std::string &) const
    -> std::vector<ComponentResource> override
  {
    if (package != "capa_components_test") {
      return {};
    }
    return {{"capa_components_test::Planner", CAPA_TEST_COMPONENTS}};
  }

  auto started() -> std::map<std::string, std::vector<std::uint32_t>>
  {
    const std::lock_guard<std::mutex> lk(m_);
    return started_;
  }

protected:
  void on_thread_start(
    const NodeBase::SharedPtr & node, const rclcpp::CallbackGroup::SharedPtr & group) override
  {
    capa::ComponentManager::on_thread_start(node, group);
    if (std::string(node->get_name()) != "planner") {
      return;
    }
    const auto subs = capa::flux::content(*node, group).subscriptions;
    std::string key;
    for (const char * t : {"/capa_ct/odom", "/capa_ct/traj", "/capa_ct/map", "/capa_ct/frames"}) {
      if (std::find(subs.begin(), subs.end(), t) != subs.end()) {
        key = t;
      }
    }
    const std::lock_guard<std::mutex> lk(m_);
    started_[key] = capa::current().cpus;
  }

private:
  std::mutex m_;
  std::map<std::string, std::vector<std::uint32_t>> started_;
};

class Container : public ::testing::Test
{
protected:
  void start(const std::string & spec)
  {
    // class_loader's graveyard of unloaded factories, made before the component library is opened
    // so that it is destroyed after it. Otherwise, on class_loader 2.9 (Lyrical), the library's
    // factory reads the freed graveyard at exit: the library stays mapped after its unload (unique
    // symbols), and a stock ComponentManager does the same.
    class_loader::impl::getMetaObjectGraveyard();
    path_ = "/tmp/capa_container_" + std::to_string(::getpid()) + ".yaml";
    std::ofstream(path_) << spec;
    ::setenv("CAPA_SPEC", path_.c_str(), 1);
    rclcpp::init(0, nullptr);
    ros_handler = rcutils_logging_get_output_handler();
    rcutils_logging_set_output_handler(capture);
    const std::string name = "capa_container_" + std::to_string(::getpid());
    manager_ = std::make_shared<Manager>(name);
    spinner_ = std::thread([this] {
      try {
        manager_->spin();
      } catch (const std::exception & e) {
        const std::lock_guard<std::mutex> lk(log_m);
        error_ = e.what();
      }
      done_ = true;
    });
    client_ = std::make_shared<rclcpp::Node>(name + "_client");
    load_ = client_->create_client<LoadNode>("/" + name + "/_container/load_node");
    ASSERT_TRUE(load_->wait_for_service(10s));
  }

  void TearDown() override
  {
    if (manager_) {
      manager_->cancel();
      spinner_.join();
      manager_.reset();
    }
    client_.reset();
    load_.reset();
    if (rclcpp::ok()) {
      rclcpp::shutdown();
    }
    rcutils_logging_set_output_handler(ros_handler);
    ::unsetenv("CAPA_SPEC");
    std::remove(path_.c_str());
    const std::lock_guard<std::mutex> lk(log_m);
    log_lines.clear();
  }

  auto load_planner() -> std::shared_future<LoadNode::Response::SharedPtr>
  {
    auto request = std::make_shared<LoadNode::Request>();
    request->package_name = "capa_components_test";
    request->plugin_name = "capa_components_test::Planner";
    return load_->async_send_request(request).future.share();
  }

  auto wait(const std::shared_future<LoadNode::Response::SharedPtr> & f)
    -> LoadNode::Response::SharedPtr
  {
    rclcpp::executors::SingleThreadedExecutor ex;
    ex.add_node(client_);
    EXPECT_EQ(ex.spin_until_future_complete(f, 10s), rclcpp::FutureReturnCode::SUCCESS);
    return f.get();
  }

  auto error() -> std::string
  {
    const std::lock_guard<std::mutex> lk(log_m);
    return error_;
  }

  // What priority the planner's callback ran at for a message of this age; -1 without an answer.
  auto ran_at(std::uint64_t age_ms) -> int
  {
    using std_msgs::msg::UInt64;
    std::promise<int> got;
    const auto sub = client_->create_subscription<UInt64>(
      "/capa_ct/ran_at", 10,
      [&](const UInt64 & priority) { got.set_value(static_cast<int>(priority.data)); });
    const auto pub = client_->create_publisher<UInt64>("/capa_ct/odom", 10);
    if (!eventually(
          [&] { return sub->get_publisher_count() > 0 && pub->get_subscription_count() > 0; })) {
      return -1;
    }
    UInt64 age;
    age.data = age_ms;
    pub->publish(age);
    auto f = got.get_future();
    rclcpp::executors::SingleThreadedExecutor ex;
    ex.add_node(client_);
    return ex.spin_until_future_complete(f, 10s) == rclcpp::FutureReturnCode::SUCCESS ? f.get()
                                                                                      : -1;
  }

  // What priority the planner's flux callback ran at for a frame stamped this long ago on the
  // container's clock; -1 without an answer.
  auto imu_ran_at(std::chrono::milliseconds age) -> int
  {
    using sensor_msgs::flux_msg::Imu;
    using std_msgs::msg::UInt64;
    std::promise<int> got;
    const auto sub = client_->create_subscription<UInt64>(
      "/capa_ct/imu_at", 10,
      [&](const UInt64 & priority) { got.set_value(static_cast<int>(priority.data)); });
    if (!eventually([&] { return sub->get_publisher_count() > 0; })) {
      return -1;
    }
    flux::PublisherOptions o;
    o.slot_size = 4096;
    o.slot_count = 4;
    flux::Publisher pub(*client_, "/capa_ct/imu", o, Imu::kFingerprint);
    // Until the planner's subscription has attached, so the frame's age is not the wait.
    if (!eventually([&] { return pub.subscriber_count() > 0; })) {
      return -1;
    }
    std::this_thread::sleep_for(100ms);
    const rclcpp::Time at = client_->now() - rclcpp::Duration(age);
    auto b = Imu::build__(pub);
    b.set__header__stamp(
      static_cast<std::int32_t>(at.nanoseconds() / 1'000'000'000),
      static_cast<std::uint32_t>(at.nanoseconds() % 1'000'000'000));
    if (b.commit__() != flux::Published::Ok) {
      return -1;
    }
    auto f = got.get_future();
    rclcpp::executors::SingleThreadedExecutor ex;
    ex.add_node(client_);
    return ex.spin_until_future_complete(f, 10s) == rclcpp::FutureReturnCode::SUCCESS ? f.get()
                                                                                      : -1;
  }

  [[nodiscard]] auto manager() const -> Manager & { return *manager_; }
  [[nodiscard]] auto done() const -> bool { return done_.load(); }

private:
  std::string path_;
  std::shared_ptr<Manager> manager_;
  std::thread spinner_;
  std::atomic<bool> done_{false};
  std::string error_;
  rclcpp::Node::SharedPtr client_;
  rclcpp::Client<LoadNode>::SharedPtr load_;
};

auto cpu(std::uint32_t c) -> std::string
{
  return "[" + std::to_string(c) + "]";
}

}  // namespace

// The default group and three groups the code never names to capa: one picked by the rclcpp
// subscription it holds, one by the flux subscription it holds, and one the file does not declare.
// The two stages that name no group of the node are reported at load, one line each.
TEST_F(Container, BindsTheDeclaredGroupsAndWarnsOfStagesThatBindNothing)
{
  const auto all = capa::current().cpus;
  if (all.size() < 5) {
    GTEST_SKIP() << "needs five cpus to tell the stages apart";
  }
  start(
    "capa:\n  chains:\n"
    "    c:\n"
    "      target: soft\n"
    "      stages:\n"
    "        - {node: /planner, cpus: " +
    cpu(all[0]) +
    "}\n"
    "        - {node: /planner, group: traj, holds: {subscription: /capa_ct/traj}, cpus: " +
    cpu(all[1]) +
    "}\n"
    "        - {node: /planner, group: frames, holds: {subscription: /capa_ct/frames}, cpus: " +
    cpu(all[2]) +
    "}\n"
    "        - {node: /planner, group: stale, holds: {subscription: /capa_ct/trajectory}, cpus: " +
    cpu(all[3]) +
    "}\n"
    "        - {node: /planner, group: work, cpus: " +
    cpu(all[4]) + "}\n");

  ASSERT_TRUE(wait(load_planner())->success);
  ASSERT_TRUE(eventually([&] { return manager().started().size() == 4; }));
  const auto started = manager().started();
  EXPECT_EQ(started.at("/capa_ct/odom"), std::vector<std::uint32_t>{all[0]});
  EXPECT_EQ(started.at("/capa_ct/traj"), std::vector<std::uint32_t>{all[1]});
  EXPECT_EQ(started.at("/capa_ct/frames"), std::vector<std::uint32_t>{all[2]});
  EXPECT_EQ(started.at("/capa_ct/map"), all);

  EXPECT_EQ(logged("bound to thread").size(), 3U);
  const auto unbound = logged("binds no thread");
  ASSERT_EQ(unbound.size(), 2U);
  EXPECT_NE(unbound[0].find("/planner/stale"), std::string::npos) << unbound[0];
  EXPECT_NE(unbound[1].find("/planner/work"), std::string::npos) << unbound[1];
}

// A stage the host refuses stops the container with the stage's name, whatever the chain's
// target: a thread does not run at a priority other than the file says.
TEST_F(Container, ARefusedStageStopsTheContainer)
{
  capa::Options fifo;
  fifo.policy = capa::Policy::Fifo;
  fifo.priority = 10;
  if (must(capa::preflight(fifo)).ok()) {
    GTEST_SKIP() << "capa-cap:rtprio this host grants SCHED_FIFO, so nothing refuses the stage";
  }
  start(
    "capa:\n  chains:\n"
    "    c:\n"
    "      target: soft\n"
    "      stages:\n"
    "        - {node: /planner, group: traj, holds: {subscription: /capa_ct/traj}, policy: fifo, "
    "priority: 10}\n");

  load_planner();
  ASSERT_TRUE(eventually([&] { return done(); }));
  EXPECT_NE(error().find("capa: stage /planner/traj"), std::string::npos) << error();
}

TEST_F(Container, TwoStagesOnOneGroupRefuseTheLoad)
{
  start(
    "capa:\n  chains:\n"
    "    c:\n"
    "      target: soft\n"
    "      stages:\n"
    "        - {node: /planner}\n"
    "        - {node: /planner, group: odom, holds: {subscription: /capa_ct/odom}}\n");

  const auto response = wait(load_planner());
  EXPECT_FALSE(response->success);
  EXPECT_NE(response->error_message.find("one group is one thread"), std::string::npos)
    << response->error_message;
}

// The container binds the thread and the component, a library with its own copy of capa_core, opens
// the scope. Both use the executable's copy only because it is exported: rclcpp's tracetools has
// every executable linked with -rdynamic.
TEST_F(Container, AComponentsScopeSeesTheStageTheContainerBound)
{
  capa::Options fifo;
  fifo.policy = capa::Policy::Fifo;
  fifo.priority = 20;
  if (!must(capa::preflight(fifo)).ok()) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  start(
    "capa:\n  chains:\n"
    "    c:\n"
    "      target: soft\n"
    "      deadline_ms: 50\n"
    "      stages:\n"
    "        - {node: /planner, policy: fifo, priority: 20}\n");
  ASSERT_TRUE(wait(load_planner())->success);
  EXPECT_EQ(ran_at(0), 16);
  EXPECT_EQ(ran_at(60), 20);
}

// The component's flux callback opens no scope: the container's hook does, by the frame's stamp.
TEST_F(Container, AFluxCallbackOfADeadlineStageRunsByItsFramesStamp)
{
  capa::Options fifo;
  fifo.policy = capa::Policy::Fifo;
  fifo.priority = 20;
  if (!must(capa::preflight(fifo)).ok()) {
    GTEST_SKIP() << "capa-cap:rtprio no SCHED_FIFO here";
  }
  start(
    "capa:\n  chains:\n"
    "    c:\n"
    "      target: soft\n"
    "      deadline_ms: 50\n"
    "      stages:\n"
    "        - {node: /planner, policy: fifo, priority: 20}\n");
  ASSERT_TRUE(wait(load_planner())->success);
  EXPECT_EQ(imu_ran_at(0ms), 16);
  EXPECT_EQ(imu_ran_at(60ms), 20);
}
