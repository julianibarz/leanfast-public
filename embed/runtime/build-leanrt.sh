#!/bin/bash
# Builds the patched Lean runtime archive that `LF_STATIC_LEAN=1 LF_LEANRT_ARCHIVE=...` links
# (embed/build.rs). Linux x86-64, Lean v4.33.1 (lean4 commit 819816b) only.
#
#   LEAN_SYSROOT  the Lean v4.33.1 toolchain (its clang 22.1.4, llvm-ar and libleanrt.a are used)
#   LEAN4_SRC     a lean4 git checkout that contains commit 819816b (only `git archive` is run on it)
#   LF_RT_CACHE   where the two pinned downloads are kept (default ~/.cache/leanfast-rt)
#   MIMALLOC_SRC  a mimalloc git checkout at v2.2.3 (94036de6), the allocator Lean v4.33.1 builds into
#                 libleanrt.a as static.c.o; needed only when the series has mimalloc-2.2.3-*.patch
#                 (applied with -p1 inside mimalloc; static.c.o is then rebuilt, as C++ like Lean does,
#                 with mimalloc-compat.h and the clang resource headers of the lean-llvm tarball:
#                 unpatched it is identical to the shipped member)
#   $1            output directory (default ./leanrt-out); the archive is $1/libleanrt.a
#
# The patches are listed in `series`, next to this script, in the order they apply. Every
# src/runtime/*.cpp that a patch touches is recompiled and replaces its member of the toolchain's
# libleanrt.a; nothing else changes. The flags are those of Lean's release build of libleanrt.a
# (src/CMakeLists.txt and src/runtime/CMakeLists.txt at 819816b): object.cpp built unpatched with
# them has .text, .rodata, .data, .bss and the undefined-symbol list identical to the shipped member.
#   LF_RT_SERIES  another series file (for example one listing nothing, to check the flags)
# The toolchain has no C++ or libc headers, so the build needs:
#   libc++ headers from the lean-llvm 22.1.4 release (the one the toolchain's clang comes from)
#   gmp.h 6.3.0 (the toolchain's libgmp.a is 6.3.0) from Ubuntu's libgmp-dev .deb
#   uv.h 1.48.0 (the toolchain's libuv.a is 1.48.0) from Ubuntu's libuv1-dev .deb (io.cpp needs it)
#   the system's glibc headers, with glibc-compat.h so no C23 symbol (__isoc23_strtol) is used
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
T=${LEAN_SYSROOT:?set LEAN_SYSROOT to the Lean v4.33.1 toolchain}
SRC=${LEAN4_SRC:?set LEAN4_SRC to a lean4 checkout containing 819816b}
C=${LF_RT_CACHE:-$HOME/.cache/leanfast-rt}
OUT=$(mkdir -p "${1:-leanrt-out}" && cd "${1:-leanrt-out}" && pwd)
COMMIT=819816b
LLVM_URL=https://github.com/leanprover/lean-llvm/releases/download/22.1.4/lean-llvm-x86_64-linux-gnu.tar.zst
LLVM_SHA=e6fd0de8f5dfe0845ca92ce93f3dbe2a8b45eb14565c0646da4b671f1572ff6c
GMP_URL=http://archive.ubuntu.com/ubuntu/pool/main/g/gmp/libgmp-dev_6.3.0%2bdfsg-2ubuntu6.1_amd64.deb
GMP_SHA=a9847b5ecfff791a46cb198f29a06d9d23a20afdfdd434812f2b44ccfb61d46a
UV_URL=http://archive.ubuntu.com/ubuntu/pool/main/libu/libuv1/libuv1-dev_1.48.0-1.1build1_amd64.deb
UV_SHA=fbb84f374b3aa516c7fe897db9abe1263dc8cd93b619d82e0efa7d7676297962
"$T/bin/clang" --version | grep -q 'clang version 22.1.4' || { echo "toolchain clang is not 22.1.4" >&2; exit 1; }
mkdir -p "$C"
fetch() { # url sha file
  if [ ! -f "$3" ] || ! echo "$2  $3" | sha256sum -c --status; then
    curl -fsSL -o "$3.part" "$1"; mv "$3.part" "$3"
  fi
  echo "$2  $3" | sha256sum -c --status || { echo "sha256 mismatch: $3" >&2; exit 1; }
}
unz() { if command -v zstd >/dev/null; then zstd -dc "$1" > "$2"; else python3 -I "$HERE/unzstd.py" "$1" "$2"; fi; }
if [ ! -f "$C/libcxx/include/c++/v1/__config" ]; then
  fetch "$LLVM_URL" "$LLVM_SHA" "$C/lean-llvm.tar.zst"
  rm -rf "$C/libcxx.tmp"; mkdir -p "$C/libcxx.tmp"
  unz "$C/lean-llvm.tar.zst" "$C/libcxx.tmp/llvm.tar"
  tar xf "$C/libcxx.tmp/llvm.tar" -C "$C/libcxx.tmp" --strip-components=1 \
    lean-llvm/include/c++/v1 lean-llvm/include/x86_64-unknown-linux-gnu
  rm "$C/libcxx.tmp/llvm.tar"; rm -rf "$C/libcxx"; mv "$C/libcxx.tmp" "$C/libcxx"
fi
if [ ! -f "$C/gmp/gmp.h" ]; then
  fetch "$GMP_URL" "$GMP_SHA" "$C/libgmp-dev.deb"
  rm -rf "$C/gmp.tmp"; mkdir -p "$C/gmp.tmp"
  (cd "$C/gmp.tmp" && ar x "$C/libgmp-dev.deb" && unz data.tar.zst data.tar \
    && tar xf data.tar ./usr/include/x86_64-linux-gnu/gmp.h)
  mkdir -p "$C/gmp"; cp "$C/gmp.tmp/usr/include/x86_64-linux-gnu/gmp.h" "$C/gmp/gmp.h"; rm -rf "$C/gmp.tmp"
fi
if [ ! -f "$C/uv/uv.h" ]; then
  fetch "$UV_URL" "$UV_SHA" "$C/libuv1-dev.deb"
  rm -rf "$C/uv.tmp"; mkdir -p "$C/uv.tmp"
  (cd "$C/uv.tmp" && ar x "$C/libuv1-dev.deb" && unz data.tar.zst data.tar \
    && tar xf data.tar ./usr/include/uv.h ./usr/include/uv)
  rm -rf "$C/uv"; mv "$C/uv.tmp/usr/include" "$C/uv"; rm -rf "$C/uv.tmp"
fi
SERIES=${LF_RT_SERIES:-$HERE/series}
SERIES_DIR="$(cd "$(dirname "$SERIES")" && pwd)"
mapfile -t PATCHES < <(grep -v '^\s*#' "$SERIES" | grep -v '^\s*$')
W="$OUT/work"; rm -rf "$W"; mkdir -p "$W"
git -C "$SRC" archive "$COMMIT" src/runtime src/include src/util | tar x -C "$W"
MI_COMMIT=94036de6fe20bfd8a73d4a6d142fcf532ea604d9
if printf '%s\n' "${PATCHES[@]}" | grep -q '^mimalloc-'; then
  MI=${MIMALLOC_SRC:?set MIMALLOC_SRC to a mimalloc checkout at v2.2.3}
  [ "$(git -C "$MI" rev-parse HEAD)" = "$MI_COMMIT" ] || { echo "MIMALLOC_SRC is not at $MI_COMMIT (v2.2.3)" >&2; exit 1; }
  mkdir -p "$W/mimalloc"; git -C "$MI" archive "$MI_COMMIT" src include | tar x -C "$W/mimalloc"
  if [ ! -f "$C/clanginc/emmintrin.h" ]; then   # clang's resource headers (mimalloc includes emmintrin.h)
    rm -rf "$C/clanginc.tmp"; mkdir -p "$C/clanginc.tmp"
    unz "$C/lean-llvm.tar.zst" "$C/clanginc.tmp/llvm.tar"
    tar xf "$C/clanginc.tmp/llvm.tar" -C "$C/clanginc.tmp" --strip-components=4 lean-llvm/lib/clang/22/include
    rm "$C/clanginc.tmp/llvm.tar"; rm -rf "$C/clanginc"; mv "$C/clanginc.tmp/include" "$C/clanginc"; rm -rf "$C/clanginc.tmp"
  fi
fi
UNITS=()
for p in "${PATCHES[@]}"; do
  if [[ $p == mimalloc-* ]]; then
    (cd "$W/mimalloc" && patch -p1 -s --no-backup-if-mismatch < "$SERIES_DIR/$p")
    UNITS+=("mimalloc/src/static.c")
    continue
  fi
  (cd "$W" && patch -p1 -s --no-backup-if-mismatch < "$SERIES_DIR/$p")
  while read -r f; do UNITS+=("$f"); done < <(grep -E '^\+\+\+ ' "$SERIES_DIR/$p" | awk '{print $2}' | sed 's#^b/##' | grep -E '^src/runtime/([^/]+|uv/[^/]+)\.cpp$')
done
if [ "${LF_RT_UNITS:-}" ]; then read -r -a UNITS <<< "$LF_RT_UNITS"; fi
mapfile -t UNITS < <(printf '%s\n' "${UNITS[@]}" | sort -u | grep .)
[ ${#UNITS[@]} -gt 0 ] || { echo "no runtime unit to rebuild" >&2; exit 1; }
X="$C/libcxx/include"
CFLAGS=(-nostdinc -include "$HERE/glibc-compat.h" -std=c++20 -O3 -DNDEBUG -DLEAN_USE_GMP -DLEAN_MMAP
  -DLEAN_MULTI_THREAD -ffp-contract=off '-DLEAN_BUILD_TYPE="Release"' -DLEAN_EXPORTING -D__CLANG__
  -fPIC -ftls-model=initial-exec -ftls-model=local-exec -fvisibility=hidden -fvisibility-inlines-hidden
  -nostdinc++ -isystem "$X/c++/v1" -isystem "$X/x86_64-unknown-linux-gnu/c++/v1" -isystem "$T/include/clang"
  -I "$T/include" -isystem "$C/gmp" -isystem "$C/uv" -I "$W/src" -idirafter /usr/include/x86_64-linux-gnu -idirafter /usr/include)
cp "$T/lib/lean/libleanrt.a" "$OUT/libleanrt.a.new"; chmod u+w "$OUT/libleanrt.a.new"
mkdir -p "$W/obj"
for u in "${UNITS[@]}"; do
  b=$(basename "$u")   # the archive member is named <unit>.o, e.g. object.cpp.o
  "$T/bin/llvm-ar" t "$T/lib/lean/libleanrt.a" | grep -qx "$b.o" || { echo "libleanrt.a has no member $b.o" >&2; exit 1; }
  # compiled from its own directory under its own name, like the original (the name is in the object)
  if [ "$b" = static.c ]; then   # mimalloc: src/runtime/CMakeLists.txt's MIMALLOC_FLAGS, compiled as C++
    MF=(-x c++ -include "$HERE/mimalloc-compat.h" -DMI_SHARED_LIB -DMI_SHARED_LIB_EXPORT -O3 -DNDEBUG
      -DMI_WIN_NOREDIRECT -DMI_SECURE=0 -Wno-unused-function -Wno-deprecated -I "$W/mimalloc/include")
    CF=("${CFLAGS[@]/#$T\/include\/clang/$C/clanginc}")
    # mimalloc puts __DATE__/__TIME__ in its version line; the toolchain's own build fixed them at
    # Jan  1 1980 00:00:00 (SOURCE_DATE_EPOCH 315532800), so the same here keeps the build reproducible
    (cd "$W/$(dirname "$u")" && SOURCE_DATE_EPOCH=315532800 "$T/bin/clang" --driver-mode=g++ "${CF[@]}" "${MF[@]}" -c "$b" -o "$W/obj/$b.o")
  else
    (cd "$W/$(dirname "$u")" && "$T/bin/clang" --driver-mode=g++ "${CFLAGS[@]}" -c "$b" -o "$W/obj/$b.o")
  fi
  if nm -u "$W/obj/$b.o" | grep -q __isoc23; then echo "$b.o uses C23 glibc symbols" >&2; exit 1; fi
  (cd "$W/obj" && "$T/bin/llvm-ar" r "$OUT/libleanrt.a.new" "$b.o")
  echo "rebuilt $b.o"
done
mv -f "$OUT/libleanrt.a.new" "$OUT/libleanrt.a"
sha256sum "$OUT/libleanrt.a"
