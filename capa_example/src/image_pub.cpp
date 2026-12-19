#include "flux/publisher.hpp"

#include <rclcpp/rclcpp.hpp>

#include "sensor_msgs/flux/image.hpp"

#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <memory>

// The upstream of the example chain: a camera stand-in on `image`, 30 frames a second. The chain
// file declares it external: capa sets nothing on it and only checks it.
class ImagePub : public rclcpp::Node
{
public:
  ImagePub()
  : Node("capa_image_pub"),
    pub_(flux::create_publisher(*this, "image", flux::PublisherOptions(), Image::kFingerprint))
  {
    timer_ = create_wall_timer(std::chrono::milliseconds(33), [this]() { publish(); });
  }

private:
  using Image = sensor_msgs::flux_msg::Image;

  static constexpr std::uint32_t kHeight = 48;
  static constexpr std::uint32_t kWidth = 64;

  void publish()
  {
    Image::Builder b = Image::build__(*pub_);
    if (!b) {
      return;  // no free slot: this frame is dropped, the next one is not
    }
    const builtin_interfaces::msg::Time stamp = now();
    b.set__header__stamp(stamp.sec, stamp.nanosec);
    b.set__header__frame_id("camera");
    b.set__height(kHeight);
    b.set__width(kWidth);
    b.set__encoding("mono8");
    b.set__step(kWidth);
    flux::wire::Span<std::uint8_t> data = b.alloc__data(std::size_t{kHeight} * kWidth);
    std::fill(data.begin(), data.end(), static_cast<std::uint8_t>(sent_));
    if (flux::faulted(b.commit__())) {
      RCLCPP_ERROR(get_logger(), "image not published");
      return;
    }
    ++sent_;
  }

  std::shared_ptr<flux::Publisher> pub_;
  rclcpp::TimerBase::SharedPtr timer_;
  std::uint64_t sent_ = 0;
};

auto main(int argc, char ** argv) -> int
{
  rclcpp::init(argc, argv);
  int rc = 0;
  try {
    rclcpp::spin(std::make_shared<ImagePub>());
  } catch (const std::exception & e) {
    std::fprintf(stderr, "image_pub: %s\n", e.what());
    rc = 1;
  }
  rclcpp::shutdown();
  return rc;
}
