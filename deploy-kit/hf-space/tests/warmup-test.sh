#!/bin/bash
# bash tests/warmup-test.sh: fake prebuild, df and cgroup files; no services or root needed.
# Python supplies flock on macOS, where util-linux is not installed.
set -uo pipefail
H=$(cd "$(dirname "$0")/.." && pwd)
. "$H/rootfs/opt/lts-space/start.sh"
T=$(mktemp -d "$H/tests/warmup.XXXXXX")
trap 'rm -rf "$T" 2>/dev/null' EXIT
fail=0
ok() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1 (want $2, got $3)"; fail=1; fi; }
mkdir -p "$T/bin" "$T/cg" "$T/run" "$T/state/fcmain/OMAStatements" "$T/state/fcmain/OMAReductions"
export LTS_PREBUILD_CONFIG=$T/leanfast.json LTS_PREBUILD_CGROUP=$T/cg LTS_RUN=$T/run
export LTS_PREBUILD_STATE=$T/state LTS_PREBUILD_LOG=$T/state/prebuild.log
export LTS_PREBUILD_BIN=$T/bin/lts-prebuild LTS_PREBUILD_SHIM=$H/rootfs/opt/lts-space/shims/systemd-run
export LTS_PREBUILD_DELAY_S=0 LTS_PREBUILD_RETRY_S=0 LTS_PREBUILD_LOCK_POLL_S=0.05 LTS_PREBUILD_CHUNK=1
export TEST_DATA=$T PATH=$T/bin:$PATH
unset LTS_PREBUILD_ALL LTS_PREBUILD_WARMUP FAKE_LABEL FAKE_HOLD_FILE FAKE_LOG_RESULT DF_FAIL DF_FREE_KB
cat > "$T/bin/df" <<'EOF'
#!/bin/bash
[ "${DF_FAIL:-0}" = 0 ] || exit 1
printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\nfake 999999999 0 %s 0%% %s\n' "${DF_FREE_KB:-125829120}" "$2"
EOF
# Scheduling is irrelevant to these tests and may be refused by a desktop sandbox.
cat > "$T/bin/nice" <<'EOF'
#!/bin/bash
shift 2
exec "$@"
EOF
if ! command -v flock >/dev/null; then
  cat > "$T/bin/flock" <<'EOF'
#!/usr/bin/env python3
import fcntl, sys
args = sys.argv[1:]
flags = fcntl.LOCK_UN if '-u' in args else fcntl.LOCK_EX
if '-n' in args:
    flags |= fcntl.LOCK_NB
try:
    fcntl.flock(int(args[-1]), flags)
except BlockingIOError:
    sys.exit(1)
EOF
fi
cat > "$LTS_PREBUILD_BIN" <<'EOF'
#!/bin/bash
set -u
label=${FAKE_LABEL:-warm}
if ! (set -C; : > "$TEST_DATA/active") 2>/dev/null; then echo overlap >> "$TEST_DATA/events"; exit 80; fi
trap 'rm -f "$TEST_DATA/active"' EXIT
n=$(cat "$TEST_DATA/count"); n=$((n + 1)); echo "$n" > "$TEST_DATA/count"
echo "$label" >> "$TEST_DATA/events"
cat > "$TEST_DATA/chunk.$n"
printf '%s|%s|%s|%s\n' "$label" "$LTS_LF_PAUSE_GB" "$LTS_LF_RESUME_GB" "${LTS_MEMINFO:-host}" >> "$TEST_DATA/env"
if [ -n "${LTS_MEMINFO:-}" ]; then cat "$LTS_MEMINFO" >> "$TEST_DATA/memory"; fi
if [ -n "${FAKE_HOLD_FILE:-}" ]; then while [ ! -e "$FAKE_HOLD_FILE" ]; do sleep 0.05; done; fi
rc=$(sed -n "${n}p" "$TEST_DATA/exits"); rc=${rc:-0}
if [ "${FAKE_LOG_RESULT:-0}" = 1 ]; then
  echo "2026-12-17T00:00:00Z queued: 1 modules, exit $rc, 0 s" >> "$LTS_PREBUILD_LOG"
  exit 0
fi
exit "$rc"
EOF
chmod +x "$T/bin/"*
reset_calls() {
  echo 0 > "$T/count"
  : > "$T/events"; : > "$T/env"; : > "$T/memory"; : > "$T/exits"
}
wait_for() {
  local i
  for i in {1..200}; do [ -e "$1" ] && return 0; sleep 0.05; done
  echo "FAIL timed out waiting for $1"; fail=1; return 1
}
# the shipped configuration (with its // comments), as is and as the Dockerfile's LF_MEMORY_SOFT_GB rewrites it
SHIPPED=$(cd "$(dirname "$0")/.." && pwd)/rootfs/etc/leanfast/0.2.0-rc9w-lake-noret/leanfast.json
cp "$SHIPPED" "$LTS_PREBUILD_CONFIG"; unset LTS_LF_PAUSE_GB LTS_LF_RESUME_GB
( prebuild_init && echo "$LTS_LF_PAUSE_GB/$LTS_LF_RESUME_GB" ) > "$T/shipped.out" 2>&1
ok "shipped commented leanfast.json parses" 28/24 "$(cat "$T/shipped.out")"
sed -E 's/^(  "memory_soft_gb": )[0-9.]+,/\1110,/' "$SHIPPED" > "$LTS_PREBUILD_CONFIG"
echo 21474836480 > "$T/cg/memory.max"; echo 4294967296 > "$T/cg/memory.current"
unset LTS_LF_PAUSE_GB LTS_LF_RESUME_GB
prebuild_init
ok "config-derived thresholds" 110/106 "$LTS_LF_PAUSE_GB/$LTS_LF_RESUME_GB"
ok "numeric cgroup sets LTS_MEMINFO" "$LTS_RUN/prebuild.meminfo" "$LTS_MEMINFO"
ok "cgroup max minus current, in kB" 'MemAvailable: 16777216 kB' "$(cat "$LTS_MEMINFO")"
export LTS_LF_PAUSE_GB=88 LTS_LF_RESUME_GB=77
prebuild_init
ok "both threshold overrides" 88/77 "$LTS_LF_PAUSE_GB/$LTS_LF_RESUME_GB"
unset LTS_LF_RESUME_GB
prebuild_init
ok "independent threshold override" 88/106 "$LTS_LF_PAUSE_GB/$LTS_LF_RESUME_GB"
echo 30064771072 > "$T/cg/memory.current"
prebuild_meminfo
ok "negative memory clamped to zero" 'MemAvailable: 0 kB' "$(cat "$LTS_MEMINFO")"
echo 4294967296 > "$T/cg/memory.current"
LTS_PREBUILD_MEMORY_POLL_S=0.05 prebuild_memory_loop & mp=$!
for i in {1..40}; do grep -q 16777216 "$LTS_MEMINFO" && break; sleep 0.05; done
kill "$mp"; wait "$mp" 2>/dev/null || true
ok "memory loop refreshes the file" 'MemAvailable: 16777216 kB' "$(cat "$LTS_MEMINFO")"
reset_calls
echo OMAStatements.S_A > "$T/feed.list"
FAKE_LABEL=feed "$LTS_PREBUILD_SHIM" --quiet --unit lts-prebuild-queued --collect -p MemoryMax=16G \
  -p StandardInput=file:"$T/feed.list" "$LTS_PREBUILD_BIN" queued
ok "feed inherits thresholds and memory file" "feed|88|106|$LTS_MEMINFO" "$(cat "$T/env")"
ok "feed receives its module list" OMAStatements.S_A "$(cat "$T/chunk.1")"
prebuild_warmup 2> "$T/empty.log"
grep -q 'no modules' "$T/empty.log"; ok "empty snapshot is handled on Bash 3" 0 $?
touch "$T/state/fcmain/OMAStatements/S_A.lean" "$T/state/fcmain/OMAStatements/S_B.lean" "$T/state/fcmain/OMAReductions/R_A.lean"
ir=$T/state/fcmain/.lake/build/ir/OMAStatements
mkdir -p "$ir" "$T/state/fcmain/.lake/build/lib/lean/OMAStatements"
touch "$ir/S_A.setup.json" "$ir/unfinished.setup.json"
python3 -c 'import os,sys,time; [os.utime(p, (time.time()-180, time.time()-180)) for p in sys.argv[1:]]' \
  "$ir/S_A.setup.json" "$ir/unfinished.setup.json"
echo trace > "$T/state/fcmain/.lake/build/lib/lean/OMAStatements/S_A.trace"
reset_calls
printf '98\n96\n99\n124\n0\n2\n0\n' > "$T/exits"
prebuild_warmup 2> "$T/warm.log"
ok "four transient codes retry; permanent error moves on" 7 "$(cat "$T/count")"
same=yes
for i in 2 3 4 5; do cmp -s "$T/chunk.1" "$T/chunk.$i" || same=no; done
ok "retry keeps the same chunk" yes "$same"
ok "next chunk after permanent error" OMAReductions.R_A "$(cat "$T/chunk.7")"
grep -q 'chunk 1 exit 2; moving on' "$T/warm.log"; ok "nontransient failure is logged" 0 $?
ok "warm-up inherits thresholds and memory file" "warm|88|106|$LTS_MEMINFO" "$(head -n 1 "$T/env")"
[ ! -e "$ir/S_A.setup.json" ]; ok "warm-up sweeps old setup files with a newer trace" 0 $?
[ -e "$ir/unfinished.setup.json" ]; ok "warm-up keeps unfinished setup files" 0 $?
reset_calls
printf '98\n98\n98\n98\n98\n0\n0\n' > "$T/exits"
FAKE_LOG_RESULT=1 prebuild_warmup 2> "$T/bounded.log"
ok "logged production result is retried, bounded to five tries" 7 "$(cat "$T/count")"
grep -q 'exit 98 after 5 tries; moving on' "$T/bounded.log"; ok "exhausted retries are logged" 0 $?
reset_calls
LTS_PREBUILD_WARMUP=1 "$LTS_PREBUILD_SHIM" "$LTS_PREBUILD_BIN" queued < "$T/feed.list"
ok "stale logged failure does not affect a later success" 0 $?
reset_calls
DF_FREE_KB=125829119 prebuild_warmup 2> "$T/disk.log"
ok "below 120 GB skips by default" 0 "$(cat "$T/count")"
grep -q 'skipped' "$T/disk.log"; ok "small disk skip is logged" 0 $?
DF_FAIL=1 prebuild_warmup 2> "$T/disk.log"
ok "failed df skips warm-up" 0 "$(cat "$T/count")"
LTS_PREBUILD_ALL=0 prebuild_warmup
ok "explicitly disabled warm-up" 0 "$(cat "$T/count")"
DF_FREE_KB=125829120 prebuild_warmup 2> "$T/disk.log"
ok "exactly 120 GB enables warm-up" 3 "$(cat "$T/count")"
reset_calls
FAKE_LABEL=block FAKE_HOLD_FILE=$T/release "$LTS_PREBUILD_SHIM" "$LTS_PREBUILD_BIN" queued < "$T/feed.list" & bp=$!
wait_for "$T/active"
LTS_PREBUILD_WARMUP=1 FAKE_LABEL=warm "$LTS_PREBUILD_SHIM" "$LTS_PREBUILD_BIN" queued < "$T/feed.list" & wp=$!
FAKE_LABEL=feed "$LTS_PREBUILD_SHIM" -p StandardInput=file:"$T/feed.list" "$LTS_PREBUILD_BIN" queued & fp=$!
wait_for "$LTS_RUN/prebuild.feed-waiting"
touch "$T/release"
wait "$bp"; wait "$fp"; wait "$wp"
ok "one lock serializes runs and waiting feed goes first" 'block feed warm' "$(tr '\n' ' ' < "$T/events" | sed 's/ $//')"
echo max > "$T/cg/memory.max"
prebuild_init
ok "unlimited cgroup uses host meminfo" unset "${LTS_MEMINFO:-unset}"
rm "$T/cg/memory.max"
prebuild_init
ok "missing cgroup uses host meminfo" unset "${LTS_MEMINFO:-unset}"
reset_calls
FAKE_LABEL=feed "$LTS_PREBUILD_SHIM" "$LTS_PREBUILD_BIN" queued < "$T/feed.list"
ok "uncapped feed has no LTS_MEMINFO" feed\|88\|106\|host "$(cat "$T/env")"
grep -q 'at least 200 GB disk' "$H/README.md"; ok "README states disk requirement" 0 $?
exit "$fail"
