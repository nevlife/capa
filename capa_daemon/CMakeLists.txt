cmake_minimum_required(VERSION 3.16)
project(capa_daemon VERSION 0.0.0 LANGUAGES CXX)

# capad is a Rust crate built by cargo. capa's core stays the one parser and judge; the crate uses
# its Rust crate (capa_core/core) as a path dependency. CMake runs cargo and installs what it built.

find_package(ament_cmake REQUIRED)

# rustup's cargo, which reads rust-toolchain.toml. A distribution cargo ignores that file and is
# usually too old for the edition.
set(cargo_home $ENV{CARGO_HOME})
if(NOT cargo_home)
  set(cargo_home $ENV{HOME}/.cargo)
endif()
find_program(CARGO cargo PATHS ${cargo_home}/bin NO_DEFAULT_PATH)
find_program(CARGO cargo)
if(NOT CARGO)
  message(FATAL_ERROR "cargo not found: install rustup (docs/daemon.md)")
endif()

set(CARGO_DIR ${CMAKE_CURRENT_BINARY_DIR}/cargo)
set(CARGO_ENV CARGO_TARGET_DIR=${CARGO_DIR})

# Always runs; cargo decides what is out of date. The toolchain file is found from the working
# directory, not from --manifest-path. MAKEFLAGS and MFLAGS name make's jobserver pipes, which a custom
# target's command does not inherit, so cargo is left to size its own jobs.
add_custom_target(capad ALL
  COMMAND ${CMAKE_COMMAND} -E env --unset=MAKEFLAGS --unset=MFLAGS ${CARGO_ENV} ${CARGO} build --release --locked
  WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
  USES_TERMINAL
  COMMENT "cargo build capad")
install(PROGRAMS ${CARGO_DIR}/release/capad DESTINATION bin)
install(FILES systemd/capad.service DESTINATION share/${PROJECT_NAME}/systemd)

if(BUILD_TESTING)
  find_package(ament_cmake_test REQUIRED)
  file(MAKE_DIRECTORY ${CMAKE_CURRENT_BINARY_DIR}/run)
  ament_add_test(capad_cargo_test
    COMMAND ${CARGO} test --release --locked
    GENERATE_RESULT_FOR_RETURN_CODE_ZERO
    WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
    TIMEOUT 600
    ENV ${CARGO_ENV} CAPA_RUN_DIR=${CMAKE_CURRENT_BINARY_DIR}/run
      CAPA_DAEMON_DIR=${CMAKE_CURRENT_BINARY_DIR}/daemon_run)
endif()

ament_package()
