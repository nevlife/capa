#ifndef CAPA_FLUX_HPP
#define CAPA_FLUX_HPP

#include "capa/rt.hpp"
#include "capa/spec.hpp"

#include <flux/channel.hpp>
#include <rclcpp/node.hpp>

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <exception>
#include <functional>
#include <memory>
#include <stdexcept>
#include <string>
#include <type_traits>
#include <utility>
#include <vector>

// Each is the capa_core function of the same name, run by the child serving `group` before its
// first callback (`Executor`: flux::PartitionedExecutor); a refusal there stops spin() with an
// exception. A deadline stage's flux callbacks each run in a DeadlineScope by their oldest stamp.

namespace capa::flux
{

namespace detail
{

auto owned_group(
  rclcpp::Node & node, const rclcpp::CallbackGroup::SharedPtr & group,
  const char * caller) -> Result<rclcpp::CallbackGroup::SharedPtr>;

auto stage_group(
  rclcpp::Node & node, const rclcpp::CallbackGroup::SharedPtr & group,
  const Stage & stage) -> Result<rclcpp::CallbackGroup::SharedPtr>;

// Every callback group of `node` the file declares, with its stage (Spec::declared).
auto declared_groups(const Spec & spec, rclcpp::node_interfaces::NodeBaseInterface & node)
  -> Result<std::vector<std::pair<rclcpp::CallbackGroup::SharedPtr, const Stage *>>>;

// flux::CallbackHook, spelled out: a flux without it then fails at the static_assert below.
using CallbackHook = std::function<void(
  const ::flux::Frame *, std::size_t, std::size_t, const std::function<void()> &)>;

template <class Executor, class = void>
struct TakesCallbackHook : std::false_type
{
};
template <class Executor>
struct TakesCallbackHook<
  Executor,
  std::void_t<decltype(std::declval<Executor &>().on_callback(
    std::declval<const rclcpp::CallbackGroup::SharedPtr &>(), std::declval<CallbackHook>()))>>
: std::true_type
{
};

// Runs the callback in a StampScope by its frames' oldest stamp (a Join's latest inputs left out)
// on `clock`; the stage's first unstamped callback and first far stamp are logged on `logger`.
auto deadline_hook(rclcpp::Clock::SharedPtr clock, rclcpp::Logger logger, const Stage & stage)
  -> CallbackHook;

// flux refuses by throwing: a hook the group already has, or a call while spinning.
template <class F>
auto refused(F && f) -> Result<void>
{
  try {
    std::forward<F>(f)();
  } catch (const ::flux::Error & e) {
    const bool caller = e.status() == ::flux::Status::InvalidArgument;
    return Error{caller ? ErrorKind::InvalidArgument : ErrorKind::Failed, e.what()};
  } catch (const std::logic_error & e) {
    return Error{ErrorKind::InvalidArgument, e.what()};
  } catch (const std::exception & e) {
    return Error{ErrorKind::Failed, e.what()};
  }
  return {};
}

// Registers `hook` for `group`.
template <class Executor, class Hook>
auto on_start(Executor & ex, const rclcpp::CallbackGroup::SharedPtr & group, Hook && hook)
  -> Result<void>
{
  return refused([&] { ex.on_thread_start(group, std::forward<Hook>(hook)); });
}

// The group's start hook, and a deadline stage's callback hook. flux keeps a hook once given, so
// the stage applies only once both are in: a refused callback hook leaves the thread alone.
template <class Executor>
auto hook_stage(
  Executor & ex, const rclcpp::CallbackGroup::SharedPtr & group, const Stage & stage,
  rclcpp::Clock::SharedPtr clock, const rclcpp::Logger & logger) -> Result<void>
{
  static_assert(
    TakesCallbackHook<Executor>::value,
    "capa::flux needs an executor with on_callback(group, hook): build against a newer flux");
  auto both = std::make_shared<std::atomic<bool>>(false);
  auto started = on_start(ex, group, [stage, both] {
    if (*both) {
      capa::detail::unwrap(capa::apply_checked(stage));
    }
  });
  if (!started) {
    return started;
  }
  if (stage.deadline.count() > 0) {
    auto hooked =
      refused([&] { ex.on_callback(group, deadline_hook(std::move(clock), logger, stage)); });
    if (!hooked) {
      return Error{
        hooked.error().kind,
        hooked.error().what +
          "; capa did not bind the group, and its thread-start hook stays without effect"};
    }
  }
  *both = true;
  return {};
}

}  // namespace detail

// What `group` (nullptr: the default one) of `node` holds, flux subscriptions included. Topics of
// agnocast or flux message_filters subscribers: add them and call Spec::declared() yourself.
auto content(
  rclcpp::node_interfaces::NodeBaseInterface & node,
  const rclcpp::CallbackGroup::SharedPtr & group) -> GroupContent;

// The stage `spec` declares for `group` (nullptr: the default one) of `node`, or nullptr. For an
// executor that does not take hooks: call it on the group's thread and apply_checked() the result.
auto declared(
  const Spec & spec, rclcpp::node_interfaces::NodeBaseInterface & node,
  const rclcpp::CallbackGroup::SharedPtr & group) -> Result<const Stage *>;

template <class Executor>
auto apply_checked(
  Executor & ex, rclcpp::Node & node, const rclcpp::CallbackGroup::SharedPtr & group,
  const Options & opts, Strictness strict = Strictness::Soft,
  int control_priority = 0) -> Result<void>
{
  if (auto valid = opts.validate(); !valid) {
    return valid;
  }
  auto owned = detail::owned_group(node, group, "flux::apply_checked");
  if (!owned) {
    return owned.error();
  }
  return detail::on_start(ex, *owned, [opts, strict, control_priority] {
    capa::detail::unwrap(capa::apply_checked(opts, strict, control_priority));
  });
}

template <class Executor>
auto apply_checked(
  Executor & ex, rclcpp::Node & node, const rclcpp::CallbackGroup::SharedPtr & group,
  const Stage & stage) -> Result<void>
{
  auto owned = detail::stage_group(node, group, stage);
  if (!owned) {
    return owned.error();
  }
  return detail::hook_stage(ex, *owned, stage, node.get_clock(), node.get_logger());
}

// The stage is looked up here, so a typo is an error now rather than at spin().
template <class Executor>
auto bind(
  Executor & ex, rclcpp::Node & node, const rclcpp::CallbackGroup::SharedPtr & group,
  const std::string & label = "") -> Result<void>
{
  const auto spec = Spec::load();
  if (!spec) {
    return spec.error();
  }
  if (spec->empty()) {
    return {};
  }
  const auto stage = spec->stage(node.get_fully_qualified_name(), label);
  if (!stage) {
    return stage.error();
  }
  return apply_checked(ex, node, group, **stage);
}

// bind() for every group of `node` Spec::declared() resolves, once per node before spin(), for a
// container. Later groups are not seen; a label-only stage is left to bind(). Ages are read on
// `clock` (the node's under simulated time); null: the system clock.
template <class Executor>
auto bind_declared(
  Executor & ex, rclcpp::node_interfaces::NodeBaseInterface & node,
  rclcpp::Clock::SharedPtr clock = nullptr) -> Result<void>
{
  const auto spec = Spec::load();
  if (!spec) {
    return spec.error();
  }
  if (spec->empty()) {
    return {};
  }
  const auto groups = detail::declared_groups(*spec, node);
  if (!groups) {
    return groups.error();
  }
  if (!clock) {
    clock = std::make_shared<rclcpp::Clock>(RCL_SYSTEM_TIME);
  }
  const rclcpp::Logger logger = rclcpp::get_node_logger(node.get_rcl_node_handle());
  for (const auto & [group, stage] : *groups) {
    if (auto hooked = detail::hook_stage(ex, group, *stage, clock, logger); !hooked) {
      return hooked;
    }
  }
  return {};
}

// Flux callbacks of the stage's group, any thread, run at its own priority for want of a stamp.
auto unstamped(const Stage & stage) -> std::uint64_t;

// Flux callbacks of the stage's group, any thread, begun past their deadline (see deadline_left).
auto late(const Stage & stage) -> std::uint64_t;

}  // namespace capa::flux

#endif  // CAPA_FLUX_HPP
