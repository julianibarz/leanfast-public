#!/bin/bash
# Builds everything a Linux machine runs, optimised for that machine:
#   $LF_ROOT/bin/lfengine   the check engine as a program (tests)
#   $LF_ROOT/bin/leanfastd  the one-process server: Rust server with the Lean engine inside (host/)
#   $LF_ROOT/bin/leanfast   the thin client, a drop-in for `lean FILE` (rust/leanfast)
# Needs cargo (Rust 1.97.0) on PATH or in LF_CARGO, and the elan copy of Lean v4.33.1. The C parts are
# compiled with the Lean toolchain's own clang; no system compiler is used for them.
#   LF_ROOT       install root (default ~/lefttosolve/leanfast)
#   LF_JOBS       parallel compile jobs (default 4)
#   LF_NATIVE=0   build for any x86-64 processor instead of this one
#   LF_TARGET_DIR cargo's target directories go to $LF_TARGET_DIR/rust and $LF_TARGET_DIR/host
#                 (default: target/ in each workspace)
#   LF_RPATH      run path for libleanshared in bin/leanfastd (default: the toolchain's lib/lean)
#   LF_STATIC_LEAN=1  link Lean's archives into leanfastd instead of loading libleanshared.so
#                 (embed/build.rs); LF_LEANRT_ARCHIVE=FILE then replaces libleanrt.a (a patched runtime)
#                 and LF_LEANCPP_ARCHIVE=FILE libleancpp.a (embed/runtime/build-leancpp.sh; both are
#                 needed for LEANFAST_NATIVE_LIBS, docs/native-libs.md)
# The server is started with mac/leanfastd-run.sh (it is not specific to macOS) and
# linux/leanfast.linux.json.
set -euo pipefail
T=${LEAN_SYSROOT:-$HOME/.elan/toolchains/leanprover--lean4---v4.33.1}
R=${LF_ROOT:-$HOME/lefttosolve/leanfast}
SRC="$(cd "$(dirname "$0")/.." && pwd)"
J=${LF_JOBS:-4}
CARGO=${LF_CARGO:-cargo}
[ -x "$T/bin/lean" ] || { echo "no Lean toolchain at $T" >&2; exit 1; }
mkdir -p "$R/bin" "$R/build"
CF="-O3 -DNDEBUG"
if [ "${LF_NATIVE:-1}" != 0 ]; then
  echo 'int main(void){return 0;}' > "$R/build/probe.c"
  if "$T/bin/leanc" -O3 -march=native -c -o "$R/build/probe.o" "$R/build/probe.c" 2>/dev/null; then
    CF="$CF -march=native"; export LF_SHIM_CFLAGS="-march=native"
  fi
  rm -f "$R/build/probe.c" "$R/build/probe.o"
  export RUSTFLAGS="${RUSTFLAGS:--C target-cpu=native}"
fi
LEAN_SYSROOT="$T" LF_BUILD="$R/build" LF_CFLAGS="$CF" nice -n 10 bash "$SRC/lean/build.sh"
export LEAN_SYSROOT="$T" LF_ENGINE_OBJ_DIR="$R/build"
RT=${LF_TARGET_DIR:+$LF_TARGET_DIR/rust}; RT=${RT:-$SRC/rust/target}
HT=${LF_TARGET_DIR:+$LF_TARGET_DIR/host}; HT=${HT:-$SRC/host/target}
(cd "$SRC/rust" && CARGO_TARGET_DIR="$RT" nice -n 10 "$CARGO" build --release --locked -j "$J")
(cd "$SRC/host" && CARGO_TARGET_DIR="$HT" nice -n 10 "$CARGO" build --release --locked -j "$J")
# install under new names first, then rename: a running server keeps its old file
for f in "$R/build/lfengine" "$RT/release/leanfast" "$HT/release/leanfastd"; do
  n=$(basename "$f")
  cp "$f" "$R/bin/$n.new" && chmod 755 "$R/bin/$n.new" && mv -f "$R/bin/$n.new" "$R/bin/$n"
done
# `bv_decide` runs the `cadical` that sits next to the running executable
ln -sfn "$T/bin/cadical" "$R/bin/cadical"
ls -l "$R/bin/lfengine" "$R/bin/leanfastd" "$R/bin/leanfast"
echo "C flags: $CF; RUSTFLAGS: ${RUSTFLAGS:-}"
