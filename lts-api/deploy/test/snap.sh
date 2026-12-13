#!/bin/bash
# lts-check pinned to main snapshots, with the real lts-fcsync + lts-snap (stub Lean/lint/lake, as run.sh):
#   bash snap.sh /path/to/deploy
# Needs run.sh's fake /srv/lts tree (/tmp/ltsh, run run.sh once first). The legacy fcmain/omamain dirs, the stub
# lts-fcsync, main's ref and lean_path_fcmain are set aside and put back at the end.
# Covers: migration from the legacy layout, a sync (flip) during Lean and during lint (the check keeps reading
# env_commit's files), GC of unused snapshots (never of one a check holds), a reverted statement leaves nothing,
# changed modules and importers dropped, harvest of modules built in an old snapshot (only where valid), oma_commit
# and missing-import syncs re-pin (and re-run shortest + lint), the sync lock's bounded wait; a main commit that only
# adds proofs gets no snapshot (a check asking for it runs on the current one, as that commit), lts-fcsync told the
# commit a check needs makes no newer snapshot than that; lts-state-migrate (the dev layout of 49f5957 -> /srv/lts/state)
# and the same checks and syncs in the state dir. r4 (lake: test/lake-snap.stub, the Lake behaviour that matters
# here): main swapped during a build (the check stays on its snapshot, nothing is written into a shared read-only
# file, the old snapshot is harvested only once its build is over, never its setup.json); an interrupted harvest (the
# lts-dev-1 fault of Dec 6: "could not build ... permission denied ... .setup.json") healed by lts-check's retry and by
# the next lts-fcsync; a lost race retried on the newest snapshot; an import built anew in the current snapshot keeps
# an importer built in the old one from being harvested.
# shellcheck disable=SC2015,SC2086  # A && pass || fail; test paths have no spaces
set -u
D=$(readlink -f "$1"); T=$D/test; H=/tmp/ltsh; export PATH=$H/pbin:$PATH
CK=$D/lts-check; REPO=/srv/lts/oma.git; SN=/srv/lts/snap
pass=0 fail=0 n=1000
chk() { if eval "$1"; then pass=$((pass+1)); else fail=$((fail+1)); echo "   FAIL: $2"; fi; }
ok() { if jq -e "$1" <<< "$OUT" >/dev/null; then pass=$((pass+1)); else fail=$((fail+1)); echo "   FAIL: $1"; fi; }
G=(git -C "$REPO" -c commit.gpgsign=false)
OLDMAIN=$("${G[@]}" rev-parse refs/heads/main)
# ---- set aside, install ----
[ -L /srv/lts/fcmain ] && { echo "fcmain is a symlink: run.sh SNAP=1 left it? put the legacy dirs back first" >&2; exit 2; }
mv -T /srv/lts/fcmain /srv/lts/fcmain.legacy-test; mv -T /srv/lts/omamain /srv/lts/omamain.legacy-test
cp /srv/lts/bin/lts-fcsync $H/lts-fcsync.stub-saved; cp /srv/lts/lean_path_fcmain $H/lean_path.saved; cp /mnt/oma/elan/bin/lake $H/lake.snap-saved
cleanup() {
  if [ -d /srv/lts/state ]; then
    rm -f /srv/lts/work /srv/lts/fcwant /srv/lts/fcsync.lock /srv/lts/fcmain.lock /srv/lts/prebuild.log /srv/lts/prebuild.skip /srv/lts/prebuild.heavy /srv/lts/prebuild.unit.log; rm -rf /srv/lts/state; mkdir -p /srv/lts/work /srv/lts/fcwant; fi
  rm -rf /srv/lts/fcmain /srv/lts/omamain $SN /srv/lts/fcmain.base /srv/lts/omamain.legacy.* /srv/lts/.fcmain.new /srv/lts/.omamain.new
  mv -T /srv/lts/fcmain.legacy-test /srv/lts/fcmain; mv -T /srv/lts/omamain.legacy-test /srv/lts/omamain
  cp $H/lts-fcsync.stub-saved /srv/lts/bin/lts-fcsync; cp $H/lean_path.saved /srv/lts/lean_path_fcmain; cp $H/lake.snap-saved /mnt/oma/elan/bin/lake
  rm -f $H/lake.hold $H/lake.held $H/lake.nondet
  rm -f /srv/lts/bin/lts-snap /srv/lts/fcwant/j_*; "${G[@]}" update-ref refs/heads/main "$OLDMAIN"
  kill "${HOLD:-}" 2>/dev/null
}
trap cleanup EXIT
cp $D/lts-fcsync $D/lts-snap /srv/lts/bin/; cp $T/lake-snap.stub /mnt/oma/elan/bin/lake; rm -f $H/lake.hold $H/lake.held $H/lake.nondet
echo "/srv/lts/fcmain/.lake/build/lib/lean:/mnt/oma/fc/.lake/packages/mathlib/.lake/build/lib/lean" > /srv/lts/lean_path_fcmain
REL=$(cat /srv/lts/leanfast_rel); cp $T/lean.stub "$REL/bin/lean"; cp $T/lean.stub $H/stubs/lean; cp $T/lint.stub.py $H/stubs/lint.py
rm -f /srv/lts/parity_checksh /srv/lts/audit_allow_bare /srv/lts/fcwant/j_*
# ---- main's commits: M1 (sa, sb, rx imports sa), M2 (+ snew), M3 (snew reverted), M4 (sa changed), M5 (+ sd) ----
WT=$(mktemp -d); IDX=$(mktemp -u)
mkdir -p $WT/tools $WT/data $WT/statements $WT/reductions
cp $H/stubs/prooflen.py $H/stubs/oma_audit.lean $H/stubs/check.sh $WT/tools/
{ echo 'import os'; cat $H/stubs/lint.py | sed '$d'
  printf '%s\n' 'open("/tmp/ltsh/lint.runs", "a").write(os.getcwd() + "\n")'
  echo 'if "LINTPROBE" in src: time.sleep(4); open("/tmp/ltsh/lint.probe", "w").write(json.dumps(sorted(os.listdir("statements"))))'
  tail -n1 $H/stubs/lint.py; } > $WT/tools/lint.py
echo '{}' > $WT/data/catalog.json
echo 'def S_sa : Nat := 1' > $WT/statements/sa.lean; echo 'def S_sb : Nat := 2' > $WT/statements/sb.lean
printf 'import OMAStatements.S_sa\ndef R_rx : Nat := S_sa + 1\n' > $WT/reductions/rx.lean
commit() {  # commit MSG PARENT: the work tree as a commit
  local t; t=$(GIT_INDEX_FILE=$IDX git --git-dir=$REPO --work-tree=$WT add -A && GIT_INDEX_FILE=$IDX git --git-dir=$REPO write-tree)
  GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=a@b GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=a@b "${G[@]}" commit-tree "$t" -p "$2" -m "$1"; }
B=0ffd01c6c410488cb3931add48a6fd22b44e56c1
M1=$(commit M1 $B)
echo 'def S_snew : Nat := 5' > $WT/statements/snew.lean; M2=$(commit M2 $M1)
rm $WT/statements/snew.lean; M3=$(commit M3 $M2)
echo 'def S_sa : Nat := 11' > $WT/statements/sa.lean; M4=$(commit M4 $M3)
echo 'def S_sd : Nat := 4' > $WT/statements/sd.lean; M5=$(commit M5 $M4)
rm $WT/statements/sd.lean; mkdir -p $WT/proofs; echo 'theorem x : True := trivial' > $WT/proofs/p6.lean; M6=$(commit M6 $M4)   # M4 + a proof
# r4: M7 = M5 + S_q, S_r (imports S_q), S_t, S_v, S_w, S_xa, S_xb (imports S_xa), S_y; M8..M11: one statement more each
rm -rf $WT/proofs; echo 'def S_sd : Nat := 4' > $WT/statements/sd.lean
for x in q t v w xa y; do echo "def S_$x : Nat := 1" > $WT/statements/$x.lean; done
printf 'import OMAStatements.S_q\ndef S_r : Nat := S_q\n' > $WT/statements/r.lean; printf 'import OMAStatements.S_xa\ndef S_xb : Nat := S_xa\n' > $WT/statements/xb.lean
M7=$(commit M7 $M5)
echo 'def S_u1 : Nat := 1' > $WT/statements/u1.lean; M8=$(commit M8 $M7)
echo 'def S_u2 : Nat := 1' > $WT/statements/u2.lean; M9=$(commit M9 $M8)
echo 'def S_u3 : Nat := 1' > $WT/statements/u3.lean; M10=$(commit M10 $M9)
echo 'def S_u4 : Nat := 1' > $WT/statements/u4.lean; M11=$(commit M11 $M10)
# r5: M12 = M11 + S_k1..S_k5, S_cx, S_ca, S_cb (imports S_ca), S_cc (imports S_cb), S_cm and S_dm (`/- c -/ import` of
# S_ca, S_da on one line), S_da, S_e; M12P = M12 + a proof only; M13 = M12 + S_f13; M14: S_da changed; M15 = M14 + S_f15
for x in k1 k2 k3 k4 k5 cx ca da e; do echo "def S_$x : Nat := 1" > $WT/statements/$x.lean; done
printf 'import OMAStatements.S_ca\ndef S_cb : Nat := S_ca\n' > $WT/statements/cb.lean
printf 'import OMAStatements.S_cb\ndef S_cc : Nat := S_cb\n' > $WT/statements/cc.lean
printf '/- c -/ import OMAStatements.S_ca\ndef S_cm : Nat := S_ca\n' > $WT/statements/cm.lean
printf '/- c -/ import OMAStatements.S_da\ndef S_dm : Nat := S_da\n' > $WT/statements/dm.lean
M12=$(commit M12 $M11)
mkdir -p $WT/proofs; echo 'theorem y : True := trivial' > $WT/proofs/p12.lean; M12P=$(commit M12P $M12); rm -rf $WT/proofs
echo 'def S_f13 : Nat := 1' > $WT/statements/f13.lean; M13=$(commit M13 $M12)
echo 'def S_da : Nat := 2' > $WT/statements/da.lean; M14=$(commit M14 $M13)
echo 'def S_f15 : Nat := 1' > $WT/statements/f15.lean; M15=$(commit M15 $M14)
rm -rf $WT $IDX
setmain() { "${G[@]}" update-ref refs/heads/main "$1"; }
sync() { /srv/lts/bin/lts-fcsync 2>&1 | grep -v '^fetch failed\|^fatal\|^$' >> $H/fcsync.out; }
run() {  # run NAME META_EXTRA FILE_CONTENT [PATH]
  n=$((n+1)); local id; id=$(printf 'j_%024x' $n)
  OUT=$(printf '%s' "$3" | "$CK" "{\"job_id\":\"$id\",\"path\":\"${4:-proofs/s$n.lean}\"$2}")
  echo "== $1: $OUT"
}
L=.lake/build/lib/lean
lakein() { (cd "$1" && shift && /mnt/oma/elan/bin/lake build "$@"); }
ino() { stat -c %i "$1" 2>/dev/null; }
: > $H/fcsync.out
P1=$'import Mathlib\ntheorem OMA.solution : type_of% @Foo.bar := trivial'

# ---- migration: the legacy workspace becomes the base of the first snapshot ----
mkdir -p /srv/lts/fcmain/OMAStatements /srv/lts/fcmain/OMAReductions /srv/lts/fcmain/$L/OMAStatements /srv/lts/omamain/tools
echo 'def S_sa : Nat := 1' > /srv/lts/fcmain/OMAStatements/S_sa.lean       # as on main: its build stays
echo 'def S_old : Nat := 0' > /srv/lts/fcmain/OMAStatements/S_old.lean     # not on main (reverted long ago)
for m in S_sa S_old; do echo o > /srv/lts/fcmain/$L/OMAStatements/$m.olean; echo t > /srv/lts/fcmain/$L/OMAStatements/$m.trace; done
echo o > /srv/lts/fcmain/$L/OMAStatements/S_part.olean                     # an interrupted build (no trace)
echo stale > /srv/lts/fcmain/.oma-main
mkdir $SN; setmain $M1; sync
S1=$SN/$M1
chk "[ \"\$(readlink /srv/lts/fcmain)\" = $S1 ] && [ \"\$(readlink /srv/lts/omamain)\" = $S1/.oma ] && [ -d /srv/lts/fcmain.base ] && ls -d /srv/lts/omamain.legacy.* >/dev/null" "migration: symlinks to the M1 snapshot, legacy dirs set aside"
chk "[ \"\$(cat $S1/.oma-main)\" = $M1 ] && [ -e $S1/.lts/ready ] && [ -f $S1/.oma/tools/lint.py ] && [ -f $S1/OMAReductions/R_rx.lean ]" "M1 snapshot complete"
chk "[ ! -e $S1/OMAStatements/S_old.lean ] && [ ! -e $S1/$L/OMAStatements/S_old.olean ] && [ ! -e $S1/$L/OMAStatements/S_part.olean ]" "source not on main, its build and an unfinished build are not in the snapshot"
chk "[ \"\$(ino $S1/$L/OMAStatements/S_sa.olean)\" = \"\$(ino /srv/lts/fcmain.base/$L/OMAStatements/S_sa.olean)\" ]" "unchanged module's build kept (hardlink)"
chk "[ -z \"\$(find $S1/$L $S1/OMAStatements $S1/.oma -type f -perm /222)\" ]" "snapshot files read-only"

run plain-accept '' "$P1"
ok '.verdict=="accepted" and .env_commit=="'$M1'" and .env_pinned==true and .lint_commit=="'$M1'"'
chk "tail -n1 $H/lint.runs | grep -q '^/srv/lts/work/'" "lint ran"

# ---- main moves during Lean: the check still sees M1 (reviewer scenario: a statement added mid-check) ----
rm -f $H/lean.probe
run mid-lean '' "$P1 -- LEANPROBE" > $H/bg.out &
bg=$!; sleep 2
setmain $M2; sync
S2=$SN/$M2
chk "[ \"\$(readlink /srv/lts/fcmain)\" = $S2 ] && [ -f $S2/OMAStatements/S_snew.lean ]" "flipped to M2 during the check"
chk "[ -d $S1 ]" "M1 kept while the check holds it"
wait $bg; OUT=$(sed -n 's/^== mid-lean: //p' $H/bg.out); echo "== mid-lean: $OUT"
ok '.verdict=="accepted" and .env_commit=="'$M1'" and .env_pinned==true'
chk "jq -e '.cwd==\"$S1\" and .lean_path0==\"$S1/$L\" and (.sources|index(\"S_snew.lean\")|not) and (.sources|index(\"S_sa.lean\"))' $H/lean.probe >/dev/null" "Lean ran in M1, without M2's statement ($(cat $H/lean.probe))"
sync
chk "[ ! -e $S1 ] && grep -q \"removed snapshot $M1\" $H/fcsync.out" "M1 removed once no check holds it"

# ---- main moves during lint; the check's own import is built in its snapshot, not harvested where invalid ----
rm -f $H/lint.probe
run mid-lint '' $'import OMAStatements.S_snew\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- LINTPROBE' > $H/bg.out &
bg=$!; sleep 2
setmain $M3; sync
S3=$SN/$M3
wait $bg; OUT=$(sed -n 's/^== mid-lint: //p' $H/bg.out); echo "== mid-lint: $OUT"
ok '.verdict=="accepted" and .env_commit=="'$M2'" and .env_pinned==true and .build=="lake"'
chk "jq -e 'index(\"snew.lean\")' $H/lint.probe >/dev/null" "lint saw M2's statements throughout ($(cat $H/lint.probe))"
chk "[ -s $S2/$L/OMAStatements/S_snew.trace ] && [ \"\$(readlink /srv/lts/fcmain)\" = $S3 ]" "S_snew built in M2 (pinned), M3 current"
sync
chk "[ ! -e $S2 ] && [ ! -e $S3/OMAStatements/S_snew.lean ] && [ ! -e $S3/$L/OMAStatements/S_snew.olean ] && [ ! -e $S3/.oma/statements/snew.lean ]" "reverted statement: nothing of it in M3 (not harvested), M2 removed"
run reverted-import '' $'import OMAStatements.S_snew\ntheorem t : True := trivial'
ok '.verdict=="fault" and (.reason|test("not on lefttosolve2")) and .env_commit=="'$M3'" and .env_pinned==true'

# ---- oma_commit ahead: sync, re-pin; changed module + importer dropped; harvest from the old snapshot ----
lakein $S3 OMAReductions.R_rx OMAStatements.S_sa >/dev/null
exec 5<"$S3/.lts/use.lock"; flock -s 5   # a check still pinned to M3
setmain $M4
run oma-ahead ',"oma_commit":"'$M4'"' "$P1 -- ahead"
ok '.verdict=="accepted" and .env_commit=="'$M4'" and .env_pinned==true'
S4=$SN/$M4
chk "[ -d $S3 ] && [ ! -e $S4/$L/OMAStatements/S_sa.olean ] && [ ! -e $S4/$L/OMAReductions/R_rx.olean ] && [ -s $S3/$L/OMAReductions/R_rx.trace ]" "M4: changed S_sa and its importer R_rx dropped (M3 keeps its own)"
sleep 1; lakein $S3 OMAStatements.S_sb >/dev/null       # built in M3 after M4 was made
exec 5<&-
sync
chk "[ ! -e $S3 ] && [ -s $S4/$L/OMAStatements/S_sb.trace ] && [ ! -e $S4/$L/OMAStatements/S_sa.olean ]" "S_sb harvested into M4 (S_sa not), M3 removed"
chk "[ -z \"\$(find $S4/$L -type f -perm /222)\" ]" "harvested files read-only"

# ---- an import not on our main yet: sync, re-pin, shortest + lint again on the new main ----
setmain $M5; : > $H/lint.runs
run import-newer '' $'import OMAStatements.S_sd\ntheorem OMA.solution : type_of% @Foo.bar := trivial'
ok '.verdict=="accepted" and .env_commit=="'$M5'" and .env_pinned==true and .lint_commit=="'$M5'" and .checks==["shortest","lint","compile","guard","axioms"] and .build=="lake"'
chk "[ \"\$(wc -l < $H/lint.runs)\" = 2 ]" "lint ran again after the re-pin"
chk "[ -s $SN/$M5/$L/OMAStatements/S_sd.trace ]" "S_sd built in M5"

# ---- the sync lock: bounded wait; leftovers of an interrupted sync ----
exec 6>/srv/lts/fcsync.lock; flock 6
LTS_FCSYNC_LOCK_WAIT=1 /srv/lts/bin/lts-fcsync >/dev/null 2>&1; rc=$?
chk "[ $rc = 75 ]" "busy sync lock: exit 75 after the wait ($rc)"
exec 6>&-
mkdir -p $SN/.new.junk $SN/.trash.junk; setmain $M4; sync
chk "[ ! -e $SN/.new.junk ] && [ ! -e $SN/.trash.junk ] && [ \"\$(readlink /srv/lts/fcmain)\" = $SN/$M4 ]" "interrupted leftovers removed; main back to M4 reuses its snapshot"
# a broken symlink target is a fault, never a check against an unknown tree
ln -sfn /tmp /srv/lts/fcmain
run not-a-snapshot '' "$P1"
ok '.verdict=="fault" and (.reason|test("does not name a snapshot")) and .env_pinned==false'

# ---- a main commit that only adds a proof: no snapshot; a check asking for it runs on M4's snapshot as M6 ----
ln -sfn $SN/$M4 /srv/lts/fcmain
setmain $M6; sync
chk "[ \"\$(readlink /srv/lts/fcmain)\" = $SN/$M4 ] && [ ! -e $SN/$M6 ] && grep -q \"main $M6: same trees as snapshot $M4\" $H/fcsync.out" "proofs-only commit: no new snapshot"
run proofs-only-commit ',"oma_commit":"'$M6'"' "$P1 -- m6"
ok '.verdict=="accepted" and .env_commit=="'$M6'" and .snapshot_commit=="'$M4'" and .env_pinned==true and .lint_commit=="'$M6'" and (.sync_ms|not)'
# (the shortest rule reads env_commit's tree: M6 has proofs/p6.lean, M4's snapshot does not)
run proofs-only-commit-shortest ',"oma_commit":"'$M6'"' "$P1" proofs/p6.lean
ok '.verdict=="rejected" and .failed_check=="shortest" and .env_commit=="'$M6'" and .snapshot_commit=="'$M4'"'
# told the commit a check needs (M4, served by the current snapshot), lts-fcsync makes no newer one (M5)
setmain $M5
LTS_FCSYNC_NEED=${M4:0:12} /srv/lts/bin/lts-fcsync > $H/need.out 2>&1
chk "[ \"\$(readlink /srv/lts/fcmain)\" = $SN/$M4 ] && [ ! -e $SN/$M5 ] && grep -q 'serves' $H/need.out" "a sync for a commit the current snapshot serves builds nothing ($(cat $H/need.out))"
setmain $M4

# ---- lts-state-migrate: the dev layout (snapshots in /srv/lts) -> lts's state dir /srv/lts/state ----
echo old > /srv/lts/audit.key; touch /srv/lts/audit_allow_bare
LTS_USER=root $D/lts-state-migrate > $H/migrate.out 2>&1; rc=$?
cat $H/migrate.out | sed 's/^/   /'
SS=/srv/lts/state
chk "[ $rc = 0 ] && [ \"\$(readlink $SS/fcmain)\" = $SS/snap/$M4 ] && [ \"\$(readlink $SS/omamain)\" = $SS/snap/$M4/.oma ] && [ -e $SS/snap/$M4/.lts/ready ] && [ ! -e $SN ]" "migrate: snapshots and flip links in the state dir"
chk "[ \"\$(readlink /srv/lts/fcmain)\" = state/fcmain ] && [ \"\$(readlink /srv/lts/work)\" = state/work ] && [ \"\$(readlink /srv/lts/fcwant)\" = state/fcwant ] && [ -d $SS/work ] && [ -e $SS/fcsync.lock ] && [ \"\$(readlink /srv/lts/fcsync.lock)\" = state/fcsync.lock ] && [ \"\$(readlink /srv/lts/prebuild.heavy)\" = state/prebuild.heavy ] && [ -f $SS/prebuild.heavy ]" "migrate: old paths are links into the state dir (dirs, locks, logs, lists)"
chk "[ ! -e /srv/lts/audit.key ] && [ ! -e /srv/lts/audit_allow_bare ] && [ \"\$(stat -c '%U %a' /srv/lts)\" = 'root 755' ] && [ \"\$(stat -c '%U %a' /srv/lts/leanfast_rel)\" = 'root 644' ]" "migrate: old key and bare flag gone, /srv/lts and its configuration root's"
LTS_USER=root $D/lts-state-migrate > $H/migrate2.out 2>&1; rc=$?
chk "[ $rc = 0 ] && [ \"\$(readlink $SS/fcmain)\" = $SS/snap/$M4 ]" "migrate again: nothing to do ($(tail -1 $H/migrate2.out))"
run state-accept '' "$P1 -- state"
ok '.verdict=="accepted" and .env_commit=="'$M4'" and .env_pinned==true'
chk "[ -s $SS/audit.key ] && [ ! -e /srv/lts/audit.key ]" "a new audit key, in the state dir"
setmain $M5; sync
chk "[ \"\$(readlink $SS/fcmain)\" = $SS/snap/$M5 ] && [ -e $SS/snap/$M5/.lts/ready ] && [ ! -e $SN ] && [ \"\$(readlink -f /srv/lts/fcmain)\" = $SS/snap/$M5 ]" "lts-fcsync makes and flips snapshots in the state dir"
run state-import ',"oma_commit":"'$M5'"' $'import OMAStatements.S_sd\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- state2'
ok '.verdict=="accepted" and .env_commit=="'$M5'" and .env_pinned==true and .build!="none"'
chk "[ -z \"\$(ls -A $SS/work | grep -v '^c\$')\" ] && [ -z \"\$(ls -A $SS/fcwant)\" ]" "work dirs and want files in the state dir, cleaned up"
ln -sfn /tmp $SS/fcmain
run state-not-a-snapshot '' "$P1"
ok '.verdict=="fault" and (.reason|test("does not name a snapshot"))'
ln -sfn $SS/snap/$M5 $SS/fcmain
# r5: a lean_path_fcmain entry on the flip link is a fault raised before the pin is complete: env_pinned false
cp /srv/lts/lean_path_fcmain $H/lean_path.r5; echo "$SS/fcmain:/mnt/oma/fc/.lake/packages/mathlib/.lake/build/lib/lean" > /srv/lts/lean_path_fcmain
run lean-path-on-link '' "$P1"
ok '.verdict=="fault" and (.reason|test("names the flip link")) and .env_pinned==false'
cp $H/lean_path.r5 /srv/lts/lean_path_fcmain

# ---- r4: main swapped during a build, interrupted harvests, a lost race (state dir; lake: test/lake-snap.stub) ----
SP=$SS/snap; LS=OMAStatements
lsx() { ls -1 $1/$L/$LS/$2.* $1/.lake/build/ir/$LS/$2.* 2>/dev/null | sed 's|.*/||' | tr '\n' ' '; }
waitfor() { local _; for _ in $(seq 100); do [ -e "$1" ] && return 0; sleep 0.1; done; return 1; }
# the harvest of lts-fcsync, killed (SIGKILL) as it links a module's trace: what a harvest killed with its job leaves
cat > $H/killharvest.py <<'EOP'
import os, runpy, signal, sys
link = os.link
def killed(a, b):
    if b.endswith(".trace"): os.kill(os.getpid(), signal.SIGKILL)
    link(a, b)
os.link = killed
sys.argv = [sys.argv[1], "harvest"] + sys.argv[2:]
runpy.run_path(sys.argv[0], run_name="__main__")
EOP
setmain $M7; sync; S7=$SP/$M7
# A. main swaps while a check builds: lake holds after S_q is built, at S_r's start (setup.json written)
echo OMAStatements.S_r > $H/lake.hold; rm -f $H/lake.held
run swap-build '' $'import OMAStatements.S_r\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- swap' > $H/bg.out &
bg=$!
waitfor $H/lake.held
chk "grep -q \"^$S7 OMAStatements/S_r\" $H/lake.held && [ -s $S7/$L/$LS/S_q.trace ] && [ -e $S7/.lake/build/ir/$LS/S_r.setup.json ] && [ ! -e $S7/$L/$LS/S_r.trace ]" "swap: the check's lake is building S_r in M7 ($(cat $H/lake.held))"
setmain $M8; sync; S8=$SP/$M8
# (r5: a snapshot is made without the current one's build lock, so only its frozen modules are linked: S_q, built in
# M7 by this check, is Lake's and writable there, and comes over by the harvest; r4 linked it and made it read-only)
chk "[ \"\$(readlink $SS/fcmain)\" = $S8 ] && [ -z \"\$(lsx $S8 S_q)\" ] && [ -n \"\$(find $S7/$L/$LS/S_q.trace -perm -u+w)\" ] && [ -z \"\$(lsx $S8 S_r)\" ] && [ -z \"\$(ls $S8/.lake/build/ir/$LS/ 2>/dev/null | grep setup.json)\" ]" "swap: M8 made mid-build: S_q (done, M7's own) and S_r (in progress) left out, M7's files untouched, no setup.json ($(lsx $S8 S_q))"
sync   # M7's build lock is held by the check's lake: no harvest of M7 now
chk "[ -d $S7 ] && [ -z \"\$(lsx $S8 S_r)\" ] && [ -n \"\$(find $S7/.lake/build/ir/$LS/S_r.setup.json -perm /222)\" ]" "swap: M7 not harvested while a lake builds in it (its files untouched)"
rm -f $H/lake.hold; wait $bg; OUT=$(sed -n 's/^== swap-build: //p' $H/bg.out); echo "== swap-build: $OUT"
ok '.verdict=="accepted" and .env_commit=="'$M7'" and .env_pinned==true and .build=="lake" and (.build_retry|not)'
chk "[ -s $S7/$L/$LS/S_r.trace ]" "swap: S_r built in M7, the check's snapshot, after M8 made M7's shared files read-only"
sync
chk "[ ! -e $S7 ] && [ -s $S8/$L/$LS/S_r.trace ] && [ -s $S8/$L/$LS/S_q.trace ] && [ ! -e $S8/.lake/build/ir/$LS/S_r.setup.json ]" "swap: S_q and S_r harvested into M8 once the build was over, without setup.json; M7 removed ($(lsx $S8 S_r))"
run swap-after '' $'import OMAStatements.S_r\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- swap2'
ok '.verdict=="accepted" and .env_commit=="'$M8'" and .build=="skipped"'
# B. an interrupted harvest (M8 -> M9, killed at the trace) leaves read-only links of a module without its trace
exec 5<"$S8/.lts/use.lock"; flock -s 5   # a check still pinned to M8
setmain $M9; sync; S9=$SP/$M9
sleep 1; lakein $S8 OMAStatements.S_t >/dev/null
python3 -I $H/killharvest.py /srv/lts/bin/lts-snap $S8 $S9 2>/dev/null
chk "[ -e $S9/$L/$LS/S_t.olean ] && [ ! -e $S9/$L/$LS/S_t.trace ] && [ -z \"\$(find $S9/$L/$LS/S_t.olean -perm /222)\" ]" "killed harvest: M9 has S_t's read-only links, no trace ($(lsx $S9 S_t))"
t8=$(md5sum $S8/$L/$LS/S_t.* | md5sum)
# (no setup.json among the links now: Lake removes the module's outputs and builds it anew; with r3's harvest the
# read-only setup.json was linked too, and Lake failed writing it: the fault seen on lts-dev-1)
run partial-harvest '' $'import OMAStatements.S_t\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- partial'
ok '.verdict=="accepted" and .env_commit=="'$M9'" and .build=="lake" and (.build_retry|not)'
chk "[ -s $S9/$L/$LS/S_t.trace ] && [ \"\$(ino $S9/$L/$LS/S_t.olean)\" != \"\$(ino $S8/$L/$LS/S_t.olean)\" ] && [ \"\$(md5sum $S8/$L/$LS/S_t.* | md5sum)\" = \"$t8\" ]" "partial harvest: S_t rebuilt in M9 as new files, M8's untouched"
# what r3's harvest left on a host: a read-only setup.json linked into the current snapshot, its module not built
# there. Lake fails writing it; lts-check retries once on the newest snapshot (the same one) after removing it
echo '{}' > $S9/.lake/build/ir/$LS/S_u2.setup.json; chmod a-w $S9/.lake/build/ir/$LS/S_u2.setup.json
run r3-leftover '' $'import OMAStatements.S_u2\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- leftover'
ok '.verdict=="accepted" and .env_commit=="'$M9'" and .build=="lake" and .build_retry==1'
chk "[ -s $S9/$L/$LS/S_u2.trace ] && [ -n \"\$(find $S9/.lake/build/ir/$LS/S_u2.setup.json -perm /222)\" ]" "r3 leftover: S_u2 built in M9 after the read-only setup.json was removed"
lakein $S8 OMAStatements.S_v >/dev/null; python3 -I $H/killharvest.py /srv/lts/bin/lts-snap $S8 $S9 2>/dev/null
chk "[ -e $S9/$L/$LS/S_v.olean ] && [ ! -e $S9/$L/$LS/S_v.trace ]" "killed harvest again: M9 has S_v without its trace"
sync
chk "[ -s $S9/$L/$LS/S_v.trace ] && [ \"\$(ino $S9/$L/$LS/S_v.trace)\" = \"\$(ino $S8/$L/$LS/S_v.trace)\" ] && [ ! -e $S9/.lake/build/ir/$LS/S_v.setup.json ]" "next lts-fcsync: the partial S_v healed, then harvested whole ($(lsx $S9 S_v))"
run healed-import '' $'import OMAStatements.S_v\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- healed'
ok '.verdict=="accepted" and .build=="skipped"'
exec 5<&-; sync
# C. a lost race in the pinned snapshot while main moved on: retried once on the newest snapshot, everything again there
for e in $L/$LS/S_w.olean $L/$LS/S_w.ilean .lake/build/ir/$LS/S_w.setup.json; do echo x > $S9/$e; chmod a-w $S9/$e; done   # (as r3's harvest could leave)
: > $H/lint.runs; rm -f $H/lint.probe
run lost-race '' $'import OMAStatements.S_w\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- LINTPROBE' > $H/bg.out &
bg=$!; sleep 2
setmain $M10; sync; S10=$SP/$M10
wait $bg; OUT=$(sed -n 's/^== lost-race: //p' $H/bg.out); echo "== lost-race: $OUT"
ok '.verdict=="accepted" and .env_commit=="'$M10'" and .env_pinned==true and .build=="lake" and .build_retry==1 and .lint_commit=="'$M10'"'
chk "[ \"\$(wc -l < $H/lint.runs)\" = 2 ] && [ -s $S10/$L/$LS/S_w.trace ] && [ ! -e $S9/$L/$LS/S_w.trace ]" "lost race: lint ran again and S_w was built in M10, the newest snapshot"
sync
# D. an import built anew in the current snapshot (Lean's output differing from build to build): its importer built
# in the old snapshot is not harvested (Lake would find it out of date and rewrite its read-only files): built here
touch $H/lake.nondet
exec 5<"$S10/.lts/use.lock"; flock -s 5
setmain $M11; sync; S11=$SP/$M11
sleep 1; lakein $S10 OMAStatements.S_xb >/dev/null; lakein $S11 OMAStatements.S_xa >/dev/null
sync
chk "[ -s $S10/$L/$LS/S_xb.trace ] && [ ! -e $S11/$L/$LS/S_xb.trace ]" "S_xb (built in M10 against M10's S_xa) not harvested into M11, which built its own S_xa"
run fresh-import '' $'import OMAStatements.S_xb\nimport OMAStatements.S_y\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- fresh'
ok '.verdict=="accepted" and .env_commit=="'$M11'" and .build=="lake" and (.build_retry|not)'
exec 5<&-; rm -f $H/lake.nondet; sync
chk "[ \"\$(ls $SP | grep -c .)\" = 1 ] && [ -z \"\$(find $SP/ -name '*.setup.json' ! -perm /222)\" ]" "one snapshot left; no read-only setup.json in it"

# ---- r5 (lake: test/lake-snap.stub, now with Lake's JSON traces, --no-build, and its two "permission denied" forms) ----
# R1. a lost race retried on the same snapshot keeps the commit asked for: oma_commit M12P (a proof only), served by
# M12's snapshot. r4's retry re-pinned and reported M12, while lint and the shortest rule had read M12P.
setmain $M12; sync; S12=$SP/$M12
mkdir -p $S12/.lake/build/ir/$LS $S12/$L/$LS
echo '{}' > $S12/.lake/build/ir/$LS/S_k1.setup.json; chmod a-w $S12/.lake/build/ir/$LS/S_k1.setup.json   # (r3's leftover)
setmain $M12P; : > $H/lint.runs
run retry-same-commit ',"oma_commit":"'$M12P'"' $'import OMAStatements.S_k1\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- r5 retry'
ok '.verdict=="accepted" and .env_commit=="'$M12P'" and .snapshot_commit=="'$M12'" and .lint_commit=="'$M12P'" and .env_pinned==true and .build_retry==1 and (.sync_ms|not)'
chk "[ -s $S12/$L/$LS/S_k1.trace ] && [ ! -e $SP/$M12P ] && [ \"\$(wc -l < $H/lint.runs)\" = 1 ]" "retry on the same snapshot: S_k1 built in M12, lint ran once (on M12P)"
setmain $M12
# R2. Codex's case: a read-only trace of another build (left by r3), no .olean. Lake writes the .olean, then fails on
# the trace ("permission denied", then "file: <trace>"); the .olean and the old trace then pass the fast path. r4's
# retry skipped its repair and accepted with the stale trace left; now the trace goes and the module is rebuilt.
echo '{"depHash": "stale"}' > $S12/$L/$LS/S_cx.trace; chmod a-w $S12/$L/$LS/S_cx.trace
run stale-trace '' $'import OMAStatements.S_cx\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- r5 codex'
ok '.verdict=="accepted" and .env_commit=="'$M12'" and .build=="lake" and .build_retry==1'
chk "[ -n \"\$(find $S12/$L/$LS/S_cx.trace -perm -u+w)\" ] && ! grep -q stale $S12/$L/$LS/S_cx.trace && lakein $S12 --no-build OMAStatements.S_cx >/dev/null" "stale trace: replaced by Lake's own, S_cx up to date ($(lsx $S12 S_cx))"
run stale-trace-after '' $'import OMAStatements.S_cx\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- r5 codex2'
ok '.verdict=="accepted" and .build=="skipped"'
# R3. two checks: c1 builds S_k2 and is in Lean (its imports not loaded yet); c2's build of S_k2 S_k3 is refused
# writing S_k2's .olean (a lost race), and its retry must not remove the S_k2 that c1 just built (r4 removed every
# file of every module named in Lake's log, and Lean then found no S_k2.olean: a fault for c1)
rm -f $H/lean.waiting $H/lean.go $H/lake.held
run c1 '' $'import OMAStatements.S_k2\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- LEANIMPORTS c1' > $H/bg.out &
b1=$!; n=$((n+1))   # (run's counter: it ran in a subshell)
waitfor $H/lean.waiting
k2=$(ino $S12/$L/$LS/S_k2.olean)
echo OMAStatements.S_k2 > $H/lake.hold; echo "$S12/$L/$LS/S_k2.olean" > $H/lake.fakedeny
run c2 '' $'import OMAStatements.S_k2\nimport OMAStatements.S_k3\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- c2' > $H/bg2.out &
b2=$!; n=$((n+1))
for _ in $(seq 150); do { [ -e $H/lake.held ] || ! kill -0 $b2 2>/dev/null; } && break; sleep 0.1; done
touch $H/lean.go; wait $b1; rm -f $H/lake.hold; wait $b2
OUT=$(sed -n 's/^== c1: //p' $H/bg.out); echo "== c1: $OUT"
ok '.verdict=="accepted" and .env_commit=="'$M12'" and .build=="lake"'
OUT=$(sed -n 's/^== c2: //p' $H/bg2.out); echo "== c2: $OUT"
ok '.verdict=="accepted" and .env_commit=="'$M12'" and .build=="lake" and .build_retry==1'
chk "[ \"\$(ino $S12/$L/$LS/S_k2.olean)\" = \"$k2\" ] && [ -s $S12/$L/$LS/S_k3.trace ] && [ ! -e $H/lake.held ]" "concurrent retry: c1's S_k2 left as it was (no rebuild), S_k3 built"
rm -f $H/lean.waiting $H/lean.go $H/lake.held $H/lake.fakedeny
# R4. a new snapshot while a Lake builds in the current one: nothing of the current one is made read-only, only its
# frozen modules are linked; what it built itself comes over by the harvest, once its build lock is free
lakein $S12 OMAStatements.S_k4 >/dev/null; lakein $S12 OMAStatements.S_dm >/dev/null; lakein $S12 OMAStatements.S_cb >/dev/null
echo o > $S12/$L/$LS/S_k5.olean   # (S_k5 being built: no trace yet)
exec 6<"$S12/.lts/use.lock"; flock -s 6   # a check pinned to M12
exec 5>>"$S12/.lts/build.lock"; flock 5   # its Lake running
setmain $M13; sync; S13=$SP/$M13
chk "[ \"\$(readlink $SS/fcmain)\" = $S13 ] && [ \"\$(find $S12/$L/$LS/S_k4.trace $S12/$L/$LS/S_k4.olean $S12/$L/$LS/S_k5.olean -perm -u+w | wc -l)\" = 3 ]" "new snapshot made while a Lake runs in M12: M12's own files still writable"
chk "[ -z \"\$(lsx $S13 S_k4)\" ] && [ -z \"\$(lsx $S13 S_k5)\" ] && [ -s $S13/$L/$LS/S_q.trace ] && [ \"\$(ino $S13/$L/$LS/S_q.olean)\" = \"\$(ino $S12/$L/$LS/S_q.olean)\" ] && grep -q 'seed: {\"linked\"' $H/fcsync.out" "M13: M12's own S_k4 and the unfinished S_k5 not linked, the frozen S_q linked ($(lsx $S13 S_k4))"
exec 5>&-; sync
chk "[ -s $S13/$L/$LS/S_k4.trace ] && [ \"\$(ino $S13/$L/$LS/S_k4.trace)\" = \"\$(ino $S12/$L/$LS/S_k4.trace)\" ] && [ -z \"\$(lsx $S13 S_k5)\" ] && [ -s $S13/$L/$LS/S_dm.trace ]" "M12's lock free: S_k4 and S_dm harvested into M13, the unfinished S_k5 not"
exec 6<&-
# R5. the header and the import closure. A changed module's importers are dropped when the import is written
# `/- c -/ import X` on one line (r4's header parser missed it: S_dm kept, stale, in M14)
setmain $M14; sync; S14=$SP/$M14
chk "[ ! -e $S14/$L/$LS/S_da.olean ] && [ ! -e $S14/$L/$LS/S_dm.olean ] && [ ! -e $S14/$L/$LS/S_dm.trace ]" "M14 (S_da changed): S_dm ('/- c -/ import OMAStatements.S_da') dropped too ($(lsx $S14 S_dm))"
# C imports B imports A: B shared by M14 and M15, A built anew in M15. C, built in M14 later, is not harvested into
# M15 (r4 checked the direct imports only), nor is S_cm (`/- c -/ import S_ca`); S_e (no import) is
exec 6<"$S14/.lts/use.lock"; flock -s 6
setmain $M15; sync; S15=$SP/$M15
chk "[ \"\$(ino $S15/$L/$LS/S_cb.trace)\" = \"\$(ino $S14/$L/$LS/S_cb.trace)\" ] && [ \"\$(ino $S15/$L/$LS/S_ca.olean)\" = \"\$(ino $S14/$L/$LS/S_ca.olean)\" ]" "S_ca, S_cb shared by M14 and M15"
sleep 1; lakein $S14 OMAStatements.S_cc >/dev/null; lakein $S14 OMAStatements.S_cm >/dev/null; lakein $S14 OMAStatements.S_e >/dev/null
rm -f $S15/$L/$LS/S_ca.*; touch $H/lake.nondet; lakein $S15 OMAStatements.S_ca >/dev/null; rm -f $H/lake.nondet
sync
chk "[ -s $S14/$L/$LS/S_cc.trace ] && [ ! -e $S15/$L/$LS/S_cc.trace ] && [ ! -e $S15/$L/$LS/S_cm.trace ] && [ -s $S15/$L/$LS/S_e.trace ]" "harvest: S_cc (via S_cb to S_ca, built anew) and S_cm not linked, S_e linked ($(lsx $S15 S_cc)|$(lsx $S15 S_cm))"
# (a check then builds them in M15; S_cb, shared with M14, is stale here since S_ca was built anew: Lake is refused
# writing its read-only trace, and the retry's repair removes that trace, here only, and builds it again)
run closure-check '' $'import OMAStatements.S_cc\nimport OMAStatements.S_cm\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- r5 closure'
ok '.verdict=="accepted" and .env_commit=="'$M15'" and .build=="lake" and .build_retry==1'
chk "[ -s $S15/$L/$LS/S_cc.trace ] && [ -n \"\$(find $S15/$L/$LS/S_cb.trace -perm -u+w)\" ] && [ \"\$(ino $S15/$L/$LS/S_cb.trace)\" != \"\$(ino $S14/$L/$LS/S_cb.trace)\" ] && [ -z \"\$(find $S14/$L/$LS/S_cb.trace -perm /222)\" ]" "closure: S_cb rebuilt in M15 as new files, M14's untouched"
exec 6<&-; sync
# the header parser (lts-snap header) on the forms Lean 4.33.1 reads (`lean --deps`, checked in test/snap-lake.sh)
hp=$(python3 -I - /srv/lts/bin/lts-snap <<'EOP'
import runpy, sys
h = runpy.run_path(sys.argv[1], run_name="lts_snap").get("header")
cases = [("import A.B\n", ["A.B"], True), ("/- c -/ import A\n", ["A"], True), ("module\n/-! doc -/\nimport A\n", [], True),
         ("prelude\nimport A\nimport B\n", ["A", "B"], True), ("module\nimport A\npublic import B\nmeta import C\nimport all D\n", ["A", "B", "C", "D"], True),
         ("import A B\n", ["A"], True), ("-- x\n/- a /- nested -/ -/import A--y\nimport\n  B\n", ["A", "B"], True),
         ("import «A».b\n", ["«A».b"], True), ("import A\ndef x := 1\nimport B\n", ["A"], True), ("import A/- x -/import B\n", ["A", "B"], True),
         ("module module\nimport A\n", [], True), ("meta public import A\n", [], True), ("import A\r\nimport B\r\n", ["A", "B"], True),
         ("import\tA\n", [], False), ("\ufeffimport A\n", [], False), ("import A\n/-\nimport B\n", ["A"], False),
         ("import A,\n", [], False), ("/--/ import A\n", [], False), ("import\n", [], False)]
bad = [c for c in cases if h is None or h(c[0]) != (c[1], c[2])]
print("ok" if not bad else "wrong: %r" % [(c[0], h and h(c[0])) for c in bad])
EOP
)
chk "[ \"$hp\" = ok ]" "header parser: $hp"
setmain $M5
sed 's/^/   fcsync: /' $H/fcsync.out
echo "PASS $pass FAIL $fail"
