#!/bin/bash
# build.sh DIR N K T [JOBS]: generates and compiles the synthetic library (see gen.py) with stock lean.
# DIR/src has the sources, DIR/lib the library (a static root), DIR/ov<s> one overlay per statement module.
set -euo pipefail
T=${LEAN_SYSROOT:-/home/claude/tc/lean-4.33.1-linux}
HERE="$(cd "$(dirname "$0")" && pwd)"
DIR=$1; N=$2; K=$3; TH=$4; JOBS=${5:-3}
mkdir -p "$DIR"; DIR="$(cd "$DIR" && pwd)"
python3 "$HERE/gen.py" "$DIR/src" "$N" "$K" "$TH"
mkdir -p "$DIR/lib/Big"
cd "$DIR/src"
one() { [ -f "$2/lib/Big/$3.olean" ] || nice "$1/bin/lean" --root=. -o "$2/lib/Big/$3.olean" "Big/$3.lean"; }
export -f one
{ seq 0 $((N - 1)) | sed 's/^/M/'; seq 0 $((K - 1)) | sed 's/^/X/'; } | xargs -P "$JOBS" -I{} bash -c "one '$T' '$DIR' {}"
LEAN_PATH="$DIR/lib" nice "$T/bin/lean" --root=. -o "$DIR/lib/Big.olean" Big.lean
for s in 0 1 2 3; do
  mkdir -p "$DIR/ov$s/BigStmt"
  # every version of the statement module has the same module name, as on the real system
  sed "s/BigStmt.S$s/BigStmt.S/" "BigStmt/S$s.lean" > "$DIR/src/BigStmt/S.lean"
  LEAN_PATH="$DIR/lib" nice "$T/bin/lean" --root=. -o "$DIR/ov$s/BigStmt/S.olean" BigStmt/S.lean 2>&1 | grep -v "declaration uses" || true
done
echo "library in $DIR/lib ($(find "$DIR/lib" -type f | wc -l) files, $(du -sm "$DIR/lib" | cut -f1) MB), statement overlays $DIR/ov0..ov3"
