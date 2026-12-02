#!/usr/bin/env bash
# Build the C library with AddressSanitizer (nightly Rust) and run the C smoke
# test, itself built with ASan and UBSan, against it. Linux only.
# Leak detection is off: SANE's own libraries leak at exit.
# Usage: asan.sh [NIGHTLY_TOOLCHAIN]   (default: nightly)
set -euo pipefail
nightly="${1:-nightly}"
root="$(cd "$(dirname "$0")/../../../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
host="$(rustc -vV | sed -n 's/host: //p')"
RUSTFLAGS="-Zsanitizer=address" CARGO_TARGET_DIR="$work/target" \
  cargo "+$nightly" build --locked -p pagescan-ffi --target "$host" --manifest-path "$root/Cargo.toml"
mkdir "$work/lib"
cp "$work/target/$host/debug/libpagescan.so" "$work/lib/libpagescan.so.0"
ln -s libpagescan.so.0 "$work/lib/libpagescan.so"
"${CC:-cc}" -std=c99 -Wall -Wextra -Werror -D_POSIX_C_SOURCE=200809L \
  -fsanitize=address,undefined -fno-omit-frame-pointer -g \
  -I "$root/crates/pagescan-ffi/include" "$root/crates/pagescan-ffi/tests/c/smoke.c" \
  -L "$work/lib" -lpagescan "-Wl,-rpath,$work/lib" -o "$work/smoke"
ASAN_OPTIONS=detect_leaks=0 UBSAN_OPTIONS=halt_on_error=1:print_stacktrace=1 "$work/smoke"
