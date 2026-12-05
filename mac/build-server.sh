#!/bin/bash
# Builds everything the Mac runs, optimised for this machine:
#   $LF_ROOT/bin/lfengine   the check engine as a program (tests, realcheck.py)
#   $LF_ROOT/bin/leanfastd  the one-process server: Rust server with the Lean engine inside (host/)
#   $LF_ROOT/bin/leanfast   the thin client, a drop-in for `lean FILE` (rust/leanfast)
#   $LF_ROOT/bin/liblfpurge.dylib   macOS: lets freed memory leave the server's footprint
# Needs cargo (Rust 1.97.0) on PATH or in LF_CARGO, and the elan copy of Lean v4.33.1.
#   LF_ROOT   install root (default ~/lefttosolve/leanfast)
#   LF_JOBS   parallel compile jobs (default 4)
set -euo pipefail
T=${LEAN_SYSROOT:-$HOME/.elan/toolchains/leanprover--lean4---v4.33.1}
R=${LF_ROOT:-$HOME/lefttosolve/leanfast}
SRC="$(cd "$(dirname "$0")/.." && pwd)"
J=${LF_JOBS:-4}
CARGO=${LF_CARGO:-cargo}
"$SRC/mac/build-mac.sh"
export LEAN_SYSROOT="$T" LF_ENGINE_OBJ_DIR="$R/build"
export RUSTFLAGS="${RUSTFLAGS:--C target-cpu=native}"
case "$(cat "$R/build/cflags")" in *-mcpu=native*) export LF_SHIM_CFLAGS="-mcpu=native";; esac
(cd "$SRC/rust" && nice -n 10 "$CARGO" build --release --locked -j "$J")
(cd "$SRC/host" && nice -n 10 "$CARGO" build --release --locked -j "$J")
# install under new names first, then rename: a running server keeps its old file
for f in "$SRC/rust/target/release/leanfast" "$SRC/host/target/release/leanfastd"; do
  n=$(basename "$f")
  cp "$f" "$R/bin/$n.new" && chmod 755 "$R/bin/$n.new" && mv -f "$R/bin/$n.new" "$R/bin/$n"
done
# macOS: the library that makes memory the allocator gives back leave the footprint; the supervisor
# (mac/leanfastd-run.sh) loads it into the server when it is there.
if [ "$(uname -s)" = Darwin ]; then
  clang -O2 -dynamiclib -undefined dynamic_lookup -o "$R/bin/liblfpurge.dylib.new" \
    "$SRC/embed/shim/lf_purge_macos.c" && mv -f "$R/bin/liblfpurge.dylib.new" "$R/bin/liblfpurge.dylib"
  ls -l "$R/bin/liblfpurge.dylib"
fi
ln -sfn "$T/bin/cadical" "$R/bin/cadical"
ls -l "$R/bin/lfengine" "$R/bin/leanfastd" "$R/bin/leanfast"
echo "RUSTFLAGS: $RUSTFLAGS"
