#!/usr/bin/env bash
# capa's Rust tests under a sanitizer: nightly -Zsanitizer with std rebuilt the same way. The Rust
# core's (capa_core/core, capa_core/ffi), then capad's, which builds the core instrumented as its
# dependency. A C++ sanitizer build links the core's libcapa_ffi.so uninstrumented, so its locks
# and threads are checked here.
#   scripts/sanitize.sh address|thread [extra cargo test arguments, for both]
set -eu
cd "$(dirname "$0")/.."
kind=${1:?address or thread}
shift
# capa_core/CMakeLists.txt reads this line for the CAPA_FUZZER build: keep it a literal name.
toolchain=nightly-2026-10-05
host=$(rustc "+$toolchain" -vV | sed -n 's/^host: //p')
# Under each crate's directory unless absolute.
target=${SANITIZE_TARGET:-target}/$kind
# A record is trusted only in a directory nobody else can write to.
run=$(mktemp -d)
trap 'rm -rf "$run"' EXIT
install -d -m 755 "$run/bind" "$run/daemon"
export CAPA_RUN_DIR=$run/bind CAPA_DAEMON_DIR=$run/daemon
# The test harness unwinds; a profile that aborts would build std both ways.
export CARGO_PROFILE_DEV_PANIC=unwind
export RUSTFLAGS="-Zsanitizer=$kind"
export RUSTDOCFLAGS="$RUSTFLAGS"
export TSAN_OPTIONS="halt_on_error=1:second_deadlock_stack=1"
status=0
for crate in capa_core capa_daemon; do
  (cd "$crate" && cargo "+$toolchain" test -Zbuild-std --target "$host" --target-dir "$target" \
    --locked --no-fail-fast "$@") || status=1
done
exit $status
