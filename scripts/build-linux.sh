#!/usr/bin/env bash
# Builds the static single-file binaries for Linux x64 and arm64 (musl) into
# dist/linux-amd64 and dist/linux-arm64.
# Usage: scripts/build-linux.sh [target ...]
#   FLOWAY_WEB_DIST_BUILD_DIR  dashboard bundle to embed (default: web/dist, made by scripts/build-web.mjs)
#   CARGO_TARGET_DIR           cargo output directory
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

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
