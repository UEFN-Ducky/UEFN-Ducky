#!/bin/bash
# Linux launcher: test, then release-build for one target. CI and S23's bundler call this.
#   native_launcher/linux-build.sh [x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu]
# LINUX_BUILD_STEPS picks the steps (default "tests launcher"): a release runs each on its own runner.
# Needs: libgtk-3-dev (and for a cross arm64 build: gcc-aarch64-linux-gnu + libgtk-3-dev:arm64).
# Output: $CARGO_TARGET_DIR (default native_launcher/target)/<target>/release/Ducky-Launcher
set -euo pipefail
cd "$(dirname "$0")"
target="${1:-x86_64-unknown-linux-gnu}"
steps=" ${LINUX_BUILD_STEPS:-tests launcher} "
host="$(rustc -vV | sed -n 's/^host: //p')"
if [ "$target" != "$host" ]; then
  export PKG_CONFIG_ALLOW_CROSS=1
  export PKG_CONFIG_PATH="/usr/lib/${target%%-unknown-*}-linux-gnu/pkgconfig"
elif [[ "$steps" == *" tests "* ]]; then
  # Cargo.toml's [profile.dev] keeps line numbers only: with full debug info the backend's test
  # programs, built side by side, shut GitHub's 16 GB arm64 runner down in the middle of this step.
  cargo test --workspace --target "$target"
fi
[[ "$steps" == *" launcher "* ]] || exit 0
cargo build --release --target "$target" -p ducky-launcher
echo "built ${CARGO_TARGET_DIR:-target}/$target/release/Ducky-Launcher"
