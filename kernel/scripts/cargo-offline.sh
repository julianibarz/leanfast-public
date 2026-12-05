#!/bin/sh
# Runs cargo for this crate with no network and a scrubbed environment, against the vendored
# crate sources of the nano-lean audit (kernel/AUDIT.md).
# Usage: cargo-offline.sh build --release | test --release | ...
set -eu
HERE=$(cd "$(dirname "$0")/.." && pwd)
VENDOR=${LF_KERNEL_VENDOR:-/home/claude/third_party/nano-lean-vendor}
TARGET=${LF_KERNEL_TARGET:-/home/claude/build/lf-kernel-target}
cd "$HERE"
exec unshare -n env -i HOME=/root PATH=/root/.cargo/bin:/usr/bin:/bin \
  RUSTUP_HOME=/root/.rustup CARGO_HOME=/root/.cargo RUSTUP_TOOLCHAIN=1.97.1-x86_64-unknown-linux-gnu \
  CARGO_TARGET_DIR="$TARGET" CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=2 \
  LF_KERNEL_TEST_LIB="${LF_KERNEL_TEST_LIB:-/home/claude/tc/lean-4.33.1-linux/lib/lean}" \
  RUST_TEST_THREADS="${RUST_TEST_THREADS:-1}" \
  nice -n 10 cargo --offline \
  --config 'source.crates-io.replace-with="vendored-sources"' \
  --config "source.vendored-sources.directory=\"$VENDOR\"" "$@"
