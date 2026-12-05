#!/bin/bash
# Task-manager stress for a patched runtime: builds stress/Stress.lean and stress/Pure.lean twice,
# against the toolchain's runtime and against ARCHIVE (split.py: the members that differ, or the
# whole/plain split of embed/build.rs for an archive with extra members), and checks
# that every run prints the same checksum (Stress.lean is deterministic whatever the interleaving).
#   run.sh ARCHIVE [THREADS=16] [ITERS=20000] [ROUNDS=3]
# Each round runs stock, patched, and patched with LEANFAST_TASK_FREE_LOCKED=1; the patched build
# then runs once more with LEANFAST_TASK_STATS=1. Needs LEAN_SYSROOT (Lean v4.33.1).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
T=${LEAN_SYSROOT:?set LEAN_SYSROOT}; A=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
TH=${2:-16}; N=${3:-20000}; ROUNDS=${4:-3}
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
mkdir -p "$W/split"
# the members that differ from stock, or (an archive that carries more, such as a Rust staticlib) the
# split that embed/build.rs makes
read -r -a OBJS <<< "$(python3 -I "$HERE/../split.py" "$T/bin/llvm-ar" "$A" "$T/lib/lean/libleanrt.a" "$W/split")"
echo "patched link: ${OBJS[*]##*/}"
for p in Stress Pure; do
  (cd "$HERE" && "$T/bin/lean" -c "$W/$p.c" "$p.lean")
  "$T/bin/leanc" -O3 -DNDEBUG -c "$W/$p.c" -o "$W/$p.o"
  "$T/bin/leanc" "$W/$p.o" -o "$W/$p-stock"
  "$T/bin/leanc" "$W/$p.o" "${OBJS[@]}" -o "$W/$p-patched"
done
sums=()
run() { # label binary args... ; env set by caller
  local s; s=$(date +%s.%N); local out; out=$("${@:2}" 2>&1)
  printf '%-16s %s %.2fs\n' "$1" "$(echo "$out" | tr '\n' ' ')" "$(echo "$(date +%s.%N) - $s" | bc)"
  sums+=("$(echo "$out" | grep -o 'checksum [0-9]*')")
}
for r in $(seq "$ROUNDS"); do
  LEAN_NUM_THREADS=$TH run stock "$W/Stress-stock" "$TH" "$N"
  LEAN_NUM_THREADS=$TH run patched "$W/Stress-patched" "$TH" "$N"
  LEANFAST_TASK_FREE_LOCKED=1 LEAN_NUM_THREADS=$TH run patched-locked "$W/Stress-patched" "$TH" "$N"
done
LEANFAST_TASK_STATS=1 LEAN_NUM_THREADS=$TH run patched-stats "$W/Stress-patched" "$TH" "$N"
[ "$(printf '%s\n' "${sums[@]}" | sort -u | wc -l)" = 1 ] || { echo "CHECKSUMS DIFFER" >&2; exit 1; }
sums=()
for r in $(seq "$ROUNDS"); do
  run pure-stock "$W/Pure-stock" 4 2000000
  run pure-patched "$W/Pure-patched" 4 2000000
  LEANFAST_TASK_FREE_LOCKED=1 run pure-locked "$W/Pure-patched" 4 2000000
done
[ "$(printf '%s\n' "${sums[@]}" | sort -u | wc -l)" = 1 ] || { echo "CHECKSUMS DIFFER" >&2; exit 1; }
echo "stress: all checksums equal"
