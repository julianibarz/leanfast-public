#!/bin/bash
# A/B of `lake build` for some modules of a Lake workspace: stock Lean, then leanfast (lake's `lean` is
# the leanfast client through a sysroot overlay, docs/lake-build.md). Each side builds the modules
# from scratch (their outputs and traces are removed first); every file the leanfast side writes is
# compared byte for byte with stock's, and the wall times are printed.
#   tests/lake_ab.sh WORKSPACE OVERLAY MODULE...
#     WORKSPACE  a Lake workspace whose dependencies are built (cwd of `lake build`)
#     OVERLAY    the sysroot overlay whose bin/lean runs the leanfast client (LEANFAST_* set by the caller)
#   LAKE         lake to run (default: lake on PATH, the toolchain's)
# Exit 0 when every file is identical. The workspace's outputs for MODULE... end as leanfast wrote them.
set -euo pipefail
W=$1 O=$2; shift 2
LAKE=${LAKE:-lake}
S=$(mktemp -d)
arts() {  # the output files and traces lake keeps for module $1
  # dots inside «...» (e.g. «0805.3777») are part of a component, not separators
  local rel; rel=$(python3 -c 'import re,sys; print("/".join(c.strip("«»") for c in re.findall(r"«[^»]*»|[^.]+", sys.argv[1])))' "$1")
  ls -d "$W/.lake/build/lib/lean/$rel".* "$W/.lake/build/ir/$rel".* 2>/dev/null | grep -v '\.setup\.json$' || true
}
clean() { for m in "$@"; do arts "$m" | xargs -r rm -f; done; }
cd "$W"
clean "$@"
t0=$(date +%s.%N)
"$LAKE" build "$@" > "$S/stock.log" 2>&1 || { echo "stock lake build failed: $S/stock.log"; exit 2; }
t1=$(date +%s.%N)
for m in "$@"; do for f in $(arts "$m"); do case $f in *.trace|*.hash|*.log.json) ;; *) mkdir -p "$S/stock$(dirname "$f")"; cp -p "$f" "$S/stock$f";; esac; done; done
clean "$@"
t2=$(date +%s.%N)
LAKE_OVERRIDE_LEAN=true LEAN_SYSROOT="$O" LEAN="$O/bin/lean" "$LAKE" build "$@" > "$S/leanfast.log" 2>&1 || { echo "leanfast lake build failed: $S/leanfast.log"; exit 2; }
t3=$(date +%s.%N)
same=0 diff=0
for f in $(cd "$S/stock" && find . -type f); do
  f=${f#.}
  if cmp -s "$S/stock$f" "$f"; then same=$((same+1)); else diff=$((diff+1)); echo "DIFF $f"; fi
done
printf 'modules %d  stock %.1f s  leanfast %.1f s  (%.2fx)  files same %d diff %d  logs %s\n' "$#" \
  "$(echo "$t1-$t0" | bc)" "$(echo "$t3-$t2" | bc)" "$(echo "($t1-$t0)/($t3-$t2)" | bc -l)" "$same" "$diff" "$S"
[ "$diff" = 0 ]
