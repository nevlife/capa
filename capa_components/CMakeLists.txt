cmake_minimum_required(VERSION 3.16)
project(capa_components VERSION 0.0.0 LANGUAGES CXX)

if(NOT CMAKE_BUILD_TYPE AND NOT CMAKE_CONFIGURATION_TYPES)
  set(CMAKE_BUILD_TYPE RelWithDebInfo CACHE STRING "" FORCE)
endif()

if(NOT CMAKE_CXX_STANDARD)
  set(CMAKE_CXX_STANDARD 17)
endif()
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

find_package(ament_cmake REQUIRED)
find_package(capa_ros REQUIRED)
find_package(flux_components REQUIRED)

# The container's manager, shared by the executable and its test. Not installed.
add_library(capa_component_manager STATIC src/component_manager.cpp)
target_include_directories(capa_component_manager PUBLIC ${CMAKE_CURRENT_SOURCE_DIR}/src)
target_link_libraries(capa_component_manager PUBLIC
  capa_ros::capa_ros flux_components::flux_components)
target_compile_options(capa_component_manager PRIVATE -Wall -Wextra -Wpedantic -Werror)

add_executable(capa_component_container src/component_container.cpp)
target_link_libraries(capa_component_container capa_component_manager)
target_compile_options(capa_component_container PRIVATE -Wall -Wextra -Wpedantic -Werror)

install(TARGETS capa_component_container DESTINATION lib/${PROJECT_NAME})

if(BUILD_TESTING)
  find_package(ament_cmake_gtest REQUIRED)
  find_package(class_loader REQUIRED)
  find_package(composition_interfaces REQUIRED)
  find_package(flux_std_adapters REQUIRED)
  find_package(rclcpp_components REQUIRED)
  find_package(std_msgs REQUIRED)
  file(MAKE_DIRECTORY ${CMAKE_CURRENT_BINARY_DIR}/run)
  add_library(capa_components_test_nodes SHARED test/components.cpp)
  target_link_libraries(capa_components_test_nodes capa_core::capa_core
    flux_cpp::flux_cpp rclcpp::rclcpp rclcpp_components::component ${std_msgs_TARGETS})
  target_include_directories(capa_components_test_nodes PRIVATE
    ${flux_std_adapters_INCLUDE_DIRS})
  ament_add_gtest(test_component_container test/test_component_container.cpp TIMEOUT 120
    ENV CAPA_RUN_DIR=${CMAKE_CURRENT_BINARY_DIR}/run)
  if(TARGET test_component_container)
    target_link_libraries(test_component_container capa_component_manager
      class_loader::class_loader ${composition_interfaces_TARGETS} ${std_msgs_TARGETS})
    target_include_directories(test_component_container PRIVATE ${flux_std_adapters_INCLUDE_DIRS})
    target_compile_definitions(test_component_container PRIVATE
      CAPA_TEST_COMPONENTS="$<TARGET_FILE:capa_components_test_nodes>")
    add_dependencies(test_component_container capa_components_test_nodes)
  endif()
endif()

ament_package()
