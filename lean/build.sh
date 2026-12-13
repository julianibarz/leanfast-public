#!/bin/bash
# Builds the native check engine with the pinned toolchain's own compiler (no system compiler needed).
#   LEAN_SYSROOT  toolchain root (default: the container's pinned 4.33.1)
#   LF_BUILD      output directory (default: build); use a private one to stay clear of concurrent builds
#   LF_CFLAGS     C flags for the generated code (default "-O3 -DNDEBUG"); a change rebuilds every object
# Output: $LF_BUILD/lfengine (CLI), *.o and **/*.olean for other targets to link against
# (shim.o belongs to the CLI only: Main.lean's standard-stream handling).
set -euo pipefail
T=${LEAN_SYSROOT:-/home/claude/tc/lean-4.33.1-linux}
cd "$(dirname "$0")"
B=${LF_BUILD:-build}
mkdir -p "$B/Leanfast"
B=$(cd "$B" && pwd)
export LEAN_PATH="$B"
CF=${LF_CFLAGS:--O3 -DNDEBUG}
if [ "$(cat "$B/cflags" 2>/dev/null)" != "$CF" ]; then rm -f "$B"/*.o "$B"/Leanfast/*.o; echo "$CF" > "$B/cflags"; fi
# compile MODULE [SOURCE-IT-DEPENDS-ON...]
compile() {
  local m=$1 stale=0 f
  [ -f "$B/$m.o" ] || stale=1
  for f in "$m.lean" "${@:2}"; do [ "$f" -nt "$B/$m.o" ] && stale=1; done
  if [ $stale = 1 ]; then
    "$T/bin/lean" --root=. -c "$B/$m.c" -o "$B/$m.olean" "$m.lean"
    "$T/bin/leanc" $CF -c -o "$B/$m.o" "$B/$m.c"
  fi
}
compile Leanfast/Native
compile Leanfast/Image Leanfast/Native.lean
compile Leanfast/DeclCache
compile Leanfast/TacticMemo
compile Leanfast/Engine Leanfast/Image.lean Leanfast/DeclCache.lean Leanfast/TacticMemo.lean Leanfast/Native.lean
compile Main Leanfast/Engine.lean Leanfast/Image.lean Leanfast/DeclCache.lean Leanfast/TacticMemo.lean Leanfast/Native.lean
if [ ! -f "$B/shim.o" ] || [ shim.c -nt "$B/shim.o" ]; then
  "$T/bin/leanc" $CF -c -o "$B/shim.o" shim.c
fi
# in Leanfast/, where hosts that embed the engine take every object from
if [ ! -f "$B/Leanfast/declhook.o" ] || [ declhook.c -nt "$B/Leanfast/declhook.o" ]; then
  "$T/bin/leanc" $CF -Wall -c -o "$B/Leanfast/declhook.o" declhook.c
fi
if [ ! -f "$B/Leanfast/nativehook.o" ] || [ nativehook.c -nt "$B/Leanfast/nativehook.o" ]; then
  "$T/bin/leanc" $CF -Wall -c -o "$B/Leanfast/nativehook.o" nativehook.c
fi
if [ ! -f "$B/Leanfast/stathook.o" ] || [ stathook.c -nt "$B/Leanfast/stathook.o" ]; then
  "$T/bin/leanc" $CF -Wall -c -o "$B/Leanfast/stathook.o" stathook.c
fi
if [ ! -f "$B/Leanfast/discrhook.o" ] || [ discrhook.c -nt "$B/Leanfast/discrhook.o" ]; then
  "$T/bin/leanc" $CF -Wall -c -o "$B/Leanfast/discrhook.o" discrhook.c
fi
"$T/bin/clang" -o "$B/lfengine.new" "$B/Leanfast/Native.o" "$B/Leanfast/nativehook.o" "$B/Leanfast/Image.o" "$B/Leanfast/DeclCache.o" "$B/Leanfast/TacticMemo.o" "$B/Leanfast/declhook.o" "$B/Leanfast/discrhook.o" "$B/Leanfast/stathook.o" "$B/Leanfast/Engine.o" "$B/Main.o" "$B/shim.o" --sysroot "$T" -L "$T/lib" -L "$T/lib/glibc" -L "$T/lib/lean" \
  -lInit_shared -lleanshared_2 -lleanshared_1 -lleanshared -lc -lc_nonshared -Wl,--as-needed -l:ld.so \
  -Wl,--no-as-needed -lpthread_nonshared -Wl,-Bdynamic -lm -ldl -pthread -fuse-ld=lld \
  -Wl,-rpath,"$T/lib/lean" -rdynamic
mv -f "$B/lfengine.new" "$B/lfengine"
# LF_STATIC_LEAN=1: also $B/lfengine-static, with Lean's archives linked in as in embed/build.rs
# (LF_LEANCPP_ARCHIVE, LF_LEANRT_ARCHIVE replace libleancpp.a and libleanrt.a). Native library code
# (Leanfast/Native.lean) needs the patched interpreter and so this form of the program.
if [ "${LF_STATIC_LEAN:-}" = 1 ]; then
  L="$T/lib/lean"
  "$T/bin/clang" -o "$B/lfengine-static.new" "$B/Leanfast/Native.o" "$B/Leanfast/nativehook.o" "$B/Leanfast/Image.o" "$B/Leanfast/DeclCache.o" "$B/Leanfast/TacticMemo.o" "$B/Leanfast/declhook.o" "$B/Leanfast/discrhook.o" "$B/Leanfast/stathook.o" "$B/Leanfast/Engine.o" "$B/Main.o" "$B/shim.o" \
    --sysroot "$T" -L "$T/lib" -L "$T/lib/glibc" -fuse-ld=lld -Wl,--export-dynamic -Wl,--wrap=lean_elab_add_decl \
    -Wl,--wrap=l_Lean_Meta_LazyDiscrTree_findMatches___redArg -Wl,--wrap=l_Lean_Meta_LazyDiscrTree_findMatchesExt___redArg \
    -Wl,--wrap=l_Lean_LibrarySuggestions_symbolFrequency___redArg -Wl,--wrap=l_Lean_LibrarySuggestions_symbolFrequencyMap___redArg \
    -Wl,--wrap=lean_st_ref_get -Wl,--wrap=lean_st_ref_set \
    -Wl,--whole-archive "${LF_LEANCPP_ARCHIVE:-$L/libleancpp.a}" "$L/libLean.a" "$L/libStd.a" "$L/libInit.a" "${LF_LEANRT_ARCHIVE:-$L/libleanrt.a}" -Wl,--no-whole-archive \
    "$T/lib/libuv.a" "$T/lib/libgmp.a" "$T/lib/libssl.a" "$T/lib/libcrypto.a" "$T/lib/libc++.a" "$T/lib/libc++abi.a" "$T/lib/libunwind.a" \
    -lc -lc_nonshared -Wl,--as-needed -l:ld.so -Wl,--no-as-needed -lpthread_nonshared -Wl,-Bdynamic -lm -ldl -lrt -pthread
  mv -f "$B/lfengine-static.new" "$B/lfengine-static"
fi
# `bv_decide` runs the `cadical` that sits next to the running executable (`IO.appPath`)
ln -sfn "$T/bin/cadical" "$B/cadical"
# for hosts that embed the engine; after the CLI, which does not need it
[ -f Leanfast/Export.lean ] && compile Leanfast/Export Leanfast/Engine.lean Leanfast/Image.lean Leanfast/DeclCache.lean Leanfast/TacticMemo.lean Leanfast/Native.lean
exit 0
