#!/bin/bash
# Native macOS build of the check engine with the pinned toolchain's own compiler (no system compiler needed).
#   LEAN_SYSROOT  toolchain root (default: the elan copy of v4.33.1)
#   LF_ROOT       install root (default ~/lefttosolve/leanfast); binaries go to $LF_ROOT/bin, objects to $LF_ROOT/build
# The benchmark harness counts the memory of every process whose executable lives under ~/lefttosolve/leanfast/,
# so the binary must stay there.
set -euo pipefail
T=${LEAN_SYSROOT:-$HOME/.elan/toolchains/leanprover--lean4---v4.33.1}
R=${LF_ROOT:-$HOME/lefttosolve/leanfast}
SRC="$(cd "$(dirname "$0")/../lean" && pwd)"
B="$R/build"
mkdir -p "$B/Leanfast" "$R/bin"
cd "$SRC"
export LEAN_PATH="$B"
# Optimise for this machine's processor when the toolchain's clang knows it.
if [ -z "${LF_CFLAGS:-}" ]; then
  LF_CFLAGS="-O3 -DNDEBUG"
  echo 'int main(void){return 0;}' > "$B/probe.c"
  if "$T/bin/leanc" -O3 -mcpu=native -c -o "$B/probe.o" "$B/probe.c" 2>/dev/null; then LF_CFLAGS="$LF_CFLAGS -mcpu=native"; fi
  rm -f "$B/probe.c" "$B/probe.o"
fi
if [ "$(cat "$B/cflags" 2>/dev/null)" != "$LF_CFLAGS" ]; then rm -f "$B"/*.o "$B"/Leanfast/*.o; echo "$LF_CFLAGS" > "$B/cflags"; fi
# Leanfast/Export is for programs that embed the engine (the one-process server); lfengine does not link it.
MODS="Leanfast/Image Leanfast/Engine Main Leanfast/Export"
OBJS=""
for m in $MODS; do
  if [ ! -f "$B/$m.o" ] || [ "$m.lean" -nt "$B/$m.o" ] || [ Leanfast/Engine.lean -nt "$B/$m.o" ] \
      || [ Leanfast/Image.lean -nt "$B/$m.o" ]; then
    nice -n 10 "$T/bin/lean" --root=. -c "$B/$m.c" -o "$B/$m.olean" "$m.lean"
    nice -n 10 "$T/bin/leanc" $LF_CFLAGS -c -o "$B/$m.o" "$B/$m.c"
  fi
  [ "$m" = Leanfast/Export ] || OBJS="$OBJS $B/$m.o"
done
nice -n 10 "$T/bin/leanc" $LF_CFLAGS -c -o "$B/shim.o" shim.c
# `-leanshared`: link against the toolchain's shared Lean library, as the `lean` binary does (the interpreter
# resolves native symbols through it). The rpath makes the binary find it without DYLD_LIBRARY_PATH.
"$T/bin/leanc" -leanshared -o "$R/bin/lfengine" $OBJS "$B/shim.o" -Wl,-rpath,"$T/lib/lean"
# `bv_decide` runs the `cadical` that sits next to the running executable (IO.appPath)
ln -sfn "$T/bin/cadical" "$R/bin/cadical"
echo "built $R/bin/lfengine (C flags: $LF_CFLAGS)"
