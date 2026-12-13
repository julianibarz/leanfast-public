#!/bin/bash
# Where a statement check spends its time outside Lean and lint, with main's real file counts (stub Lean/lint, as
# run.sh; run run.sh once first): bash timing.sh /path/to/lts-check [N]
# main's statements/ (38674 files) and reductions/ (23075) are put in the legacy omamain for the run, then removed.
# Prints each run's timing fields (ms) and their medians; checks that every phase is reported.
# shellcheck disable=SC2012,SC2015,SC2086  # ls on known names; A && pass || fail; test paths have no spaces
set -u
CK=$1 N=${2:-5}; H=/tmp/ltsh; export PATH=$H/pbin:$PATH
OM=/srv/lts/omamain
[ -L /srv/lts/fcmain ] && { echo "legacy layout expected (run.sh's fake tree)" >&2; exit 2; }
cleanup() { find $OM/statements -name 'tst_*.lean' -delete; find $OM/reductions -name 'tst_*.lean' -delete; rm -rf /srv/lts/lintfarm; }
trap cleanup EXIT
seq 1 38674 | sed "s|.*|$OM/statements/tst_&.lean|" | xargs touch
seq 1 23075 | sed "s|.*|$OM/reductions/tst_&.lean|" | xargs touch
echo "statements: $(ls $OM/statements | wc -l) files, reductions: $(ls $OM/reductions | wc -l)"
F='[.total_ms, .pin_ms, .prep_ms, .shortest_ms, .stage_ms, .lint_ms, .setup_ms, .lean_ms, .cache_ms, .post_ms] | @tsv'
pass=0 fail=0
printf 'total\tpin\tprep\tshortest\tstage\tlint\tsetup\tlean\tcache\tpost\twall\n' > $H/timing.tsv
for i in $(seq 1 "$N"); do
  id=$(printf 'j_%024x' $((900000 + i)))
  s=$(date +%s%N)
  OUT=$(printf 'import Mathlib\nnamespace OMA.S -- STMT SORRY %s\nend OMA.S' "$i" | "$CK" "{\"job_id\":\"$id\",\"path\":\"statements/tst_new$i.lean\"}")
  w=$(( ($(date +%s%N) - s) / 1000000 ))
  jq -e '.verdict == "accepted"' <<< "$OUT" >/dev/null && pass=$((pass+1)) || { fail=$((fail+1)); echo "FAIL: $OUT"; }
  echo "$(jq -r "$F" <<< "$OUT")	$w" >> $H/timing.tsv
done
cat $H/timing.tsv
python3 -I - $H/timing.tsv <<'EOF'
import statistics, sys
rows = [l.split("\t") for l in open(sys.argv[1]).read().split("\n") if l]
head, data = rows[0], rows[1:]
print("median  " + "  ".join("%s=%s" % (h, statistics.median(int(r[i]) for r in data)) for i, h in enumerate(head)))
EOF
echo "PASS $pass FAIL $fail"
