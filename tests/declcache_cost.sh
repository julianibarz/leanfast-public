#!/bin/bash
# Cost of the declaration keys on a cold cache: each FILE in a fresh `lfengine serve -` (nothing cached),
# LEANFAST_DECL_CACHE=0 then 1, three rounds; prints total and import ms, key µs and allocations, misses,
# and a digest of the output (must agree between the two).
#   tests/declcache_cost.sh FILE...      LF_ENGINE: the engine (default lean/build/lfengine)
export LEANFAST_SYSROOT=${LEANFAST_SYSROOT:-/home/claude/tc/lean-4.33.1-linux}
E=${LF_ENGINE:-$(dirname "$0")/../lean/build/lfengine}
for r in 1 2 3; do for f in "$@"; do for dc in 0 1; do
  printf '{"file":"%s"}\n' "$(readlink -f $f)" > "${TMPDIR:-/tmp}/lfdc-req1"
  LEANFAST_DECL_CACHE=$dc timeout 600 nice -n 10 $E serve - < "${TMPDIR:-/tmp}/lfdc-req1" 2>/dev/null | tr '\036' '\n' | python3 -c "
import sys,json,hashlib
for l in sys.stdin:
  if l.startswith('LF '):
    d=json.loads(l[3:]); s=d['stats']
    print('$r', '$f', 'dc=$dc', 'total', s['totalMs'], 'import', s['importMs'], 'keyUs', s.get('declKeyUs'), 'keyAllocs', s.get('declKeyAllocs'), 'miss', s.get('declMisses'), 'out', hashlib.md5(d['out'].encode()).hexdigest()[:8], d['code'])
"
done; done; done
