// Components the container test loads. The groups are never named to capa: the chain file picks
// them by the default group and by what they hold. This library has its own copy of capa_core, as a
// user's component has.
#include "capa/spec.hpp"

#include <flux/subscription.hpp>
#include <rclcpp/rclcpp.hpp>
#include <rclcpp_components/register_node_macro.hpp>

#include "sensor_msgs/flux/imu.hpp"
#include <std_msgs/msg/u_int64.hpp>

#include <chrono>
#include <cstdint>
#include <string>

namespace capa_components_test
{

// odom and a flux subscription of stamped frames in the default group, traj and map in groups of
// their own, and a flux subscription in a fourth group. Neither flux callback calls capa.
class Planner : public rclcpp::Node
{
public:
  explicit Planner(const rclcpp::NodeOptions & options)
  : Node("planner", options),
    traj_group_(create_callback_group(rclcpp::CallbackGroupType::MutuallyExclusive)),
    map_group_(create_callback_group(rclcpp::CallbackGroupType::MutuallyExclusive)),
    frames_group_(create_callback_group(rclcpp::CallbackGroupType::MutuallyExclusive)),
    ran_at_(create_publisher<std_msgs::msg::UInt64>("/capa_ct/ran_at", 10)),
    odom_(create_subscription<std_msgs::msg::UInt64>(
      "/capa_ct/odom", 10,
      [this](const std_msgs::msg::UInt64 & age_ms) {
        const capa::DeadlineScope scope{std::chrono::milliseconds(age_ms.data)};
        std_msgs::msg::UInt64 priority;
        priority.data = static_cast<std::uint64_t>(capa::current().priority);
        ran_at_->publish(priority);
      })),
    traj_(subscribe("/capa_ct/traj", traj_group_)),
    map_(subscribe("/capa_ct/map", map_group_)),
    frames_(*this, "/capa_ct/frames", flux::QoS{}, [](const flux::Frame &) {}, {}),
    imu_(
      *this, "/capa_ct/imu", flux::QoS{},
      [this](const flux::Frame &) {
        std_msgs::msg::UInt64 priority;
        priority.data = static_cast<std::uint64_t>(capa::current().priority);
        imu_at_->publish(priority);
      },
      {}, sensor_msgs::flux_msg::Imu::kFingerprint),
    imu_at_(create_publisher<std_msgs::msg::UInt64>("/capa_ct/imu_at", 10))
  {
    frames_.add_to_callback_group(*this, frames_group_);
    imu_.add_to_callback_group(*this);
  }

private:
  auto subscribe(const std::string & topic, const rclcpp::CallbackGroup::SharedPtr & group)
    -> rclcpp::Subscription<std_msgs::msg::UInt64>::SharedPtr
  {
    rclcpp::SubscriptionOptions o;
    o.callback_group = group;
    return create_subscription<std_msgs::msg::UInt64>(
      topic, 10, [](const std_msgs::msg::UInt64 &) {}, o);
  }

  rclcpp::CallbackGroup::SharedPtr traj_group_;
  rclcpp::CallbackGroup::SharedPtr map_group_;
  rclcpp::CallbackGroup::SharedPtr frames_group_;
  rclcpp::Publisher<std_msgs::msg::UInt64>::SharedPtr ran_at_;
  rclcpp::Subscription<std_msgs::msg::UInt64>::SharedPtr odom_;
  rclcpp::Subscription<std_msgs::msg::UInt64>::SharedPtr traj_;
  rclcpp::Subscription<std_msgs::msg::UInt64>::SharedPtr map_;
  flux::Subscription frames_;
  flux::Subscription imu_;
  rclcpp::Publisher<std_msgs::msg::UInt64>::SharedPtr imu_at_;
};

}  // namespace capa_components_test

RCLCPP_COMPONENTS_REGISTER_NODE(capa_components_test::Planner)
