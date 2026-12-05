#!/bin/bash
# Builds libleancpp.a with the IR interpreter patched for native library code
# (lean-819816b-interp-native-lib.patch; see docs/native-libs.md): `LF_STATIC_LEAN=1
# LF_LEANCPP_ARCHIVE=$1/libleancpp.a` links it (embed/build.rs). Linux x86-64, Lean v4.33.1 only.
#
#   LEAN_SYSROOT  the Lean v4.33.1 toolchain
#   LEAN4_SRC     a lean4 git checkout that contains commit 819816b
#   LF_RT_CACHE   the header cache that build-leanrt.sh fills (default ~/.cache/leanfast-rt); run that
#                 script once before this one
#   $1            output directory (default ./leancpp-out)
#
# Same compiler flags as build-leanrt.sh: src/library/ir_interpreter.cpp built unpatched with them has
# .text, .rodata, defined and undefined symbols identical to the member of the shipped libleancpp.a
# (LF_CPP_SERIES=/dev/null builds it unpatched for that comparison).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
T=${LEAN_SYSROOT:?set LEAN_SYSROOT to the Lean v4.33.1 toolchain}
SRC=${LEAN4_SRC:?set LEAN4_SRC to a lean4 checkout containing 819816b}
C=${LF_RT_CACHE:-$HOME/.cache/leanfast-rt}
OUT=$(mkdir -p "${1:-leancpp-out}" && cd "${1:-leancpp-out}" && pwd)
[ -f "$C/libcxx/include/c++/v1/__config" ] && [ -f "$C/gmp/gmp.h" ] || {
  echo "no headers under $C: run embed/runtime/build-leanrt.sh first" >&2; exit 1; }
"$T/bin/clang" --version | grep -q 'clang version 22.1.4' || { echo "toolchain clang is not 22.1.4" >&2; exit 1; }
PATCHES=${LF_CPP_SERIES-$HERE/lean-819816b-interp-native-lib.patch}
W="$OUT/work"; rm -rf "$W"; mkdir -p "$W/obj"
git -C "$SRC" archive 819816b src/runtime src/include src/util src/library src/kernel | tar x -C "$W"
for p in $PATCHES; do
  [ -s "$p" ] && (cd "$W" && patch -p1 -s --no-backup-if-mismatch < "$p")
done
X="$C/libcxx/include"
CFLAGS=(-nostdinc -include "$HERE/glibc-compat.h" -std=c++20 -O3 -DNDEBUG -DLEAN_USE_GMP -DLEAN_MMAP
  -DLEAN_MULTI_THREAD -ffp-contract=off '-DLEAN_BUILD_TYPE="Release"' -DLEAN_EXPORTING -D__CLANG__
  -fPIC -ftls-model=initial-exec -ftls-model=local-exec -fvisibility=hidden -fvisibility-inlines-hidden
  -nostdinc++ -isystem "$X/c++/v1" -isystem "$X/x86_64-unknown-linux-gnu/c++/v1" -isystem "$T/include/clang"
  -I "$T/include" -isystem "$C/gmp" -isystem "$C/uv" -I "$W/src" -idirafter /usr/include/x86_64-linux-gnu -idirafter /usr/include)
cp "$T/lib/lean/libleancpp.a" "$OUT/libleancpp.a.new"; chmod u+w "$OUT/libleancpp.a.new"
b=ir_interpreter.cpp
(cd "$W/src/library" && "$T/bin/clang" --driver-mode=g++ "${CFLAGS[@]}" -c "$b" -o "$W/obj/$b.o")
if nm -u "$W/obj/$b.o" | grep -q __isoc23; then echo "$b.o uses C23 glibc symbols" >&2; exit 1; fi
(cd "$W/obj" && "$T/bin/llvm-ar" r "$OUT/libleancpp.a.new" "$b.o")
mv -f "$OUT/libleancpp.a.new" "$OUT/libleancpp.a"
sha256sum "$OUT/libleancpp.a"
