#!/bin/bash
# Checks this release on this machine: starts a server of its own on a temporary socket and store,
# sends it the files in selftest/ through bin/lean, compares output and exit code with the answers
# recorded when the release was built, checks that an unsupported command line exits 64, and stops the
# server. Prints PASS or FAIL per step and exits 0 only if all passed. Stock Lean is not run unless
# --stock is given (then its answers on this machine must agree too).
#
#   selftest.sh [--toolchain DIR] [--stock] [--keep]
#
# The toolchain: --toolchain, else this machine's for this release (install.sh), else elan's
# leanprover--lean4---v4.33.1. It needs neither install.sh nor a running server. --keep leaves the
# temporary directory (server log, answers).
set -u
REL="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"
TC= STOCK=0 KEEP=0
while [ $# -gt 0 ]; do
  case "$1" in
    --toolchain) TC=${2:?--toolchain needs a directory}; shift 2;;
    --stock) STOCK=1; shift;;
    --keep) KEEP=1; shift;;
    *) echo "usage: $0 [--toolchain DIR] [--stock] [--keep]" >&2; exit 64;;
  esac
done
unset LEANFAST_SOCKET LEANFAST_SPOOL LEANFAST_TRANSPORT LEANFAST_STALL_MS LEANFAST_WAIT_MS LEANFAST_DEBUG LEANFAST_PROF
unset LEANFAST_BUG_DIR LEANFAST_FAILOVER_WAIT_MS
LOCAL=${LEANFAST_LOCAL:-$HOME/.config/leanfast}/$(cat "$REL/VERSION")
if [ -z "$TC" ]; then
  if [ -e "$LOCAL/toolchain" ]; then TC=$LOCAL/toolchain; else TC=$HOME/.elan/toolchains/leanprover--lean4---v4.33.1; fi
fi
TC=$(readlink -f "$TC")
FAILS=0
pass() { echo "PASS $*"; }
fail() { echo "FAIL $*"; FAILS=$((FAILS + 1)); }

if [ -f "$REL/SHA256SUMS" ] && (cd "$REL" && sha256sum --quiet -c SHA256SUMS >/dev/null 2>&1); then
  pass "files match SHA256SUMS"
else
  fail "files do not match SHA256SUMS (cd $REL && sha256sum -c SHA256SUMS)"
fi
if [ ! -f "$TC/lib/lean/libleanshared.so" ]; then
  fail "no Lean toolchain at $TC"
  echo "selftest FAIL ($FAILS)"; exit 1
fi
if [ "$(sha256sum "$TC/lib/lean/libleanshared.so" | cut -d' ' -f1)" = "$(cat "$REL/etc/toolchain.sha256")" ]; then
  pass "toolchain $TC is the one the release was built against"
else
  fail "toolchain $TC: libleanshared.so differs from the one the release was built against"
fi
export LF_TOOLCHAIN=$TC

W=$(mktemp -d "${TMPDIR:-/tmp}/leanfast-selftest.XXXXXX")
cleanup() {
  if [ -n "${PID:-}" ] && kill -0 "$PID" 2>/dev/null; then
    "$REL/bin/leanfastd" shutdown --config "$W/cfg.json" >/dev/null 2>&1
    for _ in $(seq 100); do kill -0 "$PID" 2>/dev/null || break; sleep 0.1; done
    kill -9 "$PID" 2>/dev/null
  fi
  if [ $KEEP = 1 ]; then echo "kept $W"; else rm -rf "$W"; fi
}
trap cleanup EXIT
mkdir -p "$W/files" "$W/store"
cp "$REL"/selftest/*.lean "$W/files/"
export LEANFAST_CONFIG="$W/cfg.json"
cat > "$W/cfg.json" <<J
{"socket": "$W/s", "store": "$W/store", "stock_lean": "$TC/bin/lean",
 "toolchain_id": "selftest", "deps_fingerprint": "selftest", "engine": "embedded",
 "concurrency": 2, "thread_budget": 2, "warm_headers": 0, "capacity_file": null, "client_wait_s": 120,
 "niceness": 0, "audit_fraction": 0}
J
"$REL/bin/leanfastd" serve --config "$W/cfg.json" 2>"$W/server.log" &
PID=$!
up=0
for _ in $(seq 600); do
  if "$REL/bin/leanfastd" ping --config "$W/cfg.json" >/dev/null 2>&1; then up=1; break; fi
  kill -0 "$PID" 2>/dev/null || break
  sleep 0.1
done
if [ $up = 1 ]; then
  pass "server started ($(grep -o 'embedded engine: .*task workers' "$W/server.log" | head -1))"
else
  fail "server did not start; its log:"; sed 's/^/    /' "$W/server.log" | tail -20
  echo "selftest FAIL ($FAILS)"; exit 1
fi

for f in "$REL"/selftest/*.lean; do
  n=$(basename "$f" .lean)
  (cd "$W/files" && LEANFAST_CONFIG="$W/cfg.json" "$REL/bin/lean" "$n.lean" >"$W/$n.out" 2>"$W/$n.err")
  code=$?
  want=$(cat "$REL/selftest/$n.code")
  if [ "$code" = "$want" ] && cmp -s "$W/$n.out" "$REL/selftest/$n.expected"; then
    pass "lean $n.lean: exit $code, output as recorded"
  else
    fail "lean $n.lean: exit $code (want $want); stderr: $(head -c 300 "$W/$n.err")"
    diff "$REL/selftest/$n.expected" "$W/$n.out" | head -20 | sed 's/^/    /'
  fi
  if [ $STOCK = 1 ]; then
    (cd "$W/files" && "$TC/bin/lean" "$n.lean" >"$W/$n.stock" 2>/dev/null)
    scode=$?
    if [ "$scode" = "$code" ] && cmp -s "$W/$n.out" "$W/$n.stock"; then
      pass "lean $n.lean: same as stock Lean here"
    else
      fail "lean $n.lean: stock Lean here gives exit $scode and other output"
    fi
  fi
done
(cd "$W/files" && "$REL/bin/lean" -j1 ok.lean >"$W/j.out" 2>&1)
code=$?
if [ $code = "$(cat "$REL/selftest/ok.code")" ] && cmp -s "$W/j.out" "$REL/selftest/ok.expected"; then
  pass "lean -j1 ok.lean: as lean ok.lean"
else
  fail "lean -j1 ok.lean: exit $code"
fi
(cd "$W/files" && "$REL/bin/lean" --version >/dev/null 2>"$W/usage.err")
code=$?
if [ $code = 64 ] && grep -q 'only `lean FILE` is served' "$W/usage.err"; then
  pass "lean --version: exit 64, not served"
else
  fail "lean --version: exit $code: $(cat "$W/usage.err")"
fi
"$REL/bin/leanfastd" shutdown --config "$W/cfg.json" >/dev/null 2>&1
for _ in $(seq 300); do kill -0 "$PID" 2>/dev/null || break; sleep 0.1; done
if kill -0 "$PID" 2>/dev/null; then fail "server still running 30 s after shutdown"; else wait "$PID"; pass "server stopped (exit $?)"; fi
PID=
if [ $FAILS = 0 ]; then echo "selftest PASS"; exit 0; fi
echo "selftest FAIL ($FAILS)"; exit 1
