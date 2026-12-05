#!/bin/bash
# Builds and runs the runtime unit tests in this directory against ARCHIVE (linked as ../split.py says,
# ahead of the toolchain's runtime).   run.sh ARCHIVE      Needs LEAN_SYSROOT (Lean v4.33.1).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
T=${LEAN_SYSROOT:?set LEAN_SYSROOT}; A=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
mkdir -p "$W/split"
read -r -a OBJS <<< "$(python3 -I "$HERE/../split.py" "$T/bin/llvm-ar" "$A" "$T/lib/lean/libleanrt.a" "$W/split")"
nm "$A" 2>/dev/null > "$W/syms" || true
rc=0
for t in mark_local:lean_mark_persistent_local alloc_park:lean_alloc_slow_path stop_window:lean_stop_unsafe_here; do
  n=${t%%:*}; sym=${t#*:}
  if ! grep -q " T $sym$" "$W/syms"; then echo "== $n: skipped ($sym not in the archive)"; continue; fi
  echo "== $n"
  "$T/bin/leanc" -O2 -c "$HERE/$n.c" -o "$W/$n.o"
  "$T/bin/leanc" "$W/$n.o" "${OBJS[@]}" -o "$W/$n"
  timeout 300 "$W/$n" || rc=1
done
exit $rc
