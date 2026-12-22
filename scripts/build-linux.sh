#!/usr/bin/env bash
# Builds the static single-file binaries for Linux x64 and arm64 (musl).
# Usage: scripts/build-linux.sh [target ...]
#   FLOWAY_WEB_DIST_BUILD_DIR  dashboard bundle to embed (default: web/dist, made by scripts/build-web.mjs)
#   CARGO_TARGET_DIR           cargo output directory
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

targets=("$@")
[ ${#targets[@]} -gt 0 ] || targets=(x86_64-unknown-linux-musl aarch64-unknown-linux-musl)

for target in "${targets[@]}"; do
  cargo zigbuild --release --locked -p floway --target "$target"
  bin="${CARGO_TARGET_DIR:-target}/$target/release/floway"
  file "$bin"
  ls -l "$bin"
done
