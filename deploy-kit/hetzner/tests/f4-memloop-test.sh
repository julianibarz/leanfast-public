#!/bin/bash
# f4_record (12-19 memory loops): extracted from lts-check, against a fake leanfastd log. Usage: f4-memloop-test.sh [lts-check]
set -uo pipefail
LC=${1:-$(dirname "$0")/../files/srv/lts/bin/lts-check}
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
awk '$0 == "f4_record() {" {p=1} p {print} p && $0 == "}" {exit}' "$LC" | sed "s#/var/lib/leanfast/state/log/leanfastd.log#$T/lf.log#" > "$T/f.sh"
grep -q 'retry started' "$T/f.sh" || { echo "FAIL: f4_record not found"; exit 1; }
source "$T/f.sh"
pass=0 fail=0; chk() { if [[ $1 == "$2" ]]; then pass=$((pass+1)); echo "ok   $3"; else fail=$((fail+1)); echo "FAIL $3: got $1 want $2"; fi; }
TOD=$T/to; mkdir -p "$TOD"; TID=abc; ENGINE=leanfast; CD=$T/c/h1; mkdir -p "$CD"; RUNF=$CD/A.lean
F4ME="111 j_me 1"; printf '%s\n' "$F4ME" > "$CD/.f4users"
n() { wc -l < "$TOD/$TID" | tr -d ' '; }
s=$(( $(date +%s) * 1000000000 )); : > "$T/lf.log"
f4_record 1779; chk "$(n)" 1 "no retry in the log: 1 record"
rm -f "$TOD/$TID"; echo "$(date -u +%FT%T).999Z leanfastd: check 3 ($RUNF): retry started: attempt 1, ran" > "$T/lf.log"
f4_record 1779; chk "$(n)" 2 "a retry of our file since start (no .1 log, pipefail): 2 records"
rm -f "$TOD/$TID"; echo "2026-01-01T00:00:00.1Z leanfastd: check 3 ($RUNF): retry started: attempt 1, ran" > "$T/lf.log"
f4_record 1779; chk "$(n)" 1 "a retry before we started: 1 record"
rm -f "$TOD/$TID"; echo "$(date -u +%FT%T).999Z leanfastd: check 3 ($T/c/h2/A.lean): retry started: attempt 1, ran" > "$T/lf.log"
f4_record 1779; chk "$(n)" 1 "another file's retry: 1 record"
rm -f "$TOD/$TID"; echo "$(date -u +%FT%T).999Z leanfastd: check 3 ($T/c/h1/A.lean.x): retry started" > "$T/lf.log"
f4_record 1779; chk "$(n)" 1 "a longer path with ours as prefix: 1 record"
rm -f "$TOD/$TID"; : > "$T/lf.log"; f4_record 1779 2; chk "$(n)" 2 "exit 3 (N=2): 2 records"
rm -f "$TOD/$TID"; echo "$(date -u +%FT%T).999Z leanfastd: check 3 ($RUNF): retry started" > "$T/lf.log"
printf '%s\n' "222 j_other 2" >> "$CD/.f4users"; f4_record 1779; chk "$(n)" 1 "another job signed in to our content dir: 1 record"
printf '%s\n' "$F4ME" > "$CD/.f4users"
rm -f "$TOD/$TID"; ENGINE=stock; f4_record 1779; chk "$(n)" 1 "stock engine: 1 record"; ENGINE=leanfast
rm -f "$TOD/$TID"; F4ME=''; f4_record 1779; chk "$(n)" 1 "could not sign in: 1 record"; F4ME="111 j_me 1"
rm -f "$TOD/$TID"; s=$(( ($(date +%s) * 1000 + 500) * 1000000 )); echo "$(date -u -d @$(date +%s) +%FT%T).100Z leanfastd: check 3 ($RUNF): retry started" > "$T/lf.log"
f4_record 1779; chk "$(n)" 1 "a retry earlier in our start second (ms precision): 1 record"
echo "pass $pass, fail $fail"; (( fail == 0 ))
