#!/bin/bash
# Compiles the test modules to .olean files with stock lean (no native code: their initializers are interpreted).
set -euo pipefail
T=${LEAN_SYSROOT:-/home/claude/tc/lean-4.33.1-linux}
HERE="$(cd "$(dirname "$0")" && pwd)"
OUT="$HERE/../build/testlib"
mkdir -p "$OUT/LfT"
export LEAN_PATH="$OUT"
cd "$HERE"
for m in Ext Use Other; do
  "$T/bin/lean" --root=. -o "$OUT/LfT/$m.olean" "LfT/$m.lean"
done
# The statement module as the harness presents it: one overlay directory per check. ov1 and ov2 hold the
# same file under different paths, ov3 a rebuilt version (other content, same module name).
"$T/bin/lean" --root=. -o "$OUT/LfT/Stmt.olean" "LfT/Stmt.lean"
for ov in ov1 ov2 ov3; do mkdir -p "$HERE/../build/$ov/LfT"; done
cp "$OUT/LfT/Stmt.olean" "$HERE/../build/ov1/LfT/Stmt.olean"
cp "$OUT/LfT/Stmt.olean" "$HERE/../build/ov2/LfT/Stmt.olean"
sed 's/n \* n + 1/n * n + 2/' LfT/Stmt.lean > "$HERE/../build/Stmt_v2.lean"
mkdir -p "$HERE/../build/v2src/LfT" && cp "$HERE/../build/Stmt_v2.lean" "$HERE/../build/v2src/LfT/Stmt.lean"
(cd "$HERE/../build/v2src" && "$T/bin/lean" --root=. -o "$HERE/../build/ov3/LfT/Stmt.olean" "LfT/Stmt.lean")
rm -f "$OUT/LfT/Stmt.olean"
# more statement modules, each in an overlay of its own
for m in Plain Rich; do
  mkdir -p "$HERE/../build/ov$m/LfT"
  "$T/bin/lean" --root=. -o "$HERE/../build/ov$m/LfT/$m.olean" "LfT/$m.lean"
done
# a library that stays interpreted (static root `libroot`) and statement modules on top of it
LIB="$HERE/../build/libroot"
mkdir -p "$LIB/LfL"
for m in Lib Top; do
  LEAN_PATH="$LIB" "$T/bin/lean" --root=. -o "$LIB/LfL/$m.olean" "LfL/$m.lean"
done
for m in OnPlain OnRich; do
  mkdir -p "$HERE/../build/ov$m/LfS"
  LEAN_PATH="$LIB" "$T/bin/lean" --root=. -o "$HERE/../build/ov$m/LfS/$m.olean" "LfS/$m.lean"
done
echo "test modules in $OUT, overlays in $HERE/../build/ov*, interpreted library in $LIB"
