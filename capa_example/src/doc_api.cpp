#include "capa/flux.hpp"
#include "capa/spec.hpp"
#include "flux/partitioned_executor.hpp"

#include <rclcpp/rclcpp.hpp>

#include <sensor_msgs/msg/image.hpp>

#include <chrono>
#include <cstdio>
#include <functional>
#include <optional>
#include <string>
#include <thread>

// Compiled, never run. The C++ fences of README.md and docs/api.md are the [doc:] regions below,
// and scripts/check_doc_examples.py keeps the two the same.

void doc_readme(
  flux::PartitionedExecutor & ex, const rclcpp::Node::SharedPtr & node,
  const rclcpp::CallbackGroup::SharedPtr & group, const std::function<void()> & fn)
{
  // [doc:readme]
  capa::Result<capa::Report> bound = capa::bind("/control_node", "loop");      // this thread
  capa::Result<std::thread> t = capa::spawn("/perception_node", "infer", fn);  // set before fn
  capa::Result<void> hooked = capa::flux::bind(ex, *node, group, "grab");      // a flux group
  // [doc:/readme]
  if (t) {
    t->join();
  }
  (void)bound;
  (void)hooked;
}

void doc_apply(const capa::Spec & spec)
{
  // [doc:apply]
  capa::Options o;
  o.policy = capa::Policy::Fifo;       // Inherit / Other / Fifo / RoundRobin
  o.priority = 70;                     // 1..99 for Fifo/RoundRobin, else 0
  o.cpus = {3};                        // empty leaves affinity alone
  o.children = capa::Children::Reset;  // Reset / Inherit

  // Every call returns a capa::Result: check it, then read the value with * or ->.
  capa::Result<capa::Report> rep =
    capa::apply_checked(o, capa::Strictness::Hard, /*control_priority=*/80);
  if (!rep) {
    std::fprintf(stderr, "%s\n", rep.error().what.c_str());
    return;
  }
  capa::Result<const capa::Stage *> stage = spec.stage("/perception_node", "infer");
  if (stage) {
    rep = capa::apply_checked(**stage);  // a stage from a Spec
  }
  rep = capa::bind("/perception_node", "infer");  // the stage from CAPA_SPEC
  // [doc:/apply]
}

void doc_deadline_left(const std::function<void(const flux::Frame &)> & process)
{
  // [doc:deadline_left]
  auto on_frame = [&](const flux::Frame & frame) {
    const std::optional<std::chrono::nanoseconds> left = capa::deadline_left();
    if (left && *left < std::chrono::nanoseconds(0)) {
      return;  // the hook's scope began past the deadline
    }
    process(frame);
  };
  // [doc:/deadline_left]
  (void)on_frame;
}

class Detector : public rclcpp::Node
{
  using rclcpp::Node::Node;

  // [doc:deadline]
  void on_image(const sensor_msgs::msg::Image & image)
  {
    const rclcpp::Duration age =
      now() - rclcpp::Time(image.header.stamp, get_clock()->get_clock_type());
    const capa::DeadlineScope scope(age.to_chrono<std::chrono::nanoseconds>());
    if (scope.left() && *scope.left() < std::chrono::nanoseconds(0)) {
      return;  // already past its deadline
    }
    detect(image);
  }
  // [doc:/deadline]

  static void detect(const sensor_msgs::msg::Image & image);

public:
  void start()
  {
    sub_ = create_subscription<sensor_msgs::msg::Image>(
      "image", 1, [this](const sensor_msgs::msg::Image & image) { on_image(image); });
  }

private:
  rclcpp::Subscription<sensor_msgs::msg::Image>::SharedPtr sub_;
};

void Detector::detect(const sensor_msgs::msg::Image & image)
{
  (void)image;
}

void doc_check(const capa::Spec & spec, const capa::Stage & stage, const capa::Options & o)
{
  // [doc:check]
  capa::Result<capa::Report> host = capa::preflight(o, /*control_priority=*/80);  // judges only
  capa::ThreadState self = capa::current();                    // this thread, from the kernel
  int tid = capa::this_tid();                                  // the kernel's id for it
  capa::Result<capa::ThreadState> other = capa::observe(tid);  // any thread, any process
  capa::Report drift = capa::verify(stage, tid);               // a thread against its stage
  capa::Report stray = capa::verify_process(spec);             // RT threads nothing explains
  capa::Report whole = capa::preflight(spec);                  // the whole file on this host
  capa::Report spent = capa::verify(stage, tid, std::chrono::seconds(1));  // and its counters
  // [doc:/check]
  (void)host;
  (void)self;
  (void)other;
  (void)drift;
  (void)stray;
  (void)whole;
  (void)spent;
}

void doc_flux(
  flux::PartitionedExecutor & ex, const rclcpp::Node::SharedPtr & node,
  const rclcpp::CallbackGroup::SharedPtr & grab_group,
  const rclcpp::CallbackGroup::SharedPtr & infer_group,
  const rclcpp::CallbackGroup::SharedPtr & loop_group, const capa::Options & opts,
  const capa::Spec & spec, const std::string & name)
{
  // [doc:flux]
  capa::Result<void> done = capa::flux::bind(ex, *node, grab_group, "grab");  // from CAPA_SPEC
  if (!done) {
    std::fprintf(stderr, "%s\n", done.error().what.c_str());
    return;
  }
  done = capa::flux::apply_checked(ex, *node, infer_group, opts, capa::Strictness::Hard);  // values
  capa::Result<const capa::Stage *> stage = spec.stage(name, "loop");
  if (stage) {
    done = capa::flux::apply_checked(ex, *node, loop_group, **stage);  // a Spec's stage
  }
  // [doc:/flux]
}

void doc_container(
  flux::PartitionedExecutor & ex,
  const rclcpp::node_interfaces::NodeBaseInterface::SharedPtr & node,
  const rclcpp::CallbackGroup::SharedPtr & group, const capa::Spec & spec)
{
  // [doc:container]
  capa::Result<void> done = capa::flux::bind_declared(ex, *node);  // every declared group
  // An executor that takes no hooks:
  capa::Result<const capa::Stage *> st = capa::flux::declared(spec, *node, group);
  if (st && *st != nullptr) {
    capa::Result<capa::Report> rep = capa::apply_checked(**st);  // on the group's thread
  }
  // [doc:/container]
}
