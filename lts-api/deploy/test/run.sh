#!/bin/bash
# stub end-to-end of lts-check: run.sh CHECK_SCRIPT
# Expects the fake /srv/lts tree, /opt/leanfast/<rel>, /mnt/oma/elan/bin/lake stub and /tmp/ltsh/{pbin,stubs}
# (sudo/bwrap.stub -> pbin/; prooflen.py, oma_audit.lean, check.sh: main's real files in stubs/). lean.stub and
# lint.stub.py are installed from this dir (stubs/lean, stubs/lint.py). Usage: bash run.sh /path/to/lts-check
# SNAP=1: the same checks on the snapshot layout (/srv/lts/fcmain and omamain symlinks into /srv/lts/snap/<commit>,
# one snapshot per commit the tests switch to; the legacy dirs are set aside and put back at the end); every verdict
# must then say env_pinned: true (false in the legacy layout).
# STATE=1 (implies SNAP=1): the same in lts's state dir /srv/lts/state (snap/, the flip links, work/, fcwant/,
# audit.key), as lts-state-migrate leaves it; removed at the end.
# shellcheck disable=SC2010,SC2015,SC2034,SC2086  # test idioms: ls|grep on known names, A && pass || fail, vars used inside eval strings
CK=$1; H=/tmp/ltsh; export PATH=$H/pbin:$PATH
TD=$(dirname "$(readlink -f "$0")")
cp "$TD/lean.stub" $H/stubs/lean; cp "$TD/lint.stub.py" $H/stubs/lint.py; chmod +x $H/stubs/lean
A=5c03c8e071dd112065a6b8681a82d1e882cea13c B=0ffd01c6c410488cb3931add48a6fd22b44e56c1
SR=/srv/lts; [ "${STATE:-0}" = 1 ] && { SR=/srv/lts/state; SNAP=1; }
FCM=$SR/fcmain; L=$FCM/.lake/build/lib/lean
PIN=false; [ "${SNAP:-0}" = 1 ] && PIN=true
# the environment the next checks see: main at commit $1 (legacy: .oma-main; snapshots: flip to snapshot $1)
{ echo "#!/bin/bash"; echo "SR=$SR"; cat <<'EOS'
c=$1
if [ -d $SR/snap ]; then
  s=$SR/snap/$c
  if [ ! -e $s/.lts/ready ]; then
    rm -rf $s; mkdir -p $s/.lts $s/.lake; cp -a /srv/lts/fcmain.legacy-test/OMAStatements $s/; cp -a /srv/lts/omamain.legacy-test $s/.oma
    echo $c > $s/.oma-main; : > $s/.lts/use.lock; : > $s/.lts/build.lock; : > $s/.lts/ready
  fi
  ln -sfn $s $SR/.fcmain.new && mv -Tf $SR/.fcmain.new $SR/fcmain
  ln -sfn $s/.oma $SR/.omamain.new && mv -Tf $SR/.omamain.new $SR/omamain
else
  echo $c > $SR/fcmain/.oma-main
fi
EOS
} > $H/setenv
# lts-check's lts-fcsync: main's commit becomes the environment (sync.busy: lock busy; sync.noop: nothing new)
cat > /srv/lts/bin/lts-fcsync <<'EOS'
#!/bin/bash
echo "sync wait=$LTS_FCSYNC_LOCK_WAIT need=${LTS_FCSYNC_NEED:-}" >> /tmp/ltsh/sync.log
[ -e /tmp/ltsh/sync.busy ] && exit 75
[ -e /tmp/ltsh/sync.noop ] && exit 0
/tmp/ltsh/setenv "$(git -C /srv/lts/oma.git rev-parse refs/heads/main)"
EOS
chmod +x $H/setenv /srv/lts/bin/lts-fcsync
OMD=/srv/lts/omamain
# two statements on main (on disk only), for lint's link farm of the file's own dir
[ -L /srv/lts/omamain ] || { echo 'def a := 1' > /srv/lts/omamain/statements/zmain_a.lean; echo 'def b := 2' > /srv/lts/omamain/statements/zmain_b.lean; }
if [ "$PIN" = true ]; then
  if [ ! -L /srv/lts/fcmain ]; then mv -T /srv/lts/fcmain /srv/lts/fcmain.legacy-test; mv -T /srv/lts/omamain /srv/lts/omamain.legacy-test; fi
  rm -rf $SR/snap; mkdir -p $SR/snap $SR/work $SR/fcwant; OMD=/srv/lts/omamain.legacy-test
  # shellcheck disable=SC2064
  trap "rm -f $SR/fcmain $SR/omamain; mv -T /srv/lts/fcmain.legacy-test /srv/lts/fcmain; mv -T /srv/lts/omamain.legacy-test /srv/lts/omamain; rm -rf $SR/snap; [ $SR = /srv/lts ] || rm -rf $SR; git -C /srv/lts/oma.git update-ref refs/heads/main $B" EXIT
  $H/setenv $A
else
  # shellcheck disable=SC2064
  trap "git -C /srv/lts/oma.git update-ref refs/heads/main $B" EXIT
fi
n=0; pass=0; fail=0
# stubs: lean (leanfast client and stock), main's lint (stub) and main's real prooflen.py, oma_audit.lean, check.sh
REL=$(cat /srv/lts/leanfast_rel); cp $H/stubs/lean "$REL/bin/lean"; mkdir -p /mnt/oma/elan/toolchains/leanprover--lean4---v4.33.1/bin
cp $H/stubs/lean /mnt/oma/elan/toolchains/leanprover--lean4---v4.33.1/bin/lean
for f in lint.py prooflen.py oma_audit.lean check.sh; do cp $H/stubs/$f $OMD/tools/$f; done
rm -f $H/lean.seen /srv/lts/parity_checksh $SR/audit.key /srv/lts/audit.key /srv/lts/audit_allow_bare; mkdir -p /var/lib/leanfast/state/store/verdicts
# main commit C (child of B) with a proof and a statement on main, for the shortest-proof / already-on-main rule
OLDPROOF=$'import Mathlib\ntheorem OMA.solution : type_of% @Foo.bar := by\n  -- a comment that does not count\n  have h1 := 1\n  have h2 := 2\n  have h3 := 3\n  have h4 := 4\n  exact trivial\n'
G=(git -C /srv/lts/oma.git)
C=$("${G[@]}" rev-parse -q --verify refs/heads/withproof) || {
  pb=$(printf '%s' "$OLDPROOF" | "${G[@]}" hash-object -w --stdin); sb=$(printf 'x' | "${G[@]}" hash-object -w --stdin)
  pt=$(printf '100644 blob %s\tpshort.lean\n' "$pb" | "${G[@]}" mktree); st=$(printf '100644 blob %s\tson.lean\n' "$sb" | "${G[@]}" mktree)
  rt=$(printf '040000 tree %s\tproofs\n040000 tree %s\tstatements\n' "$pt" "$st" | "${G[@]}" mktree)
  C=$(GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=a@b GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=a@b "${G[@]}" -c commit.gpgsign=false commit-tree "$rt" -p $B -m C)
  "${G[@]}" update-ref refs/heads/withproof "$C"; }
reset() { "${G[@]}" update-ref refs/heads/main $B; $H/setenv $A; rm -f $H/sync.busy $H/sync.noop $H/lake.slow $H/lake.log $H/sync.log $SR/fcwant/j_*; }
jid() { printf 'j_%024x' $((n)); }
run() {  # run NAME META_EXTRA FILE_CONTENT [PATH] -> sets OUT, T
  n=$((n+1)); local id; id=$(jid); local s; s=$(date +%s)
  OUT=$(printf '%s' "$3" | "$CK" "{\"job_id\":\"$id\",\"path\":\"${4:-proofs/p$n.lean}\"$2}"); T=$(( $(date +%s) - s ))
  echo "== $1 (${T}s): $OUT"
  if jq -e ".env_pinned == ${PINX:-$PIN}" <<< "$OUT" >/dev/null; then pass=$((pass+1)); else fail=$((fail+1)); echo "   FAIL: env_pinned is not ${PINX:-$PIN}"; fi
  LEFT=$(ls -A $SR/work | grep -vE '^(c|j_e{24}|j_f{24})$'; ls -A $SR/work/c 2>/dev/null)
}
ok() { if jq -e "$1" <<< "$OUT" >/dev/null; then pass=$((pass+1)); else fail=$((fail+1)); echo "   FAIL: $1"; fi; }
chk() { if eval "$1"; then pass=$((pass+1)); else fail=$((fail+1)); echo "   FAIL: $2"; fi; }
nolef() { if [ -z "$LEFT" ]; then pass=$((pass+1)); else fail=$((fail+1)); echo "   FAIL: left in work: $LEFT"; fi; }

reset; rm -rf $FCM/.lake/build
run accepted '' 'theorem t : True := trivial'
ok '.verdict=="accepted" and .env_commit=="'$A'" and .lint_commit=="'$A'" and .build=="none" and .build_ms==0 and (.lean_ms|type)=="number" and .cache=="miss" and (.snapshot_commit|not)'; nolef
# timings (ms) for every phase the check went through
ok '([.total_ms, .pin_ms, .prep_ms, .shortest_ms, .stage_ms, .lint_ms, .setup_ms, .lean_ms, .cache_ms, .post_ms] | all(type == "number" and . >= 0)) and .total_ms >= .lean_ms and (.sync_ms|not)'
run accepted-again-cache '' 'theorem t : True := trivial'
ok '.verdict=="accepted"'; nolef
run rejected '' $'theorem t : True := by\n  exact\nLEANERR'
ok '.verdict=="rejected" and .env_commit=="'$A'"'; nolef
# texts over 128 KB (one argument's limit): Lean's log, lint's errors, the axioms; a NUL and invalid UTF-8 in the log
run big-log '' $'theorem t : True := by\n  exact\nLEANBIG'
ok '.verdict=="rejected" and .reason=="does not compile" and (.log|length) > 18000 and (.log|length) <= 20000 and (.log|test("bytes elided")) and (.log|endswith("x"))'; nolef
run log-bytes '' $'theorem t : True := by\n  exact\nLEANBYTES'
ok '.verdict=="rejected" and .reason=="does not compile" and (.log|test("odd  ?bytes \ufffd\ufffd here"))'; nolef
run lint-many '' 'LINTMANY'
ok '.verdict=="rejected" and .failed_check=="lint" and (.lint_errors|length)==3000 and (.reason|length) > 200000 and (.reason|startswith("lint: error 0000: y"))'; nolef
run axioms-many '' 'theorem t : True := trivial -- AXMANY'
ok '.verdict=="rejected" and (.reason|startswith("uses forbidden axioms: OMA.ax00000, OMA.ax00001")) and (.axioms|length)==12000 and (.reason|length) > 128000'; nolef
# r5: an answer over the gateway's 4 MiB output limit lost its verdict: reason, lint_errors and axioms are capped
# (cut with a marker), the verdict kept
run lint-huge '' 'LINTHUGE'
ok '.verdict=="rejected" and .failed_check=="lint" and .lint_rejected and (.lint_errors|length) > 1000 and (.lint_errors|length) < 40000 and (.lint_errors[-1]|test("^… \\[truncated: [0-9]+ more\\]$")) and (.reason|startswith("lint: error 00000: z")) and (.reason|test("… \\[truncated: [0-9]+ more characters\\]$"))'
chk "[ \$(printf '%s\n' \"\$OUT\" | wc -c) -lt 4194304 ]" "lint-huge: the answer is under 4 MiB ($(printf '%s\n' "$OUT" | wc -c) bytes)"; nolef
run axioms-huge '' 'theorem t : True := trivial -- AXHUGE'
ok '.verdict=="rejected" and .failed_check=="axioms" and (.reason|startswith("uses forbidden axioms: OMA.ax000000, OMA.ax000001")) and (.reason|test("truncated: [0-9]+ more characters\\]$")) and (.axioms|length) < 300000 and (.axioms[-1]|test("^… \\[truncated: [0-9]+ more\\]$"))'
chk "[ \$(printf '%s\n' \"\$OUT\" | wc -c) -lt 4194304 ]" "axioms-huge: the answer is under 4 MiB ($(printf '%s\n' "$OUT" | wc -c) bytes)"; nolef
# r5: lts-kill (SIGKILL, so no EXIT trap in lts-check) removes the job's content-addressed copy work/c/<sha256> too,
# unless another job with the same file holds its lock (then that job's exit removes it)
killjob() {  # killjob: start a check that stays in Lean, wait for its content-addressed copy; KID, KH, KBG
  n=$((n+1)); KID=$(jid)
  printf '%s' $'theorem t : True := trivial -- LEANSLOW' | "$CK" "{\"job_id\":\"$KID\",\"path\":\"proofs/killed.lean\"}" > /dev/null 2>&1 &
  KBG=$!; KH=''
  for _ in $(seq 100); do KH=$(cat $SR/work/$KID/cd 2>/dev/null); [ -n "$KH" ] && [ -s $SR/work/c/$KH/killed.lean ] && break; sleep 0.1; done; }
KILL=$(dirname "$CK")/lts-kill
killjob; exec 7<"$SR/work/c/$KH.lock"; flock -s 7   # another job with the same file
bash "$KILL" $KID; wait $KBG 2>/dev/null
chk "[ -n \"$KH\" ] && [ ! -e $SR/work/$KID ] && [ -s $SR/work/c/$KH/killed.lean ]" "lts-kill: work dir gone; the copy another job holds stays"
exec 7<&-
killjob; bash "$KILL" $KID; wait $KBG 2>/dev/null
chk "[ -n \"$KH\" ] && [ ! -e $SR/work/$KID ] && [ ! -e $SR/work/c/$KH ] && [ ! -e $SR/work/c/$KH.lock ]" "lts-kill: the killed job's work dir and content-addressed copy are gone ($(ls -A $SR/work/c 2>/dev/null | tr '\n' ' '))"
LEFT=$(ls -A $SR/work | grep -vE '^(c|j_e{24}|j_f{24})$'; ls -A $SR/work/c 2>/dev/null); nolef
# lint: a refusal is check.sh's rejection (its wording: "lint: " + the errors joined by "; "); a crash is a fault
run lint-refused '' 'LINTBAD'
ok '.verdict=="rejected" and .reason=="lint: bad thing" and .failed_check=="lint" and .lint_rejected and .lint_errors==["bad thing"] and .checks==["shortest","lint"] and .type=="proof" and .env_commit=="'$A'" and (.prep_ms|type)=="number" and (.lint_ms|type)=="number"'; nolef
run lint-refused-two '' 'LINTBAD LINTBAD2'
ok '.verdict=="rejected" and .reason=="lint: bad thing; forbidden: '"'"'#eval'"'"'" and (.lint_errors|length)==2'; nolef
run lint-crash '' 'LINTCRASH'
ok '.verdict=="fault" and (.reason|startswith("lint: crashed")) and (.lint_rejected|not) and (.total_ms|type)=="number"'; nolef
run lint-odd '' 'LINTODD'
ok '.verdict=="fault" and (.reason|startswith("lint: inconsistent"))'; nolef
run too-big '' "$(head -c 2097153 /dev/zero | tr '\0' a)"
ok '.verdict=="fault" and .reason=="file larger than 2 MiB" and .env_commit=="'$A'"'; nolef
run two-mib-ok '' "$(head -c 2097152 /dev/zero | tr '\0' a)"
ok '.verdict=="accepted"'; nolef
# imports: first a lake build (with the union of another waiting job's modules), then the fast path
# (a waiting job is one whose lts-check is alive: its work dir's pid; lts-check sweeps the others' want files)
mkdir -p $SR/work/j_ffffffffffffffffffffffff $SR/work/j_eeeeeeeeeeeeeeeeeeeeeeee
echo $$ > $SR/work/j_ffffffffffffffffffffffff/pid; echo $$ > $SR/work/j_eeeeeeeeeeeeeeeeeeeeeeee/pid
printf '@%s\nOMAStatements.S_z\n' "$(readlink -f $FCM)" > $SR/fcwant/j_ffffffffffffffffffffffff
# another workspace's want (an older snapshot): not in this union
printf '@%s/snap/%s\nOMAStatements.S_w\n' $SR $B > $SR/fcwant/j_eeeeeeeeeeeeeeeeeeeeeeee
run import-build '' $'import OMAStatements.S_x\r\nimport FormalConjectures.ErdosProblems.«1088»\ntheorem t : True := trivial'
ok '.verdict=="accepted" and .build=="lake" and .build_ms>=0'; nolef
echo "   lake: $(tr '\n' '|' < $H/lake.log)"
grep -q 'S_z' $H/lake.log && grep -q 'S_x' $H/lake.log && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: no union build"; }
if [ "$PIN" = true ]; then ! grep -q 'S_w' $H/lake.log && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: union took another snapshot's want"; }; fi
[ -s $L/FormalConjectures/ErdosProblems/1088.trace ] && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: «» module not built"; }
rm -f $H/lake.log $SR/fcwant/j_*; rm -rf $SR/work/j_ffffffffffffffffffffffff $SR/work/j_eeeeeeeeeeeeeeeeeeeeeeee
run import-fast-path '' $'import OMAStatements.S_x\nimport FormalConjectures.ErdosProblems.«1088»\ntheorem t : True := trivial'
ok '.verdict=="accepted" and .build=="skipped"'; nolef
[ ! -e $H/lake.log ] && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: lake ran on the fast path"; }
run missing-module '' $'import OMAStatements.S_nope\ntheorem t : True := trivial'
ok '.verdict=="fault" and (.reason|test("not on lefttosolve2"))'; nolef
reset
# oma_commit. E: child of B adding statements/se.lean (main moves to E where a sync must bring it); F: child of A
# with A's trees, not on main
E=$("${G[@]}" rev-parse -q --verify refs/heads/withstmt) || {
  sb=$(printf 'def S_se : Nat := 1' | "${G[@]}" hash-object -w --stdin); st=$(printf '100644 blob %s\tse.lean\n' "$sb" | "${G[@]}" mktree)
  rt=$(printf '040000 tree %s\tstatements\n' "$st" | "${G[@]}" mktree)
  E=$(GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=a@b GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=a@b "${G[@]}" -c commit.gpgsign=false commit-tree "$rt" -p $B -m E)
  "${G[@]}" update-ref refs/heads/withstmt "$E"; }
F=$("${G[@]}" rev-parse -q --verify refs/heads/sidebranch) || {
  F=$(GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=a@b GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=a@b "${G[@]}" -c commit.gpgsign=false commit-tree "$A^{tree}" -p $A -m F)
  "${G[@]}" update-ref refs/heads/sidebranch "$F"; }
run oma-equal ',"oma_commit":"'$A'"' 'theorem t : True := trivial'
ok '.verdict=="accepted" and .env_commit=="'$A'"'; nolef
[ ! -s $H/sync.log ] && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: synced for an equal commit"; }
$H/setenv $B
run oma-older-than-ours ',"oma_commit":"'${A:0:12}'"' 'theorem t : True := trivial'
ok '.verdict=="accepted" and .env_commit=="'$B'"'; nolef
reset
# B is ahead of A with A's trees: pinned, the check runs on A's snapshot as B (no sync); legacy: a sync
run oma-ahead-same-trees ',"oma_commit":"'${B^^}'"' 'theorem t : True := trivial'
if [ "$PIN" = true ]; then
  ok '.verdict=="accepted" and .env_commit=="'$B'" and .lint_commit=="'$B'" and .snapshot_commit=="'$A'" and (.sync_ms|not)'; nolef
  [ ! -s $H/sync.log ] && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: synced for a commit with the snapshot's trees"; }
else
  ok '.verdict=="accepted" and .env_commit=="'$B'" and (.snapshot_commit|not) and .sync_runs==1'; nolef
fi
reset; "${G[@]}" update-ref refs/heads/main $E
run oma-ahead-sync-fixes ',"oma_commit":"'${E^^}'","timeout_s":300' 'theorem t : True := trivial'
ok '.verdict=="accepted" and .env_commit=="'$E'" and (.snapshot_commit|not) and .sync_runs==1 and (.sync_ms|type)=="number"'; nolef
chk_need=$(cat $H/sync.log); echo "   sync: $chk_need"
[[ $chk_need == *"need=${E}"* ]] && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: lts-fcsync not told the commit"; }
reset; "${G[@]}" update-ref refs/heads/main $E; touch $H/sync.noop
run oma-behind ',"oma_commit":"'$E'"' 'theorem t : True := trivial'
ok '.verdict=="fault" and .reason=="server: main checkout is behind oma_commit '$E'" and .env_commit=="'$A'"'; nolef
reset; "${G[@]}" update-ref refs/heads/main $E; touch $H/sync.busy
run oma-behind-busy ',"oma_commit":"'$E'"' 'theorem t : True := trivial'
ok '.verdict=="fault" and .reason=="server: main checkout is behind oma_commit '$E' (sync busy)"'; nolef
reset
# same trees but not on main: never run as that commit
run oma-not-on-main ',"oma_commit":"'$F'"' 'theorem t : True := trivial'
ok '.verdict=="fault" and .reason=="server: main checkout is behind oma_commit '$F'"'; nolef
reset
run oma-unknown ',"oma_commit":"deadbeefdeadbeef"' 'theorem t : True := trivial'
ok '.verdict=="fault" and (.reason|startswith("server: main checkout is behind oma_commit deadbeefdeadbeef"))'; nolef
run oma-bad ',"oma_commit":"main; rm -rf /"' 'theorem t : True := trivial'
ok '.verdict=="fault" and (.reason|startswith("bad oma_commit"))'; nolef
# ---- parity with tools/check.sh: shortest / already-on-main, guard, axiom audit, forgery ----
reset
P1=$'import Mathlib\ntheorem OMA.solution : type_of% @Foo.bar := trivial'
run audit-ok '' "$P1"
ok '.verdict=="accepted" and .reason=="kernel accepted; axioms within propext, Classical.choice, Quot.sound" and .checks==["shortest","lint","compile","guard","axioms"] and .axioms==["Classical.choice","Quot.sound","propext"] and .parity=="unpinned" and (.checker_sha256|length)==64'; nolef
chk "tail -n 3 $H/last.lean | head -1 | grep -qxF 'example : type_of% @_root_.Foo.bar := _root_.OMA.solution'" "guard line as check.sh writes it"
chk "tail -n 2 $H/last.lean | head -1 | grep -qE '^#print \"OMA_AUDIT_[0-9a-f]{32}\"\$'" "marker line"
chk "tail -n 1 $H/last.lean | grep -qxF '#print axioms _root_.OMA.solution'" "audit line"
chk "[ \"\$(stat -c %a $SR/audit.key)\" = 600 ] && [ ! -e /srv/lts/audit.key -o $SR = /srv/lts ]" "audit key is private, in the state dir"
M1=$(tail -n 2 $H/last.lean | head -1)
run audit-ok-same-bytes '' "$P1" "proofs/p$n.lean"
ok '.verdict=="accepted" and .cache=="hit"'; nolef
chk "[ \"\$(tail -n 2 $H/last.lean | head -1)\" = \"\$M1\" ]" "same file, same marker (cache stays usable)"
run audit-ok-other-file '' "$P1 "
chk "[ \"\$(tail -n 2 $H/last.lean | head -1)\" != \"\$M1\" ]" "other bytes, other marker"
run audit-none '' "$P1 -- AXNONE"
ok '.verdict=="accepted" and (.axioms|not)'; nolef
run audit-wrapped '' "$P1 -- AXLONG"
ok '.verdict=="accepted" and .axioms==["Classical.choice","Quot.sound","propext"]'; nolef
run audit-pos-info '' "$P1 -- STUBINFO"
ok '.verdict=="accepted" and .audit_output=="positioned"'; nolef
# bare reports (Lean 4.33.1 prints information messages without position): read only right after the marker
run audit-bare '' "$P1 -- STUBBARE"
ok '.verdict=="accepted" and .audit_output=="bare" and .axioms==["Classical.choice","Quot.sound","propext"]'; nolef
[ ! -e /srv/lts/audit_allow_bare ] && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: audit_allow_bare exists"; }
run audit-bare-sorry '' "$P1 -- STUBBARE SORRY"
ok '.verdict=="rejected" and .reason=="uses forbidden axioms: sorryAx" and .audit_output=="bare"'; nolef
run audit-bare-none '' "$P1 -- STUBBARE AXNONE"
ok '.verdict=="accepted" and (.axioms|not)'; nolef
run audit-bare-wrapped '' "$P1 -- STUBBARE AXLONG"
ok '.verdict=="accepted" and .axioms==["Classical.choice","Quot.sound","propext"]'; nolef
run audit-bare-custom '' "$P1 -- STUBBARE AXCUSTOM"
ok '.verdict=="rejected" and .reason=="uses forbidden axioms: OMA.myAxiom"'; nolef
run audit-bare-forged-before '' "$P1 -- STUBBARE FORGE_BEFORE SORRY"
ok '.verdict=="rejected" and .reason=="uses forbidden axioms: sorryAx"'; nolef
run audit-bare-forged-before-ok '' "$P1 -- STUBBARE FORGE_BEFORE"
ok '.verdict=="accepted"'; nolef
run audit-bare-forged-nonce '' "$P1 -- STUBBARE FORGE_NONCE SWALLOW"
ok '.verdict=="rejected" and .reason=="no axiom report for OMA.solution"'; nolef
run audit-bare-forged-after '' "$P1 -- STUBBARE FORGE_AFTER SORRY"
ok '.verdict=="rejected" and .reason=="no axiom report for OMA.solution"'; nolef
# (the real report suppressed and a fake one printed by the audit command itself, which needs an elaborator lint
# refuses: indistinguishable in bare text, as it is in check.sh's JSON, where it carries the audit command's position)
run audit-bare-forged-after-swallowed '' "$P1 -- STUBBARE FORGE_AFTER SWALLOW"
ok '.verdict=="accepted" and .audit_output=="bare"'; nolef
run audit-bare-swallowed '' "$P1 -- STUBBARE SWALLOW"
ok '.verdict=="rejected" and .reason=="no axiom report for OMA.solution"'; nolef
run audit-bare-not-next '' "$P1 -- STUBBARE WARN_AFTER"
ok '.verdict=="fault" and (.reason|startswith("axiom audit: unexpected output"))'; nolef
run audit-bare-warning-end '' "$P1 -- STUBBARE WARN_END"
ok '.verdict=="accepted"'; nolef
run audit-bare-extra-after '' "$P1 -- STUBBARE EXTRA_AFTER"
ok '.verdict=="fault" and (.reason|startswith("axiom audit: unexpected output"))'; nolef
run audit-bare-marker-odd '' "$P1 -- STUBBARE MARKPREFIX"
ok '.verdict=="fault" and (.reason|startswith("axiom audit: unexpected output"))'; nolef
run audit-pos-marker-odd '' "$P1 -- MARKPREFIX"
ok '.verdict=="fault" and (.reason|startswith("axiom audit: unexpected output"))'; nolef
run audit-bare-value '' $'import Mathlib\ntheorem OMA.solution : Foo.answer_ph = OMA.answer → type_of% @Foo.bar := trivial -- VALUEQ STUBBARE'
ok '.verdict=="accepted" and .audit_output=="bare"'; nolef
run audit-bare-value-sorry '' $'import Mathlib\ntheorem OMA.solution : Foo.answer_ph = OMA.answer → type_of% @Foo.bar := trivial -- VALUEQ STUBBARE SORRY'
ok '.verdict=="rejected" and .reason=="uses forbidden axioms: sorryAx"'; nolef
run audit-bare-reduction '' $'import Mathlib\nnamespace OMA.R -- REDUC STUBBARE\nend OMA.R' reductions/Foo.R9.lean
ok '.verdict=="accepted" and .type=="reduction" and .audit_output=="bare"'; nolef
run audit-warning-after '' "$P1 -- WARN_AFTER"
ok '.verdict=="accepted"'; nolef
run sorry '' "$P1 -- SORRY"
ok '.verdict=="rejected" and .reason=="uses forbidden axioms: sorryAx" and .failed_check=="axioms" and .axioms==["sorryAx"]'; nolef
run custom-axiom '' "$P1 -- AXCUSTOM"
ok '.verdict=="rejected" and .reason=="uses forbidden axioms: OMA.myAxiom"'; nolef
run disproof '' "$P1 -- DISPROOF"
ok '.verdict=="accepted"'; nolef
chk "grep -qxF 'example : ¬ (type_of% @_root_.Foo.bar) := _root_.OMA.disproof' $H/last.lean && tail -n1 $H/last.lean | grep -qxF '#print axioms _root_.OMA.disproof'" "disproof guard"
run guard-fails '' "$P1 -- GUARDFAIL"
ok '.verdict=="rejected" and .failed_check=="guard" and (.reason|startswith("does not compile: the statement guard")) and .checks==["shortest","lint","compile","guard","axioms"]'; nolef
run guard-and-body-error '' "$P1 -- GUARDFAIL"$'\nLEANERR'
ok '.verdict=="rejected" and .failed_check=="compile" and .reason=="does not compile"'; nolef
run audit-unknown-thm '' "$P1 -- NOTHM"
ok '.verdict=="rejected" and .failed_check=="axioms" and (.reason|startswith("does not compile"))'; nolef
run audit-swallowed '' "$P1 -- SWALLOW"
ok '.verdict=="rejected" and .reason=="no axiom report for OMA.solution" and .failed_check=="axioms"'; nolef
run forged-before '' "$P1 -- FORGE_BEFORE SORRY"
ok '.verdict=="rejected" and .reason=="uses forbidden axioms: sorryAx"'; nolef
run forged-before-swallowed '' "$P1 -- FORGE_BEFORE SWALLOW"
ok '.verdict=="rejected" and .reason=="no axiom report for OMA.solution"'; nolef
run forged-after '' "$P1 -- FORGE_AFTER SORRY"
ok '.verdict=="rejected" and .reason=="no axiom report for OMA.solution"'; nolef
run forged-after-swallowed '' "$P1 -- FORGE_AFTER SWALLOW"
ok '.verdict=="rejected" and .reason=="no axiom report for OMA.solution"'; nolef
run forged-nonce '' "$P1 -- FORGE_NONCE SWALLOW"
ok '.verdict=="rejected" and .reason=="no axiom report for OMA.solution"'; nolef
run forged-nonce-sorry '' "$P1 -- FORGE_NONCE SORRY"
ok '.verdict=="rejected" and .reason=="uses forbidden axioms: sorryAx"'; nolef
run extra-after '' "$P1 -- EXTRA_AFTER"
ok '.verdict=="fault" and (.reason|startswith("axiom audit: unexpected output"))'; nolef
run no-theorem-name '' "$P1 -- NOTHMNAME"
ok '.verdict=="fault" and (.reason|startswith("lint: no usable theorem name"))'; nolef
# value problem: main's oma_audit.lean right after the imports, #oma_axioms ... skipping, line numbers of the submitted file
run value-question '' $'import Mathlib\ntheorem OMA.solution : Foo.answer_ph = OMA.answer → type_of% @Foo.bar := trivial -- VALUEQ'
ok '.verdict=="accepted" and .checks==["shortest","lint","compile","guard","axioms"]'; nolef
chk "sed -n 2p $H/last.lean | grep -q '^-- Inserted by tools/check.sh' && sed -n 1p $H/last.lean | grep -qxF 'import Mathlib' && grep -qxF 'example : _root_.Foo.answer_ph = _root_.OMA.answer → type_of% @_root_.Foo.bar := _root_.OMA.solution' $H/last.lean && tail -n1 $H/last.lean | grep -qxF '#oma_axioms _root_.OMA.solution skipping _root_.Foo.answer_ph'" "value problem: audit inserted after the imports, guard and #oma_axioms"
run value-question-error '' $'import Mathlib\ntheorem OMA.solution : Foo.answer_ph = OMA.answer → type_of% @Foo.bar := by -- VALUEQ\n  LEANERR'
ok '.verdict=="rejected" and (.log|test("p[0-9]+\\.lean:3:0: error: nope"))'; nolef
run value-question-sorry '' $'import Mathlib\ntheorem OMA.solution : Foo.answer_ph = OMA.answer → type_of% @Foo.bar := trivial -- VALUEQ SORRY'
ok '.verdict=="rejected" and .reason=="uses forbidden axioms: sorryAx"'; nolef
# reduction: guard with the hypothesis chain, strict options
run reduction '' $'import Mathlib\nnamespace OMA.R -- REDUC\nend OMA.R' reductions/Foo.R1.lean
ok '.verdict=="accepted" and .type=="reduction"'; nolef
chk "grep -qxF 'example : _root_.OMA.R.H1 → _root_.OMA.R.H2 → _root_.Foo.stmt := _root_.OMA.R.main' $H/last.lean && tail -n1 $H/last.lean | grep -qxF '#print axioms _root_.OMA.R.main' && tail -n1 $H/lean.log | grep -q -- '-DautoImplicit=false'" "reduction guard, audit and options"
# statement: no guard, the audit line runs but is not read
run statement '' $'import Mathlib\nnamespace OMA.S -- STMT SORRY\nend OMA.S' statements/snew.lean
ok '.verdict=="accepted" and .reason=="the statement compiles; it now needs a human review of the translation" and .checks==["shortest","lint","compile"]'; nolef
chk "! grep -q '^example' $H/last.lean && tail -n1 $H/last.lean | grep -qxF '#print axioms _root_.OMA.S.main'" "statement: no guard line, audit line appended"
run statement-bad-audit-line '' $'import Mathlib\nnamespace OMA.S -- STMT NOTHM\nend OMA.S' statements/snew2.lean
ok '.verdict=="rejected" and .failed_check=="compile" and .checks==["shortest","lint","compile"]'; nolef
# lint's link farm for the own dir: made by the first check, given back without the file, taken by the next one
rm -rf $SR/lintfarm
run farm-new '' $'import Mathlib\nnamespace OMA.S -- STMT SORRY LINTSIB 1\nend OMA.S' statements/snew_f1.lean
ok '.verdict=="accepted" and .lint_farm_new==1 and (.lint_farm_pool|not)'; nolef
chk "jq -e '. == [\"snew_f1.lean\",\"zmain_a.lean\",\"zmain_b.lean\"]' $H/lint.sib >/dev/null" "lint saw main's files and its own ($(cat $H/lint.sib))"
run farm-pool '' $'import Mathlib\nnamespace OMA.S -- STMT SORRY LINTSIB 2\nend OMA.S' statements/snew_f2.lean
ok '.verdict=="accepted" and .lint_farm_pool==1 and (.lint_farm_new|not)'; nolef
chk "jq -e '. == [\"snew_f2.lean\",\"zmain_a.lean\",\"zmain_b.lean\"]' $H/lint.sib >/dev/null" "the reused farm holds main's files and this check's only ($(cat $H/lint.sib))"
chk "[ \"\$(ls $SR/lintfarm | wc -l)\" = 1 ] && [ \"\$(ls $SR/lintfarm/statements-*/*/ | tr '\n' ' ')\" = 'zmain_a.lean zmain_b.lean ' ]" "one farm, back in its pool with main's names only"
run farm-lint-refused '' $'import Mathlib\nnamespace OMA.S -- STMT SORRY LINTSIB LINTBAD 3\nend OMA.S' statements/snew_f3.lean
ok '.verdict=="rejected" and .failed_check=="lint" and .lint_farm_pool==1'; nolef
chk "[ \"\$(ls $SR/lintfarm/statements-*/*/ | tr '\n' ' ')\" = 'zmain_a.lean zmain_b.lean ' ]" "farm given back after a lint rejection too"
# shortest-proof rule and already-on-main, against main at C
$H/setenv "$C"
run same-proof '' "$OLDPROOF" proofs/pshort.lean
ok '.verdict=="rejected" and .failed_check=="shortest" and .checks==["shortest"] and (.reason|startswith("already proved: proofs/pshort.lean is on main. A new proof replaces it only if it is at least 5% and 20 characters shorter")) and .prooflen.new==.prooflen.old and .env_commit=="'$C'"'; nolef
run slightly-shorter '' "${OLDPROOF/  have h4 := 4$'\n'/}" proofs/pshort.lean
ok '.verdict=="rejected" and .failed_check=="shortest" and .prooflen.new < .prooflen.old'; nolef
run much-shorter '' $'import Mathlib\ntheorem OMA.solution : type_of% @Foo.bar := trivial' proofs/pshort.lean
ok '.verdict=="accepted" and .replaces_main==true and .prooflen.new < .prooflen.old and .checks==["shortest","lint","compile","guard","axioms"]'; nolef
run much-shorter-sorry '' $'import Mathlib\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- SORRY' proofs/pshort.lean
ok '.verdict=="rejected" and .failed_check=="axioms" and .replaces_main==true'; nolef
run statement-on-main '' $'import Mathlib -- STMT' statements/son.lean
ok '.verdict=="rejected" and .reason=="already on main: statements/son.lean (someone else'"'"'s was merged first); take another problem"'; nolef
run not-on-main-at-C '' "$P1" proofs/pother.lean
ok '.verdict=="accepted" and (.replaces_main|not)'; nolef
# main's tree names the proof but its blob cannot be read: a fault, never "not on main"
D=$("${G[@]}" rev-parse -q --verify refs/heads/missingblob) || {
  pt=$(printf '100644 blob %s\tpmissing.lean\n' 1111111111111111111111111111111111111111 | "${G[@]}" mktree --missing)
  rt=$(printf '040000 tree %s\tproofs\n' "$pt" | "${G[@]}" mktree)
  D=$(GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=a@b GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=a@b "${G[@]}" -c commit.gpgsign=false commit-tree "$rt" -p $B -m D)
  "${G[@]}" update-ref refs/heads/missingblob "$D"; }
$H/setenv "$D"
run proof-blob-unreadable '' "$P1" proofs/pmissing.lean
ok '.verdict=="fault" and .reason=="server: could not read the proof on main (shortest-proof rule)"'; nolef
reset
run proof-not-on-main-at-A '' "$OLDPROOF" proofs/pshort.lean
ok '.verdict=="accepted"'; nolef
# check.sh pin: an accept is vouched for only when main's check.sh is the reviewed one (when a pin list exists)
sha256sum $OMD/tools/check.sh | cut -c1-64 > /srv/lts/parity_checksh
run pinned-reviewed '' "$P1 -- pinned"
ok '.verdict=="accepted" and .parity=="reviewed"'; nolef
echo 0000 > /srv/lts/parity_checksh
run pinned-changed '' "$P1 -- pinned2"
ok '.verdict=="fault" and .parity=="changed" and (.reason|startswith("parity: "))'; nolef
run pinned-changed-reject '' "$P1 -- pinned3 SORRY"
ok '.verdict=="rejected" and .parity=="changed"'; nolef
rm -f /srv/lts/parity_checksh
# stock route (statements/reductions on stock Lean): same audited file
LTS_OPTS_ENGINE=stock run reduction-stock-error '' $'import Mathlib\nnamespace OMA.R -- REDUC\nLEANERR\nend OMA.R' reductions/Foo.R3.lean
ok '.verdict=="rejected" and .engine=="stock" and .reason=="does not compile" and (.log|test("^Foo.R3.lean:3:0: error"))'; nolef
LTS_OPTS_ENGINE=stock run reduction-stock '' $'import Mathlib\nnamespace OMA.R -- REDUC SORRY\nend OMA.R' reductions/Foo.R2.lean
ok '.verdict=="rejected" and .engine=="stock" and .reason=="uses forbidden axioms: sorryAx"'; nolef
# root's configuration: trusted only as a regular file owned and writable by root alone (else every check faults);
# an empty file counts as absent (the faults come before the check is pinned: env_pinned false)
reset; PINX=false
chmod 666 /srv/lts/leanfast_rel
run conf-writable '' 'theorem t : True := trivial'
ok '.verdict=="fault" and (.reason|startswith("server: /srv/lts/leanfast_rel is not a regular file owned and writable only by root"))'; nolef
chmod 644 /srv/lts/leanfast_rel
echo stock > /srv/lts/opts_engine; chown 65534 /srv/lts/opts_engine
run conf-not-root '' 'theorem t : True := trivial'
ok '.verdict=="fault" and (.reason|startswith("server: /srv/lts/opts_engine is not a regular file"))'; nolef
rm -f /srv/lts/opts_engine
ln -s $H/stubs/check.sh /srv/lts/parity_checksh
run conf-symlink '' 'theorem t : True := trivial'
ok '.verdict=="fault" and (.reason|startswith("server: /srv/lts/parity_checksh is not a regular file"))'; nolef
rm -f /srv/lts/parity_checksh; : > /srv/lts/parity_checksh; PINX=
run conf-empty-placeholder '' 'theorem t : True := trivial -- placeholder'
ok '.verdict=="accepted" and .parity=="unpinned"'; nolef
rm -f /srv/lts/parity_checksh
if [ "$SR" != /srv/lts ]; then
  chmod 775 /srv/lts
  PINX=false run conf-dir-writable '' 'theorem t : True := trivial'
  ok '.verdict=="fault" and (.reason|startswith("server: /srv/lts is not owned and writable only by root"))'; nolef
  chmod 755 /srv/lts
fi
# timeouts, each phase, within the budget
reset
run t-lint ',"timeout_s":30' 'LINTSLOW'
ok '.timed_out and .timeout_phase=="lint" and .timeout_s>=9 and .timeout_s<=10 and .env_commit=="'$A'"'; nolef
(( T <= 14 )) && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: lint timeout took $T s"; }
if [ "$PIN" = true ]; then exec 7>"$(readlink -f $FCM)/.lts/build.lock"; else exec 7>$SR/fcmain.lock; fi; flock 7
run t-lock ',"timeout_s":32' $'import OMAStatements.S_y\ntheorem t : True := trivial'
ok '.timed_out and .timeout_phase=="build" and (.reason|test("build lock")) and .timeout_s>=10 and .timeout_s<=12'; nolef
exec 7>&-
touch $H/lake.slow
run t-build ',"timeout_s":40' $'import OMAStatements.S_y\ntheorem t : True := trivial'
ok '.timed_out and .timeout_phase=="build" and (.reason|test("building imported")) and .timeout_s>=18 and .timeout_s<=20'; nolef
(( T <= 33 )) && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: build timeout took $T s"; }
rm -f $H/lake.slow
run t-lean ',"timeout_s":60' 'theorem t : True := trivial -- LEANSLOW'
ok '.timed_out and .timeout_phase=="lean" and .timeout_s>=39 and .timeout_s<=40 and .verdict=="fault" and .env_commit=="'$A'" and .build=="none"'; nolef
(( T <= 52 )) && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: lean timeout took $T s"; }
# retention: a dead job's dir is swept by the next job; a live one is kept
mkdir -p $SR/work/j_dead00000000000000000000 $SR/work/j_live00000000000000000000
echo 999999 > $SR/work/j_dead00000000000000000000/pid; echo $$ > $SR/work/j_live00000000000000000000/pid
touch -d '5 min ago' $SR/work/j_dead00000000000000000000 $SR/work/j_live00000000000000000000
run sweep '' 'theorem t : True := trivial'
[ ! -e $SR/work/j_dead00000000000000000000 ] && [ -e $SR/work/j_live00000000000000000000 ] && pass=$((pass+1)) || { fail=$((fail+1)); echo "   FAIL: sweep"; }
rm -rf $SR/work/j_live00000000000000000000
rm -f $OMD/statements/zmain_a.lean $OMD/statements/zmain_b.lean; rm -rf $SR/lintfarm
echo "PASS $pass FAIL $fail"
