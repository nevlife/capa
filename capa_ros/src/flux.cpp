#include "capa/flux.hpp"

#include <flux/detail/group_member.hpp>
#include <flux/subscription.hpp>
#include <rclcpp/logging.hpp>

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <optional>
#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

namespace capa::flux
{

namespace detail
{

// An rclcpp callback group has no name and does not know its node, so the pairing at this call
// is the only link between the file's (node, label) and a thread. It is checked here.
auto owned_group(
  rclcpp::Node & node, const rclcpp::CallbackGroup::SharedPtr & group,
  const char * caller) -> Result<rclcpp::CallbackGroup::SharedPtr>
{
  const auto base = node.get_node_base_interface();
  if (!group) {
    return base->get_default_callback_group();
  }
  bool owned = false;
  base->for_each_callback_group(
    [&](const rclcpp::CallbackGroup::SharedPtr & g) { owned = owned || g == group; });
  if (!owned) {
    return Error{
      ErrorKind::InvalidArgument, std::string("capa: ") + caller +
                                    ": the group does not belong to node " +
                                    base->get_fully_qualified_name()};
  }
  return group;
}

auto stage_group(
  rclcpp::Node & node, const rclcpp::CallbackGroup::SharedPtr & group,
  const Stage & stage) -> Result<rclcpp::CallbackGroup::SharedPtr>
{
  if (auto r = capa::detail::reject_external(stage, "flux::apply_checked()"); !r) {
    return r.error();
  }
  const std::string where = capa::detail::stage_name(stage);
  const std::string actual = node.get_fully_qualified_name();
  if (stage.node != actual) {
    return Error{
      ErrorKind::InvalidArgument, "capa: flux::apply_checked: stage " + where + " names node " +
                                    stage.node + " but was handed node " + actual};
  }
  auto owned = owned_group(node, group, "flux::apply_checked");
  if (!owned) {
    return owned;
  }
  auto g = *std::move(owned);
  if (!stage.holds.empty()) {
    const GroupContent c = content(*node.get_node_base_interface(), g);
    const auto & names = stage.holds.subscription.empty() ? c.services : c.subscriptions;
    const auto & name =
      stage.holds.subscription.empty() ? stage.holds.service : stage.holds.subscription;
    if (std::find(names.begin(), names.end(), name) == names.end()) {
      return Error{
        ErrorKind::InvalidArgument, "capa: flux::apply_checked: stage " + where + " holds " + name +
                                      ", and the group handed over does not"};
    }
    return g;
  }
  const bool is_default = node.get_node_base_interface()->get_default_callback_group() == g;
  if (stage.group.empty() && !is_default) {
    return Error{
      ErrorKind::InvalidArgument,
      "capa: flux::apply_checked: stage " + where +
        " names no group, which the file means as the node's default callback group, but the "
        "group handed over is not that one"};
  }
  if (!stage.group.empty() && is_default) {
    return Error{
      ErrorKind::InvalidArgument,
      "capa: flux::apply_checked: stage " + where +
        " names a group, but the group handed over is the node's default one, which the file "
        "spells as an omitted label"};
  }
  return g;
}

namespace
{

auto groups_of(rclcpp::node_interfaces::NodeBaseInterface & node)
  -> std::vector<rclcpp::CallbackGroup::SharedPtr>
{
  std::vector<rclcpp::CallbackGroup::SharedPtr> out;
  node.for_each_callback_group(
    [&](const rclcpp::CallbackGroup::SharedPtr & g) { out.push_back(g); });
  return out;
}

auto resolve(
  const Spec & spec, rclcpp::node_interfaces::NodeBaseInterface & node,
  const std::vector<rclcpp::CallbackGroup::SharedPtr> & groups)
  -> Result<std::vector<const Stage *>>
{
  std::vector<GroupContent> contents;
  contents.reserve(groups.size());
  for (const auto & g : groups) {
    contents.push_back(content(node, g));
  }
  return spec.declared(node.get_fully_qualified_name(), contents);
}

}  // namespace

auto deadline_hook(rclcpp::Clock::SharedPtr clock, rclcpp::Logger logger, const Stage & stage)
  -> CallbackHook
{
  return
    [clock = std::move(clock), logger = std::move(logger), name = capa::detail::stage_name(stage)](
      const ::flux::Frame * frames, std::size_t count, std::size_t latest,
      const std::function<void()> & run) {
      std::optional<std::uint64_t> oldest;
      for (std::size_t i = 0; i + latest < count; ++i) {
        // NOLINTNEXTLINE(*-pointer-arithmetic): flux hands `count` frames
        oldest = capa::detail::oldest_stamp(oldest, frames[i].stamp_ns());
      }
      const capa::detail::StampScope scope(oldest, clock->now().nanoseconds());
      if (scope.first_unstamped()) {
        RCLCPP_WARN(
          logger,
          "capa: stage %s: a flux callback's frames carry no header stamp, so it runs at the "
          "stage's own priority; capa::flux::unstamped() counts such callbacks",
          name.c_str());
      }
      if (scope.first_far()) {
        RCLCPP_WARN(
          logger,
          "capa: stage %s: a frame's header stamp is more than %d deadlines old, so it is likely "
          "of another clock than this node's (another host, or a container clock that is not the "
          "components'); such a frame runs late, at the stage's own priority, and "
          "capa::flux::late() counts late callbacks",
          name.c_str(), capa::detail::kFarDeadlines);
      }
      run();
    };
}

auto declared_groups(const Spec & spec, rclcpp::node_interfaces::NodeBaseInterface & node)
  -> Result<std::vector<std::pair<rclcpp::CallbackGroup::SharedPtr, const Stage *>>>
{
  const auto groups = groups_of(node);
  const auto resolved = resolve(spec, node, groups);
  if (!resolved) {
    return resolved.error();
  }
  const auto & stages = *resolved;
  std::vector<std::pair<rclcpp::CallbackGroup::SharedPtr, const Stage *>> out;
  for (std::size_t i = 0; i < groups.size(); ++i) {
    if (stages[i] != nullptr) {
      out.emplace_back(groups[i], stages[i]);
    }
  }
  return out;
}

}  // namespace detail

auto unstamped(const Stage & stage) -> std::uint64_t
{
  return capa::detail::unstamped(stage);
}

auto late(const Stage & stage) -> std::uint64_t
{
  return capa::detail::late(stage);
}

auto content(
  rclcpp::node_interfaces::NodeBaseInterface & node,
  const rclcpp::CallbackGroup::SharedPtr & group) -> GroupContent
{
  const auto g = group ? group : node.get_default_callback_group();
  GroupContent c;
  c.is_default = g == node.get_default_callback_group();
  g->collect_all_ptrs(
    [&](const rclcpp::SubscriptionBase::SharedPtr & s) {
      c.subscriptions.emplace_back(s->get_topic_name());
    },
    [&](const rclcpp::ServiceBase::SharedPtr & s) {
      c.services.emplace_back(s->get_service_name());
    },
    [](const rclcpp::ClientBase::SharedPtr &) {}, [](const rclcpp::TimerBase::SharedPtr &) {},
    [&](const rclcpp::Waitable::SharedPtr & w) {
      const auto member = std::dynamic_pointer_cast<::flux::detail::GroupMember>(w);
      if (!member) {
        return;
      }
      if (const auto * s = dynamic_cast<const ::flux::Subscription *>(&member->source())) {
        c.subscriptions.push_back(s->topic_name());
      }
    });
  return c;
}

auto declared(
  const Spec & spec, rclcpp::node_interfaces::NodeBaseInterface & node,
  const rclcpp::CallbackGroup::SharedPtr & group) -> Result<const Stage *>
{
  const auto g = group ? group : node.get_default_callback_group();
  const auto groups = detail::groups_of(node);
  const auto it = std::find(groups.begin(), groups.end(), g);
  if (it == groups.end()) {
    return Error{
      ErrorKind::InvalidArgument, std::string("capa: flux::declared: the group does not belong to "
                                              "node ") +
                                    node.get_fully_qualified_name()};
  }
  const auto stages = detail::resolve(spec, node, groups);
  if (!stages) {
    return stages.error();
  }
  return (*stages)[static_cast<std::size_t>(it - groups.begin())];
}

}  // namespace capa::flux
