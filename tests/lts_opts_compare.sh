#!/usr/bin/env bash
# Compares leanfast `lean -D...` with stock Lean on merged statements and reductions (check.sh's options),
# on a checking machine set up with (/srv/lts/fcmain, /srv/lts/omamain, a leanfastd of REL running).
#   tests/lts_opts_compare.sh REL N_STATEMENTS N_REDUCTIONS N_PROOFS OUTDIR
# For each sampled file: the file as merged, and a copy with one auto-bound variable added (must be rejected by
# both). Proofs are checked without options (regression). Output: OUTDIR/results.tsv
# (kind file variant stock_rc lf_rc same stock_ms lf_ms) and a summary line.
set -uo pipefail
REL=${1:?release dir}; NS=${2:-200}; NR=${3:-200}; NP=${4:-100}; OUT=${5:-/tmp/lts-opts-compare}
FCM=/srv/lts/fcmain; OM=/srv/lts/omamain
STOCK=${STOCK_LEAN:-/mnt/oma/elan/toolchains/leanprover--lean4---v4.33.1/bin/lean}
LEAN_PATH=$(cat /srv/lts/lean_path_fcmain); export LEAN_PATH
export LEANFAST_LOCAL=${LEANFAST_LOCAL:-/var/lib/leanfast/config} LEANFAST_SOCKET=${LEANFAST_SOCKET:-/run/leanfast/leanfastd.sock}
OPTS=(-DautoImplicit=false -DrelaxedAutoImplicit=false)
mkdir -p "$OUT/files"; : > "$OUT/results.tsv"
pick() { ls "$OM/$1"/*.lean | shuf -n "$2" --random-source=<(yes 20261205); }
run() { # kind file variant opts...
  local kind=$1 f=$2 v=$3; shift 3
  local mods; mods=$(sed -nE 's/^[[:space:]]*import[[:space:]]+//p' "$f" | tr ' ' '\n' | grep -E '^(OMAStatements|OMAReductions|FormalConjectures)\.' | sort -u)
  if [ -n "$mods" ]; then (cd "$FCM" && flock /srv/lts/fcmain.lock timeout 1200 lake build $mods >/dev/null 2>&1) || { printf '%s\t%s\t%s\tbuild-failed\n' "$kind" "$f" "$v" >> "$OUT/results.tsv"; return; }; fi
  local s0 s1 l1 src lrc
  s0=$(date +%s%N); (cd "$FCM" && ulimit -v 6291456 && timeout 1800 "$STOCK" "$@" "$f") > "$OUT/s.out" 2>&1; src=$?; s1=$(date +%s%N)
  (cd "$FCM" && timeout 1800 "$REL/bin/lean" "$@" "$f") > "$OUT/l.out" 2>&1; lrc=$?; l1=$(date +%s%N)
  local same=0; cmp -s "$OUT/s.out" "$OUT/l.out" && [ $src = $lrc ] && same=1
  [ $same = 1 ] || { mkdir -p "$OUT/diff"; n=$(basename "$f" .lean).$v; cp "$f" "$OUT/diff/$n.lean"; cp "$OUT/s.out" "$OUT/diff/$n.stock"; cp "$OUT/l.out" "$OUT/diff/$n.lf"; }
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$kind" "$f" "$v" $src $lrc $same $(( (s1-s0)/1000000 )) $(( (l1-s1)/1000000 )) >> "$OUT/results.tsv"
}
mutate() { # a def with an auto-bound variable, appended
  { cat "$1"; printf '\ndef lfOptsProbe (h : kLfProbe = kLfProbe) : True := trivial\n'; } > "$2"
}
for kind in statements reductions; do
  n=$NS; [ $kind = reductions ] && n=$NR
  for f in $(pick $kind "$n"); do
    b=$(basename "$f"); cp "$f" "$OUT/files/$b"
    run $kind "$OUT/files/$b" merged "${OPTS[@]}"
    mutate "$f" "$OUT/files/m.$b"; run $kind "$OUT/files/m.$b" autobound "${OPTS[@]}"
  done
done
for f in $(pick proofs "$NP"); do b=$(basename "$f"); cp "$f" "$OUT/files/$b"; run proofs "$OUT/files/$b" merged; done
awk -F'\t' '{n[$1" "$3]++; if ($6==1) s[$1" "$3]++; if ($4==1) r[$1" "$3]++} END {for (k in n) printf "%s: %d files, %d identical (stdout+exit), stock rejected %d\n", k, n[k], s[k], r[k]}' "$OUT/results.tsv" | sort | tee "$OUT/summary.txt"
