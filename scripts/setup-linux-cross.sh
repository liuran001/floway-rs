#!/usr/bin/env bash
# One-time setup of the musl cross toolchain on a Linux (or WSL) build host:
# zig as the C toolchain and linker, cargo-zigbuild to drive it. Installs into
# the user's home only.
set -euo pipefail
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

if [ ! -x "$HOME/.local/share/floway-zig/bin/pip" ]; then
  python3 -m venv "$HOME/.local/share/floway-zig"
fi
"$HOME/.local/share/floway-zig/bin/pip" install --quiet ziglang libclang cmake
if ! command -v zig >/dev/null; then
  mkdir -p "$HOME/.local/bin"
  zig_bin=$(find "$HOME/.local/share/floway-zig" -path '*ziglang/zig' -type f | head -n1)
  ln -sf "$zig_bin" "$HOME/.local/bin/zig"
fi
command -v cargo-zigbuild >/dev/null || cargo install --locked cargo-zigbuild
zig version
cargo-zigbuild --version
