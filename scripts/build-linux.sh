#!/usr/bin/env bash
# Builds the static single-file binaries for Linux x64 and arm64 (musl) into
# dist/linux-amd64 and dist/linux-arm64.
# Usage: scripts/build-linux.sh [target ...]
#   FLOWAY_WEB_DIST_BUILD_DIR  dashboard bundle to embed (default: web/dist, made by scripts/build-web.mjs)
#   CARGO_TARGET_DIR           cargo output directory
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

# boring-sys uses CMake and bindgen. The cross setup installs both in the same
# private Python environment as zig, so a release build needs no system LLVM.
cross_python="$HOME/.local/share/floway-zig"
if [ -z "${CMAKE:-}" ] && [ -x "$cross_python/bin/cmake" ]; then
  export CMAKE="$cross_python/bin/cmake"
fi
if [ -z "${LIBCLANG_PATH:-}" ]; then
  for candidate in "$cross_python"/lib/python*/site-packages/clang/native; do
    if [ -d "$candidate" ]; then
      export LIBCLANG_PATH="$candidate"
      break
    fi
  done
fi

# Panic messages name source files; leave out where this machine keeps them.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}/registry/src= --remap-path-prefix=$PWD="

targets=("$@")
[ ${#targets[@]} -gt 0 ] || targets=(x86_64-unknown-linux-musl aarch64-unknown-linux-musl)

for target in "${targets[@]}"; do
  cargo zigbuild --release --locked -p floway --target "$target"
  bin="${CARGO_TARGET_DIR:-target}/$target/release/floway"
  case "$target" in
    x86_64-*) out=dist/linux-amd64 ;;
    aarch64-*) out=dist/linux-arm64 ;;
    *) out="dist/$target" ;;
  esac
  mkdir -p "$out"
  cp "$bin" "$out/floway"
  file "$out/floway"
  ls -l "$out/floway"
done
