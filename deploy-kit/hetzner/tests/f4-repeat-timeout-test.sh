#!/bin/bash
# F4 v2 (repeat timeouts) unit test: the identity and the budget rule, with lts-check's own functions extracted.
# Runs anywhere with bash, git, jq, python3, awk, sha256sum (no root, no Lean). Usage: f4-repeat-timeout-test.sh [lts-check]
set -u
LC=${1:-$(dirname "$0")/../files/srv/lts/bin/lts-check}
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
fn() { awk -v n="$1() {" '$0 == n {p=1} p {print} p && $0 == "}" {exit}' "$LC"; }
for f in prereqs_json f4_tid f4_count; do fn $f > "$T/$f.sh"; [[ -s $T/$f.sh ]] || { echo "FAIL: $f not found"; exit 1; }; source "$T/$f.sh"; done
command -v sha256sum >/dev/null || sha256sum() { shasum -a 256; }
pass=0 fail=0
chk() { if eval "$1"; then pass=$((pass+1)); echo "ok   $2"; else fail=$((fail+1)); echo "FAIL $2"; fi; }
R=$T/repo; git init -q "$R"; G=(git -C "$R" -c user.email=t@t -c user.name=t)
mkdir -p "$R/tools" "$R/statements" "$R/reductions"
echo tool > "$R/tools/check.sh"; echo "S1" > "$R/statements/a.lean"; echo "R1" > "$R/reductions/a.R1.lean"; echo other > "$R/statements/b.lean"
commit() { "${G[@]}" add -A && "${G[@]}" commit -qm "$1"; "${G[@]}" rev-parse HEAD; }
OMA_NL=(git -C "$R")
W=$T/w; mkdir -p "$W"; RUNF=$T/proof.lean; echo "theorem x : True := trivial" > "$RUNF"
P=proofs/a.R1.H1.lean ENGINE=leanfast REL=/opt/leanfast/rel OPTS_ENGINE= LOPTS=()
echo '["OMAReductions.R_a_R1","OMAStatements.S_a"]' > "$W/receipt-imports.json"
TOD=$T/timeouts; mkdir -p "$TOD"
FC_REV=$(printf 'f%.0s' {1..40}); FCM=$T/fcm
trace() { mkdir -p "$FCM/.lake/build/lib/lean/$(dirname "${1//.//}")"; printf '{"depHash":"%s"}' "$2" > "$FCM/.lake/build/lib/lean/${1//.//}.trace"; }
trace OMAReductions.R_a_R1 1111aaaa1111aaaa; trace OMAStatements.S_a 2222bbbb2222bbbb
NOW=1800000000
# one run (in this shell, so NOW advances): RES=refused if F4 refuses, else a timeout is recorded at NOW with budget $1
# (as lts-check does on exit 124) and RES=ran
run() {
  local b=$1 tid; tid=$(f4_tid)
  if [[ $tid =~ ^[0-9a-f]{64}$ ]] && (( $(f4_count "$TOD/$tid" "$b" "$NOW") >= 2 )); then RES=refused; NOW=$((NOW + 60)); return; fi
  [[ -n $tid ]] && echo "$NOW $b" >> "$TOD/$tid"; NOW=$((NOW + 1800)); RES=ran
}
# 1. same file, statements/reductions trees change between runs (other files land), prereqs unchanged -> 3rd refused
SNAPC=$(commit c1); run 1779; r1=$RES
echo more > "$R/statements/c.lean"; SNAPC=$(commit c2); run 1779; r2=$RES
echo more2 > "$R/reductions/d.R1.lean"; SNAPC=$(commit c3); run 1779; r3=$RES
chk '[[ $r1 == ran && $r2 == ran && $r3 == refused ]]' "unrelated trees move, same prereqs: 3rd run refused ($r1 $r2 $r3)"
# 2. a changed prerequisite blob is a new input: not refused
echo "R1 changed" > "$R/reductions/a.R1.lean"; SNAPC=$(commit c4); run 1779; r4=$RES
chk '[[ $r4 == ran ]]' "changed prereq blob: not refused ($r4)"
# 3. budget tolerance: records at 1777 and 1778, a run at 1779 is refused; records far below 90% do not count
rm -f "$TOD"/*; tid=$(f4_tid); printf '%s 1777\n%s 1778\n' $((NOW-100)) $((NOW-50)) > "$TOD/$tid"; run 1779; r5=$RES
chk '[[ $r5 == refused ]]' "budget 1779 vs records 1777/1778: refused ($r5)"
rm -f "$TOD"/*; tid=$(f4_tid); printf '%s 1500\n%s 1500\n' $((NOW-100)) $((NOW-50)) > "$TOD/$tid"; run 1779; r6=$RES
chk '[[ $r6 == ran ]]' "records at 1500 (< 90% of 1779) do not count ($r6)"
rm -f "$TOD"/*; tid=$(f4_tid); printf '%s 1779\n%s 1779\n' $((NOW-21700)) $((NOW-50)) > "$TOD/$tid"; run 1779; r7=$RES
chk '[[ $r7 == ran ]]' "a record older than 6 h does not count ($r7)"
# 4. prereqs null (unresolvable import) never refuses and writes no record
rm -f "$TOD"/*; echo '["OMAStatements.S_missing"]' > "$W/receipt-imports.json"
chk '[[ -z $(f4_tid) ]]' "prereqs null: no identity"
run 1779; r8=$RES; run 1779; r9=$RES; run 1779; r10=$RES
chk '[[ $r8$r9$r10 == ranranran && -z $(ls "$TOD") ]]' "prereqs null: never refused, no record ($r8 $r9 $r10)"
echo null > "$W/receipt-imports.json"; chk '[[ -z $(f4_tid) ]]' "imports null (unparsed header): no identity"
# 5. other identity parts still count: path, file bytes, engine
echo '["OMAReductions.R_a_R1","OMAStatements.S_a"]' > "$W/receipt-imports.json"
a=$(f4_tid); P=proofs/other.lean; b=$(f4_tid); P=proofs/a.R1.H1.lean
echo "theorem y : True := trivial" > "$RUNF"; c=$(f4_tid); ENGINE=stock; d=$(f4_tid); ENGINE=leanfast
echo '[]' > "$W/receipt-imports.json"; e=$(f4_tid)
chk '[[ $a != "$b" && $a != "$c" && $c != "$d" && $e =~ ^[0-9a-f]{64}$ ]]' "path, bytes and engine change the identity; no OMA imports still gets one"
# 6. (v3) a tools/ change is NOT a new input: the Lean run does not depend on main's tools/
echo '["OMAReductions.R_a_R1","OMAStatements.S_a"]' > "$W/receipt-imports.json"; f=$(f4_tid); echo tool2 > "$R/tools/check.sh"; SNAPC=$(commit c5); g=$(f4_tid)
chk '[[ $f == "$g" ]]' "tools/ change: same identity (v3)"
# 7. transitive change: a prereq's own blob is unchanged but something it imports changed (Lake depHash) -> new input
echo '["OMAReductions.R_a_R1","OMAStatements.S_a"]' > "$W/receipt-imports.json"; h=$(f4_tid); trace OMAReductions.R_a_R1 3333cccc3333cccc; i=$(f4_tid)
chk '[[ $h != "$i" ]]' "prereq depHash change (transitive import changed): new identity"
rm "$FCM/.lake/build/lib/lean/OMAStatements/S_a.trace"; chk '[[ -z $(f4_tid) ]]' "a prereq without a trace: no identity"
trace OMAStatements.S_a 2222bbbb2222bbbb
# 8. formal-conjectures commit is part of the identity; a bad FC_REV gives none
j=$(f4_tid); FC_REV=$(printf 'e%.0s' {1..40}); k=$(f4_tid); FC_REV=bad; l=$(f4_tid); FC_REV=$(printf 'f%.0s' {1..40})
chk '[[ $j != "$k" && -z $l ]]' "FC commit changes the identity; an invalid one gives none"
# 9. junk record lines and future timestamps do not count
rm -f "$TOD"/*; tid=$(f4_tid)
printf '%s 1779 extra
%s 1779
abc 1779
%s 17x9
%s 1779
' $((NOW-100)) $((NOW+5000)) $((NOW-90)) $((NOW-80)) > "$TOD/$tid"
chk '(( $(f4_count "$TOD/$tid" 1779 "$NOW") == 1 ))' "junk lines / future time / extra field not counted"
# 10. the production block uses these functions and the unchanged refusal text
chk 'grep -q "TID=\$(f4_tid)" "$LC" && grep -q "TON=\$(f4_count \"\$TOD/\$TID\" \"\$TIMEOUT\" \"\$(date +%s)\")" "$LC" && grep -q "timeout (repeat: \$TON earlier timeouts on this input within 6 h)" "$LC"' "production F4 block calls f4_tid/f4_count, refusal text unchanged"
echo "$pass passed, $fail failed"; (( fail == 0 ))
