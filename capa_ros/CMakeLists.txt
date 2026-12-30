cmake_minimum_required(VERSION 3.16)
project(capa_ros VERSION 0.0.0 LANGUAGES CXX)

# capa_ros applies capa declarations to ROS 2 callback group threads: those of a flux
# PartitionedExecutor, through its on_thread_start() hook.

if(NOT CMAKE_BUILD_TYPE AND NOT CMAKE_CONFIGURATION_TYPES)
  set(CMAKE_BUILD_TYPE RelWithDebInfo CACHE STRING "" FORCE)
endif()

if(NOT CMAKE_CXX_STANDARD)
  set(CMAKE_CXX_STANDARD 17)
endif()
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

find_package(ament_cmake REQUIRED)
find_package(capa_core REQUIRED)
find_package(flux_cpp REQUIRED)
find_package(rclcpp REQUIRED)

add_library(capa_ros src/flux.cpp)
target_include_directories(capa_ros PUBLIC
  $<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}/include>
  $<INSTALL_INTERFACE:include>)
target_link_libraries(capa_ros PUBLIC capa_core::capa_core flux_cpp::flux_cpp rclcpp::rclcpp)
target_compile_options(capa_ros PRIVATE -Wall -Wextra -Wpedantic -Werror)
set_target_properties(capa_ros PROPERTIES POSITION_INDEPENDENT_CODE ON)

install(DIRECTORY include/ DESTINATION include)
install(TARGETS capa_ros
  EXPORT export_capa_ros
  ARCHIVE DESTINATION lib
  LIBRARY DESTINATION lib
  RUNTIME DESTINATION bin
  INCLUDES DESTINATION include)
ament_export_targets(export_capa_ros HAS_LIBRARY_TARGET)
ament_export_include_directories(include)
ament_export_dependencies(capa_core flux_cpp rclcpp)

if(BUILD_TESTING)
  find_package(ament_cmake_gtest REQUIRED)
  find_package(std_msgs REQUIRED)
  file(MAKE_DIRECTORY ${CMAKE_CURRENT_BINARY_DIR}/run)
  find_package(flux_std_adapters REQUIRED)
  ament_add_gtest(test_capa_ros test/test_schedule.cpp test/test_chain.cpp
    test/test_deadline_hook.cpp
    ENV CAPA_RUN_DIR=${CMAKE_CURRENT_BINARY_DIR}/run)
  if(TARGET test_capa_ros)
    target_link_libraries(test_capa_ros capa_ros rclcpp::rclcpp ${std_msgs_TARGETS})
    target_include_directories(test_capa_ros PRIVATE ${flux_std_adapters_INCLUDE_DIRS})
  endif()

  # A process of its own: it opens the capa_edf device, which the other tests keep out.
  ament_add_gtest(test_capa_ros_edf test/test_deadline_edf.cpp
    ENV CAPA_RUN_DIR=${CMAKE_CURRENT_BINARY_DIR}/run)
  if(TARGET test_capa_ros_edf)
    target_link_libraries(test_capa_ros_edf capa_ros rclcpp::rclcpp ${std_msgs_TARGETS})
    target_include_directories(test_capa_ros_edf PRIVATE ${flux_std_adapters_INCLUDE_DIRS})
  endif()
endif()

ament_package()
