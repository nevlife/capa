cmake_minimum_required(VERSION 3.16)
project(capa_core VERSION 0.0.0 LANGUAGES CXX)

# capa_core is the ROS-free core: thread scheduling and the chain declaration file. The logic is the
# Rust crate core/, reached through the C ABI of ffi/ (libcapa_ffi.so, ffi/include/capa_ffi.h); the
# C++17 library here wraps it.
#   - standalone:  cmake -S . -B build   (needs rustup; exports
#                  find_package(capa_core))
#   - colcon:      built as an ament_cmake package inside a ROS 2 workspace

if(NOT CMAKE_BUILD_TYPE AND NOT CMAKE_CONFIGURATION_TYPES)
  set(CMAKE_BUILD_TYPE RelWithDebInfo CACHE STRING "" FORCE)
endif()

if(NOT CMAKE_CXX_STANDARD)
  set(CMAKE_CXX_STANDARD 17)
endif()
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

find_package(ament_cmake QUIET)
find_package(Threads REQUIRED)
include(GNUInstallDirs)

# thread / address / undefined. TSan is the one that matters here: the stage claims are a mutex
# and a thread_local that every applying thread touches.
set(CAPA_SANITIZER "" CACHE STRING "Build with -fsanitize=<value> (thread, address, undefined)")
if(CAPA_SANITIZER)
  add_compile_options(-fsanitize=${CAPA_SANITIZER} -fno-omit-frame-pointer -g)
  add_link_options(-fsanitize=${CAPA_SANITIZER})
endif()

# CAPA_FUZZER=ON instruments the C++ wrapper and the Rust core (below), so the fuzzer is guided by
# the parser's edges and not only the harness's. Clang only: cmake -DCAPA_FUZZER=ON
# -DCMAKE_CXX_COMPILER=clang++
set(CAPA_FUZZER OFF CACHE BOOL "Build the fuzz harness with libFuzzer (clang only)")

# src/capa_edf.h is a copy of the capa_edf kernel module's ABI header. Given the module's copy, a
# test checks that the two are the same.
set(CAPA_EDF_HEADER "" CACHE FILEPATH "The capa_edf module's capa_edf.h, to compare with ours")
if(CAPA_FUZZER)
  add_compile_options(-fsanitize=fuzzer-no-link,address,undefined -fno-omit-frame-pointer -g)
  add_link_options(-fsanitize=address,undefined)
endif()

# rustup's cargo, which reads rust-toolchain.toml. Always runs; cargo decides what is out of date.
# MAKEFLAGS and MFLAGS name make's jobserver pipes, which a custom target's command does not inherit.
set(cargo_home $ENV{CARGO_HOME})
if(NOT cargo_home)
  set(cargo_home $ENV{HOME}/.cargo)
endif()
find_program(CARGO cargo PATHS ${cargo_home}/bin NO_DEFAULT_PATH)
if(NOT CARGO)
  message(FATAL_ERROR "rustup's cargo not found under ${cargo_home}/bin: install rustup")
endif()
set(CARGO_DIR ${CMAKE_CURRENT_BINARY_DIR}/cargo)
set(CAPA_FFI_LIB ${CARGO_DIR}/release/libcapa_ffi.so)
set(cargo_build ${CARGO} build --release --locked -p capa_ffi)
set(cargo_env)
if(CAPA_FUZZER)
  # The parser is Rust, so the core gets libFuzzer's edge and compare coverage and ASan too.
  # -Zsanitizer needs nightly and std rebuilt alike (scripts/sanitize.sh's toolchain); --target
  # keeps the flags off build scripts. The runtimes come from clang's link of the executable.
  # The script's toolchain= line names the nightly for both; editing the script reconfigures.
  set(sanitize_sh ${CMAKE_CURRENT_SOURCE_DIR}/../scripts/sanitize.sh)
  file(STRINGS ${sanitize_sh} rust_nightly REGEX "^toolchain=" LIMIT_COUNT 1)
  string(REGEX REPLACE "^toolchain=" "" rust_nightly "${rust_nightly}")
  if(NOT rust_nightly)
    message(FATAL_ERROR "no toolchain= line in ${sanitize_sh}")
  endif()
  set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS ${sanitize_sh})
  execute_process(COMMAND ${cargo_home}/bin/rustc +${rust_nightly} --print host-tuple
    OUTPUT_VARIABLE rust_host OUTPUT_STRIP_TRAILING_WHITESPACE RESULT_VARIABLE rust_status)
  if(NOT rust_status EQUAL 0)
    message(FATAL_ERROR "CAPA_FUZZER needs the ${rust_nightly} toolchain with rust-src")
  endif()
  set(CAPA_FFI_LIB ${CARGO_DIR}/${rust_host}/release/libcapa_ffi.so)
  set(cargo_build ${CARGO} +${rust_nightly} build --release --locked -p capa_ffi
    -Zbuild-std=std,panic_abort --target ${rust_host})
  string(JOIN " " rustflags -Zsanitizer=address -Cpasses=sancov-module
    -Cllvm-args=-sanitizer-coverage-level=4 -Cllvm-args=-sanitizer-coverage-inline-8bit-counters
    -Cllvm-args=-sanitizer-coverage-pc-table -Cllvm-args=-sanitizer-coverage-trace-compares
    -Cdebug-assertions -Coverflow-checks -Cforce-frame-pointers=yes)
  # Line tables through the profile: with the release profile's debug = 0, cargo passes
  # -Cstrip=debuginfo, which drops a -Cdebuginfo given in RUSTFLAGS.
  set(cargo_env "RUSTFLAGS=${rustflags}" CARGO_PROFILE_RELEASE_DEBUG=limited)
endif()
add_custom_target(capa_ffi_cargo ALL
  COMMAND ${CMAKE_COMMAND} -E env --unset=MAKEFLAGS --unset=MFLAGS
    CARGO_TARGET_DIR=${CARGO_DIR} PATH=${cargo_home}/bin:$ENV{PATH} ${cargo_env}
    ${cargo_build}
  WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
  BYPRODUCTS ${CAPA_FFI_LIB}
  USES_TERMINAL
  VERBATIM
  COMMENT "cargo build capa_ffi")
# ffi/build.rs gives the library this soname, so a consumer's DT_NEEDED is the name and not the
# build path.
add_library(capa_ffi_build SHARED IMPORTED)
set_target_properties(capa_ffi_build PROPERTIES
  IMPORTED_LOCATION ${CAPA_FFI_LIB}
  IMPORTED_SONAME libcapa_ffi.so
  INTERFACE_INCLUDE_DIRECTORIES ${CMAKE_CURRENT_SOURCE_DIR}/ffi/include)
install(FILES ${CAPA_FFI_LIB} DESTINATION ${CMAKE_INSTALL_LIBDIR})
install(FILES ffi/include/capa_ffi.h DESTINATION ${CMAKE_INSTALL_INCLUDEDIR})

add_library(capa_core
  src/rt.cpp
  src/spec.cpp)
# One copy of the core per process, however many libraries link this archive: the stage claims, the
# records and the deadline counts are per process. capa_core::ffi is cmake/capa_core-extras.cmake's.
target_link_libraries(capa_core PUBLIC
  $<BUILD_INTERFACE:capa_ffi_build> $<INSTALL_INTERFACE:capa_core::ffi>)
add_dependencies(capa_core capa_ffi_cargo)
add_library(capa::core ALIAS capa_core)
# PIC so this static lib can be linked into shared objects (capa_py's nanobind module).
set_target_properties(capa_core PROPERTIES POSITION_INDEPENDENT_CODE ON)
target_compile_features(capa_core PUBLIC cxx_std_17)
target_include_directories(capa_core
  PUBLIC
    $<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}/include>
    $<INSTALL_INTERFACE:${CMAKE_INSTALL_INCLUDEDIR}>)
target_compile_options(capa_core PRIVATE -Wall -Wextra -Wpedantic -Werror)

install(DIRECTORY include/ DESTINATION ${CMAKE_INSTALL_INCLUDEDIR})

set(capa_core_test_srcs
  test/test_hosts.cpp
  test/test_record.cpp
  test/test_rt.cpp
  test/test_signals.cpp
  test/test_spec.cpp)
# Tests write their records here rather than into the host's /dev/shm.
set(CAPA_TEST_RUN_DIR ${CMAKE_CURRENT_BINARY_DIR}/run)
file(MAKE_DIRECTORY ${CAPA_TEST_RUN_DIR})
# Not made here: the daemon's record directory must be writable by its owner alone, and the
# writer creates it that way whatever the umask.
set(CAPA_TEST_DAEMON_DIR ${CMAKE_CURRENT_BINARY_DIR}/daemon_run)

# Without libFuzzer the harness links a replay main() that runs a corpus bent from valid files,
# so ctest keeps it compiled and exercised between fuzzing sessions.
if(CAPA_FUZZER)
  add_executable(fuzz_spec test/fuzz/fuzz_spec.cpp)
  # RPATH, not RUNPATH: an installed, uninstrumented libcapa_ffi.so on LD_LIBRARY_PATH must not
  # be loaded in place of this build's.
  target_link_options(fuzz_spec PRIVATE -fsanitize=fuzzer -Wl,--disable-new-dtags)
else()
  add_executable(fuzz_spec test/fuzz/fuzz_spec.cpp test/fuzz/fuzz_spec_replay_main.cpp)
endif()
target_link_libraries(fuzz_spec PRIVATE capa_core)

if(ament_cmake_FOUND)
  install(TARGETS capa_core
    EXPORT export_capa_core
    ARCHIVE DESTINATION lib
    LIBRARY DESTINATION lib
    RUNTIME DESTINATION bin
    INCLUDES DESTINATION include)
  ament_export_targets(export_capa_core HAS_LIBRARY_TARGET)
  ament_export_include_directories(include)

  if(BUILD_TESTING)
    find_package(ament_cmake_gtest REQUIRED)
    ament_add_gtest(test_capa_core ${capa_core_test_srcs}
      ENV CAPA_RUN_DIR=${CAPA_TEST_RUN_DIR} CAPA_DAEMON_DIR=${CAPA_TEST_DAEMON_DIR})
    # A process of its own: it opens the capa_edf device, which the other tests keep out.
    ament_add_gtest(test_capa_core_edf test/test_edf.cpp
      ENV CAPA_RUN_DIR=${CAPA_TEST_RUN_DIR} CAPA_DAEMON_DIR=${CAPA_TEST_DAEMON_DIR})
    if(TARGET test_capa_core_edf)
      target_link_libraries(test_capa_core_edf capa_core Threads::Threads)
    endif()
    if(TARGET test_capa_core)
      target_link_libraries(test_capa_core capa_core Threads::Threads)
      target_compile_definitions(test_capa_core PRIVATE
        CAPA_DOCS_DIR="${CMAKE_CURRENT_SOURCE_DIR}/../docs"
        CAPA_HOSTS_DIR="${CMAKE_CURRENT_SOURCE_DIR}/test/hosts")
    endif()
    if(NOT CAPA_FUZZER)
      add_test(NAME fuzz_spec_corpus COMMAND fuzz_spec)
    endif()
    if(CAPA_EDF_HEADER)
      add_test(NAME capa_edf_header COMMAND ${CMAKE_COMMAND} -E compare_files
        ${CAPA_EDF_HEADER} ${CMAKE_CURRENT_SOURCE_DIR}/src/capa_edf.h)
    endif()
    # The Rust tests, the header's check included, in the release profile cargo already built.
    find_package(ament_cmake_test REQUIRED)
    ament_add_test(capa_core_cargo_test
      COMMAND ${CMAKE_COMMAND} -E env --unset=MAKEFLAGS --unset=MFLAGS
        CARGO_TARGET_DIR=${CARGO_DIR} PATH=${cargo_home}/bin:$ENV{PATH}
        ${CARGO} test --release --locked
      GENERATE_RESULT_FOR_RETURN_CODE_ZERO
      WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
      TIMEOUT 600
      ENV CAPA_RUN_DIR=${CAPA_TEST_RUN_DIR} CAPA_DAEMON_DIR=${CAPA_TEST_DAEMON_DIR})
  endif()

  ament_package(CONFIG_EXTRAS cmake/capa_core-extras.cmake)
else()
  include(CMakePackageConfigHelpers)
  install(TARGETS capa_core
    EXPORT capa_coreTargets
    ARCHIVE DESTINATION ${CMAKE_INSTALL_LIBDIR}
    LIBRARY DESTINATION ${CMAKE_INSTALL_LIBDIR}
    RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR}
    INCLUDES DESTINATION ${CMAKE_INSTALL_INCLUDEDIR})
  install(EXPORT capa_coreTargets
    FILE capa_coreTargets.cmake
    NAMESPACE capa::
    DESTINATION ${CMAKE_INSTALL_LIBDIR}/cmake/capa_core)
  configure_package_config_file(
    ${CMAKE_CURRENT_SOURCE_DIR}/cmake/capa_coreConfig.cmake.in
    ${CMAKE_CURRENT_BINARY_DIR}/capa_coreConfig.cmake
    INSTALL_DESTINATION ${CMAKE_INSTALL_LIBDIR}/cmake/capa_core)
  write_basic_package_version_file(
    ${CMAKE_CURRENT_BINARY_DIR}/capa_coreConfigVersion.cmake
    COMPATIBILITY SameMajorVersion)
  install(FILES
    cmake/capa_core-extras.cmake
    ${CMAKE_CURRENT_BINARY_DIR}/capa_coreConfig.cmake
    ${CMAKE_CURRENT_BINARY_DIR}/capa_coreConfigVersion.cmake
    DESTINATION ${CMAKE_INSTALL_LIBDIR}/cmake/capa_core)

  include(CTest)
  if(BUILD_TESTING)
    find_package(GTest REQUIRED)
    add_executable(test_capa_core ${capa_core_test_srcs})
    target_link_libraries(test_capa_core PRIVATE capa_core GTest::gtest GTest::gtest_main Threads::Threads)
    target_compile_definitions(test_capa_core PRIVATE
      CAPA_DOCS_DIR="${CMAKE_CURRENT_SOURCE_DIR}/../docs"
      CAPA_HOSTS_DIR="${CMAKE_CURRENT_SOURCE_DIR}/test/hosts")
    add_test(NAME test_capa_core COMMAND test_capa_core)
    set_tests_properties(test_capa_core PROPERTIES ENVIRONMENT
      "CAPA_RUN_DIR=${CAPA_TEST_RUN_DIR};CAPA_DAEMON_DIR=${CAPA_TEST_DAEMON_DIR}")
    add_executable(test_capa_core_edf test/test_edf.cpp)
    target_link_libraries(test_capa_core_edf PRIVATE capa_core GTest::gtest GTest::gtest_main
      Threads::Threads)
    add_test(NAME test_capa_core_edf COMMAND test_capa_core_edf)
    set_tests_properties(test_capa_core_edf PROPERTIES ENVIRONMENT
      "CAPA_RUN_DIR=${CAPA_TEST_RUN_DIR};CAPA_DAEMON_DIR=${CAPA_TEST_DAEMON_DIR}")
    if(NOT CAPA_FUZZER)
      add_test(NAME fuzz_spec_corpus COMMAND fuzz_spec)
    endif()
    if(CAPA_EDF_HEADER)
      add_test(NAME capa_edf_header COMMAND ${CMAKE_COMMAND} -E compare_files
        ${CAPA_EDF_HEADER} ${CMAKE_CURRENT_SOURCE_DIR}/src/capa_edf.h)
    endif()
  endif()
endif()
