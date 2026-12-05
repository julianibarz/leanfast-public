#!/bin/bash
# build.sh DIR BIGLIB N J P [JOBS]: generates (gen.py) and compiles the package with stock lean on top of
# the synthetic library BIGLIB (biglib/build.sh's DIR/lib). DIR/lib is the package's library; it is reached
# through DIR/proj/.lake/packages/fam/.lake/build/lib/lean, a static root for the engine.
set -euo pipefail
T=${LEAN_SYSROOT:-/home/claude/tc/lean-4.33.1-linux}
HERE="$(cd "$(dirname "$0")" && pwd)"
DIR=$1; BIG=$2; N=$3; J=$4; P=$5; JOBS=${6:-3}
mkdir -p "$DIR"; DIR="$(cd "$DIR" && pwd)"
python3 "$HERE/gen.py" "$DIR/src" "$N" "$J" "$P"
mkdir -p "$DIR/lib/Fam" "$DIR/lib/FamP" "$DIR/proj/.lake/packages/fam/.lake/build/lib"
ln -sfn "$DIR/lib" "$DIR/proj/.lake/packages/fam/.lake/build/lib/lean"
export LEAN_PATH="$BIG:$DIR/lib"
cd "$DIR/src"
one() { [ -f "$2/lib/$3.olean" ] || nice "$1/bin/lean" --root=. -o "$2/lib/$3.olean" "$3.lean"; }
export -f one
seq 0 $((J - 1)) | sed 's|^|Fam/I|' | xargs -P "$JOBS" -I{} bash -c "one '$T' '$DIR' {}"
seq 0 $((N - 1)) | sed 's|^|Fam/U|' | xargs -P "$JOBS" -I{} bash -c "one '$T' '$DIR' {}"
one "$T" "$DIR" FamUtil
seq 0 $((P - 1)) | sed 's|^|FamP/P|' | xargs -P "$JOBS" -I{} bash -c "one '$T' '$DIR' {}"
echo "package in $DIR/lib ($(find "$DIR/lib" -name '*.olean' | wc -l) modules)"
