#!/bin/bash
# Builds one native experiment: build.sh OUT MODULE.lean... (modules in dependency order, last one has `main`).
# Same compiler and link line as lean/build.sh; objects and .olean files go to exp/import/build.
set -euo pipefail
T=${LEAN_SYSROOT:-/home/claude/tc/lean-4.33.1-linux}
HERE="$(cd "$(dirname "$0")" && pwd)"
B="$HERE/build"
OUT=$1; shift
mkdir -p "$B"
export LEAN_PATH="$B"
OBJS=""
for src in "$@"; do
  src=$(realpath "$src")
  m=$(basename "$src" .lean)
  d="$B"; root="$(dirname "$src")"
  # modules under lean/Leanfast keep their namespace directory
  case "$src" in */Leanfast/*) d="$B/Leanfast"; root="$(dirname "$root")"; mkdir -p "$d";; esac
  if [ ! -f "$d/$m.o" ] || [ "$src" -nt "$d/$m.o" ]; then
    nice "$T/bin/lean" --root="$root" -c "$d/$m.c" -o "$d/$m.olean" "$src"
    nice "$T/bin/leanc" -O3 -DNDEBUG -c -o "$d/$m.o" "$d/$m.c"
  fi
  OBJS="$OBJS $d/$m.o"
done
"$T/bin/clang" -o "$B/$OUT" $OBJS --sysroot "$T" -L "$T/lib" -L "$T/lib/glibc" -L "$T/lib/lean" \
  -lInit_shared -lleanshared_2 -lleanshared_1 -lleanshared -lc -lc_nonshared -Wl,--as-needed -l:ld.so \
  -Wl,--no-as-needed -lpthread_nonshared -Wl,-Bdynamic -lm -ldl -pthread -fuse-ld=lld \
  -Wl,-rpath,"$T/lib/lean" -rdynamic
echo "built $B/$OUT"
