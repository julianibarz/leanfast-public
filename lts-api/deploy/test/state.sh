#!/bin/bash
# The production sequence on run.sh's fake /srv/lts tree (stub Lean/lint/lake; run run.sh once first):
#   bash state.sh /path/to/deploy [OLD_REF]
# 1. the legacy in-place layout, made by the OLD scripts (OLD_REF, default origin/lts-want-fix: lts-fcsync makes the
#    omamain worktree, lts-prebuild its log, lists and unit log, lts-check a check);
# 2. lts-state-migrate: everything lts writes moves to /srv/lts/state, root's links at the old paths, /srv/lts root's;
#    the new scripts (lts-check, lts-prebuild queued and all, with the heavy pass of 10c98c8) then write only there;
# 3. snapshots switched on (the real lts-fcsync and lts-snap): pinned checks, a prebuild in the current snapshot;
# 4. lts-state-rollback: the current snapshot becomes the in-place workspace, main's worktree is back;
# 5. the OLD lts-check, lts-fcsync, lts-prebuild and lts-kill run unchanged and write nothing directly in /srv/lts.
# The legacy fcmain/omamain dirs, the stub lts-fcsync and lake, main's ref and lean_path_fcmain are set aside and put
# back at the end. Everything runs as root (LTS_USER=root), so ownership is checked only for root's links and /srv/lts.
# shellcheck disable=SC2015,SC2086  # A && pass || fail; test paths have no spaces
set -u
D=$(readlink -f "$1"); OLDREF=${2:-origin/lts-want-fix}; H=/tmp/ltsh; export PATH=$H/pbin:$PATH
R=/srv/lts SS=/srv/lts/state REPO=/srv/lts/oma.git LAKE=/mnt/oma/elan/bin/lake
L=.lake/build/lib/lean
pass=0 fail=0 n=2000
chk() { if eval "$1"; then pass=$((pass+1)); else fail=$((fail+1)); echo "   FAIL: $2"; fi; }
ok() { if jq -e "$1" <<< "$OUT" >/dev/null; then pass=$((pass+1)); else fail=$((fail+1)); echo "   FAIL: $1"; fi; }
G=(git -C "$REPO" -c commit.gpgsign=false)
[ -L $R/fcmain ] || [ -e $SS ] && { echo "legacy layout expected (run.sh's fake tree, no state dir)" >&2; exit 2; }
OLDMAIN=$("${G[@]}" rev-parse refs/heads/main)
OLD=$(mktemp -d)
for f in lts-check lts-fcsync lts-prebuild lts-kill; do
  git -C "$D" show "$OLDREF:lts-api/deploy/$f" > $OLD/$f || { echo "no $f in $OLDREF" >&2; exit 2; }; chmod +x $OLD/$f; done
# ---- set aside, install ----
mv -T $R/fcmain $R/fcmain.state-test; mv -T $R/omamain $R/omamain.state-test
cp $R/bin/lts-fcsync $H/lts-fcsync.state-saved; cp $R/lean_path_fcmain $H/lean_path.state-saved; cp $LAKE $H/lake.state-saved
cleanup() {
  for n in fcmain omamain work fcwant fcsync.lock fcmain.lock prebuild.log prebuild.skip prebuild.heavy prebuild.unit.log; do
    if [ -L $R/$n ]; then rm -f $R/$n; fi; done
  rm -rf $SS $R/fcmain $R/omamain $R/fcmain.lock $R/prebuild.log $R/prebuild.skip $R/prebuild.heavy $R/prebuild.unit.log
  mkdir -p $R/work $R/fcwant
  mv -T $R/fcmain.state-test $R/fcmain; mv -T $R/omamain.state-test $R/omamain
  cp $H/lts-fcsync.state-saved $R/bin/lts-fcsync; cp $H/lean_path.state-saved $R/lean_path_fcmain; cp $H/lake.state-saved $LAKE
  rm -f $R/bin/lts-snap $R/bin/lts-prebuild; "${G[@]}" update-ref refs/heads/main "$OLDMAIN"; "${G[@]}" worktree prune; rm -rf "$OLD"
}
trap cleanup EXIT
rm -rf $R/work $R/fcwant; mkdir -p $R/work $R/fcwant; rm -f $R/audit.key $R/audit_allow_bare $R/parity_checksh
echo "$R/fcmain/.lake/build/lib/lean:/mnt/oma/fc/.lake/packages/mathlib/.lake/build/lib/lean" > $R/lean_path_fcmain
REL=$(cat $R/leanfast_rel); cp $D/test/lean.stub "$REL/bin/lean"; cp $D/test/lean.stub $H/stubs/lean; cp $D/test/lint.stub.py $H/stubs/lint.py
# lake: as the fake tree's stub, plus S_heavy's lean killed for memory (exit 137) unless it is built alone, and
# S_bad failing always, S_rod refused writing its trace (r5: Lake's "permission denied", a lost race); held while
# /tmp/ltsh/lake.hold exists and names its workspace (and, when it names a module too, the build is of that module;
# lake.held then says which)
cat > $LAKE <<'EOS'
#!/bin/bash
echo "lake $*" >> /tmp/ltsh/lake.log
{ read -r hw hm < /tmp/ltsh/lake.hold; } 2>/dev/null
if [ "${hw:-}" = "$PWD" ] && { [ -z "${hm:-}" ] || [[ " $* " == *" $hm "* ]]; }; then
  echo "$PWD $*" > /tmp/ltsh/lake.held; while [ -e /tmp/ltsh/lake.hold ]; do sleep 0.1; done; fi
shift; rc=0
for m in "$@"; do
  case $m in
    *.S_bad) echo "✖ [1/3] Building $m (1.0s)"; echo "error: ./$m.lean:1:0: unknown identifier"; rc=1; continue;;
    *.S_rod) echo "✖ [1/1] Building $m"; echo "error: permission denied (error code: 13)"; echo "  file: $PWD/.lake/build/lib/lean/OMAStatements/S_rod.trace"; rc=1; continue;;
    *.S_heavy) if [ $# -gt 1 ]; then echo "✖ [2/3] Building $m (61s)"; echo "error: Lean exited with code 137"; rc=1; continue; fi;;
  esac
  f=${m//«/}; f=${f//»/}; f=.lake/build/lib/lean/$(tr . / <<< "$f"); mkdir -p "${f%/*}"; echo o > "$f.olean"; echo t > "$f.trace"
done
exit $rc
EOS
chmod +x $LAKE
# ---- main's commits: M1 (sa, sb, heavy, bad; rx imports sa), M2 (+ snew), M3 (+ sd) ----
WT=$(mktemp -d); IDX=$(mktemp -u)
mkdir -p $WT/tools $WT/data $WT/statements $WT/reductions
cp $H/stubs/lint.py $H/stubs/prooflen.py $H/stubs/oma_audit.lean $H/stubs/check.sh $WT/tools/
echo '{}' > $WT/data/catalog.json
for s in sa sb heavy bad; do echo "def S_$s : Nat := 1" > $WT/statements/$s.lean; done
printf 'import OMAStatements.S_sa\ndef R_rx : Nat := S_sa + 1\n' > $WT/reductions/rx.lean
commit() {
  local t; t=$(GIT_INDEX_FILE=$IDX git --git-dir=$REPO --work-tree=$WT add -A && GIT_INDEX_FILE=$IDX git --git-dir=$REPO write-tree)
  GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=a@b GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=a@b "${G[@]}" commit-tree "$t" -p "$2" -m "$1"; }
M1=$(commit M1 $OLDMAIN)
echo 'def S_snew : Nat := 5' > $WT/statements/snew.lean; echo 'def S_pf : Nat := 5' > $WT/statements/pf.lean
for s in q6 hm rod; do echo "def S_$s : Nat := 1" > $WT/statements/$s.lean; done; M2=$(commit M2 $M1)
echo 'def S_sd : Nat := 4' > $WT/statements/sd.lean; M3=$(commit M3 $M2)
# r5: M4, M5, M6: one statement more each (new snapshots while prebuild units run)
echo 'def S_x4 : Nat := 4' > $WT/statements/x4.lean; M4=$(commit M4 $M3)
echo 'def S_x5 : Nat := 4' > $WT/statements/x5.lean; M5=$(commit M5 $M4)
echo 'def S_x6 : Nat := 4' > $WT/statements/x6.lean; M6=$(commit M6 $M5)
rm -rf $WT $IDX
setmain() { "${G[@]}" update-ref refs/heads/main "$1"; }
run() {  # run NAME CHECK META_EXTRA FILE_CONTENT
  n=$((n+1)); local id; id=$(printf 'j_%024x' $n)
  OUT=$(printf '%s' "$4" | "$2" "{\"job_id\":\"$id\",\"path\":\"proofs/s$n.lean\"$3}")
  echo "== $1: $OUT"
}
# nothing but links made or changed directly in /srv/lts since the marker
nonew() { local x; x=$(find $R -mindepth 1 -maxdepth 1 -newer $H/state.mark ! -type l ! -name bin ! -name state); [ -z "$x" ] || echo "$x"; }
links_ok() { local n; for n in fcmain omamain work fcwant fcsync.lock fcmain.lock prebuild.log prebuild.skip prebuild.heavy prebuild.unit.log; do
    [ -L $R/$n ] && [ "$(readlink $R/$n)" = state/$n ] && [ "$(stat -c %U $R/$n)" = root ] && [ -e $SS/$n ] || { echo "link $n"; return 1; }; done; }
P1=$'import Mathlib\ntheorem OMA.solution : type_of% @Foo.bar := trivial'
MEM=$(mktemp); echo 'MemAvailable:   67108864 kB' > $MEM
# lts-prebuild-feed's world: systemctl (nothing active), systemd-run (records its args, runs the command with the list
# on stdin), sqlite3 (the queued jobs' contents), bwrap (records the binds, then the stub); /run is $FB/run
FB=$(mktemp -d); mkdir -p $FB/bin $FB/run
printf '%s\n' '#!/bin/bash' 'exit 3' > $FB/bin/systemctl
cat > $FB/bin/systemd-run <<EOS
#!/bin/bash
echo "\$*" > $FB/systemd-run.args; in=''
while [ \$# -gt 0 ]; do case \$1 in --quiet|--collect) shift;; --unit) shift 2;; -p) [[ \$2 == StandardInput=file:* ]] && in=\${2#StandardInput=file:}; shift 2;; *) break;; esac; done
exec "\$@" < "\$in"
EOS
cat > $FB/bin/sqlite3 <<EOS
#!/bin/bash
echo "\$*" > $FB/sqlite3.args; cat $FB/jobs
EOS
cat > $FB/bin/bwrap <<EOS
#!/bin/bash
echo "\$*" > $FB/bwrap.args; a=("\$@"); for ((k=0; k<\${#a[@]}; k++)); do [ "\${a[k]}" = --bind ] && echo "\${a[k+1]} \${a[k+2]}" >> $FB/binds; done
exec $H/pbin/bwrap "\$@"
EOS
chmod +x $FB/bin/*
feed() { PATH=$FB/bin:$PATH LTS_USER=root LTS_RUN=$FB/run bash $D/lts-prebuild-feed; }
# setupjson <workspace> <module>: an old setup.json beside a built module (swept), and one of an unbuilt module (kept)
setupjson() { mkdir -p $1/.lake/build/ir/OMAStatements $1/$L/OMAStatements; touch -d '-1 hour' $1/.lake/build/ir/OMAStatements/$2.setup.json $1/.lake/build/ir/OMAStatements/S_nobuild.setup.json; touch $1/$L/OMAStatements/$2.trace; }

# ---- 1. the legacy layout, made by the old scripts ----
mkdir -p $R/fcmain/OMAStatements $R/fcmain/OMAReductions $R/fcmain/$L
cp $OLD/lts-fcsync $R/bin/lts-fcsync
setmain $M1; $OLD/lts-fcsync > /dev/null 2>&1; rc=$?
chk "[ $rc = 0 ] && [ \"\$(cat $R/fcmain/.oma-main)\" = $M1 ] && [ -e $R/omamain/.git ] && [ -f $R/omamain/tools/lint.py ] && [ -f $R/fcmain/OMAStatements/S_heavy.lean ] && [ -f $R/fcmain.lock ]" "old lts-fcsync: legacy fcmain and main's worktree"
echo OMAStatements.S_sa | bash $OLD/lts-prebuild queued; rc=$?
chk "[ $rc = 0 ] && [ -s $R/fcmain/$L/OMAStatements/S_sa.trace ] && grep -q 'queued: 1 modules, exit 0' $R/prebuild.log && [ -f $R/prebuild.skip ] && [ -f $R/prebuild.heavy ] && [ -f $R/prebuild.unit.log ]" "old lts-prebuild: its log, lists and unit log in /srv/lts"
echo OMAStatements.S_old_skipped >> $R/prebuild.skip
run old-legacy $OLD/lts-check '' "$P1"
ok '.verdict=="accepted" and .env_commit=="'$M1'"'

# ---- 2. lts-state-migrate, then the new scripts in the state dir ----
LTS_USER=root $D/lts-state-migrate > $H/state-migrate.out 2>&1; rc=$?
sed 's/^/   /' $H/state-migrate.out
chk "[ $rc = 0 ] && [ -d $SS/fcmain ] && [ ! -L $SS/fcmain ] && [ \"\$(cat $SS/fcmain/.oma-main)\" = $M1 ] && [ \"\$(readlink -f $R/fcmain)\" = $SS/fcmain ]" "migrate: the legacy fcmain moved into the state dir"
chk "[ \"\$(git -C $SS/omamain rev-parse HEAD)\" = $M1 ] && \"\${G[@]}\" worktree list | grep -q \"^$SS/omamain \"" "migrate: main's worktree moved and repaired"
chk "links_ok" "migrate: root's links at the old paths for every file lts wrote there"
chk "grep -q 'queued: 1 modules' $SS/prebuild.log && grep -qx OMAStatements.S_old_skipped $SS/prebuild.skip && [ \"\$(stat -c '%U %a' $R)\" = 'root 755' ]" "migrate: log and lists kept; /srv/lts root's"
LTS_USER=root $D/lts-state-migrate > $H/state-migrate2.out 2>&1; rc=$?
chk "[ $rc = 0 ] && links_ok && ! grep -q moved $H/state-migrate2.out" "migrate again: nothing to do"
cp $D/lts-fcsync $D/lts-snap $D/lts-prebuild $R/bin/; chmod 755 $R/bin/lts-prebuild
touch $H/state.mark; sleep 1
run new-legacy-state $D/lts-check '' "$P1 -- new"
ok '.verdict=="accepted" and .env_commit=="'$M1'" and .env_pinned==false'
run new-legacy-state-import $D/lts-check '' $'import OMAStatements.S_sb\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- import'
ok '.verdict=="accepted" and .build=="lake"'
echo OMAStatements.S_sa | bash $D/lts-prebuild queued   # already built: nothing to do
rm -f $H/lake.log
LTS_MEMINFO=$MEM bash $D/lts-prebuild all 10; rc=$?
echo "   prebuild.log: $(tail -6 $SS/prebuild.log | tr '\n' '|')"
chk "[ $rc = 0 ] && grep -qx OMAStatements.S_heavy $SS/prebuild.heavy && grep -qx OMAStatements.S_bad $SS/prebuild.skip && ! grep -qx OMAStatements.S_heavy $SS/prebuild.skip" "prebuild all: the OOM-killed module on the heavy list, the failed one skipped"
chk "[ -s $SS/fcmain/$L/OMAStatements/S_heavy.trace ] && [ -s $SS/fcmain/$L/OMAReductions/R_rx.trace ] && grep -q 'heavy: OMAStatements.S_heavy exit 0' $SS/prebuild.log && grep -qx 'lake build OMAStatements.S_heavy' $H/lake.log" "prebuild all: heavy pass builds it alone"
chk "[ $SS/prebuild.unit.log -nt $H/state.mark ] && grep -q '1 failed, 1 heavy' $SS/prebuild.log" "prebuild all: unit log (lake's output, read for exit 137) and counts in the state dir"
setupjson $SS/fcmain S_sa; printf '%s\n' 'import OMAStatements.S_sd' 'import Mathlib' > $FB/jobs; rm -f $FB/systemd-run.args
feed; rc=$?
chk "[ $rc = 0 ] && [ ! -e $SS/fcmain/.lake/build/ir/OMAStatements/S_sa.setup.json ] && [ -e $SS/fcmain/.lake/build/ir/OMAStatements/S_nobuild.setup.json ] && grep -q -- '-readonly $R/api/lts.db' $FB/sqlite3.args && [ \"\$(cat $FB/run/lts-prebuild-queued.list)\" = OMAStatements.S_sd ] && grep -q 'User=root .* $R/bin/lts-prebuild queued' $FB/systemd-run.args" "feed, legacy workspace in the state dir: swept, queued list in /run, lts-prebuild queued started"
chk "[ -z \"\$(nonew)\" ]" "new scripts wrote nothing directly in /srv/lts ($(nonew))"

# ---- 3. snapshots on ----
mkdir $SS/snap; $R/bin/lts-fcsync > $H/state-fcsync.out 2>&1; rc=$?
chk "[ $rc = 0 ] && [ \"\$(readlink -f $R/fcmain)\" = $SS/snap/$M1 ] && [ -d $SS/fcmain.base ] && [ -s $SS/snap/$M1/$L/OMAStatements/S_heavy.trace ]" "snapshots on: snap/M1 from the legacy workspace ($(tail -1 $H/state-fcsync.out))"
run snap-pinned $D/lts-check '' "$P1 -- snap"
ok '.verdict=="accepted" and .env_commit=="'$M1'" and .env_pinned==true'
setmain $M2; $R/bin/lts-fcsync >> $H/state-fcsync.out 2>&1
echo OMAStatements.S_snew | bash $D/lts-prebuild queued; rc=$?
chk "[ $rc = 0 ] && [ \"\$(readlink -f $R/fcmain)\" = $SS/snap/$M2 ] && [ -s $SS/snap/$M2/$L/OMAStatements/S_snew.trace ] && grep -q 'queued: 1 modules, exit 0' $SS/prebuild.log && [ -f $SS/prebuild.queued.log ]" "prebuild queued builds in the current snapshot, logs in the state dir"
# the prebuild binds the snapshot it pinned (resolved), never the link: a flip between units moves the next unit
rm -f $FB/binds; echo 'def S_snew2 : Nat := 5' > $SS/snap/$M2/OMAStatements/S_snew2.lean
echo OMAStatements.S_snew2 | PATH=$FB/bin:$PATH LEAN_NUM_THREADS=8 bash $D/lts-prebuild queued
chk "[ \"\$(cat $FB/binds)\" = '$SS/snap/$M2/.lake $SS/snap/$M2/.lake' ] && [ -s $SS/snap/$M2/$L/OMAStatements/S_snew2.trace ]" "prebuild binds the resolved snapshot's .lake ($(cat $FB/binds 2>/dev/null))"
chk "grep -q -- '--chdir $SS/snap/$M2 env -i .* LEAN_NUM_THREADS=8 lake build OMAStatements.S_snew2' $FB/bwrap.args" "prebuild: LEAN_NUM_THREADS (the drop-in's 8) reaches lake through env -i"
setupjson $SS/snap/$M2 S_snew; printf '%s\n' 'import OMAReductions.R_rx' > $FB/jobs
feed; rc=$?
chk "[ $rc = 0 ] && [ ! -e $SS/snap/$M2/.lake/build/ir/OMAStatements/S_snew.setup.json ] && [ -e $SS/snap/$M2/.lake/build/ir/OMAStatements/S_nobuild.setup.json ] && [ \"\$(cat $FB/run/lts-prebuild-queued.list)\" = OMAReductions.R_rx ]" "feed, snapshots: swept in the current snapshot, queued list"
# fcmain pointed outside snap/ (lts controls the link): no sweep there
V=$(mktemp -d); setupjson $V S_sa; : > $FB/jobs; ln -sfn $V $SS/.fcmain.t && mv -Tf $SS/.fcmain.t $SS/fcmain
feed 2> $FB/feed.err; rc=$?
ln -sfn $SS/snap/$M2 $SS/.fcmain.t && mv -Tf $SS/.fcmain.t $SS/fcmain
chk "[ $rc = 0 ] && [ -e $V/.lake/build/ir/OMAStatements/S_sa.setup.json ] && grep -q 'not a snapshot' $FB/feed.err" "feed: fcmain outside the state dir's snap/ is not swept"
rm -rf $V
# r4: main moves on during a prebuild unit: the unit is stopped (not left building in the old snapshot, whose harvest
# waits for its build lock) and built again in the new snapshot; then main goes back to M2 for the rollback below
echo "$SS/snap/$M2" > $H/lake.hold
echo OMAStatements.S_pf | bash $D/lts-prebuild queued & pb=$!
sleep 2; setmain $M3; $R/bin/lts-fcsync >> $H/state-fcsync.out 2>&1
wait $pb; rc=$?; rm -f $H/lake.hold
chk "[ $rc = 0 ] && [ \"\$(readlink -f $R/fcmain)\" = $SS/snap/$M3 ] && [ -s $SS/snap/$M3/$L/OMAStatements/S_pf.trace ] && tail -1 $SS/prebuild.log | grep -q 'queued: 1 modules, exit 0'" "prebuild: main moved during a unit: stopped, built in the new snapshot ($(tail -1 $SS/prebuild.log))"
# r5 P3: main moves on right after a unit started, before setsid made its process group (a slow setsid here): r4's
# `kill -- -$p` found no group, and the unit ran on in the old snapshot (here: held for good). Now the pid is
# signalled too, and KILL follows TERM after 15 s
SD=$(mktemp -d); printf '%s\n' '#!/bin/bash' "touch $H/setsid.started; sleep 3" 'exec /usr/bin/setsid "$@"' > $SD/setsid; chmod +x $SD/setsid
rm -f $H/setsid.started $H/lake.held; echo "$SS/snap/$M3" > $H/lake.hold
echo OMAStatements.S_q6 | PATH=$SD:$PATH bash $D/lts-prebuild queued & pb=$!
waitfile() { local _; for _ in $(seq 150); do [ -e "$1" ] && return 0; sleep 0.1; done; return 1; }
waitfile $H/setsid.started; setmain $M4; $R/bin/lts-fcsync >> $H/state-fcsync.out 2>&1
for _ in $(seq 200); do kill -0 $pb 2>/dev/null || break; sleep 0.1; done
kill -0 $pb 2>/dev/null; alive=$?; rm -f $H/lake.hold; wait $pb; rc=$?
chk "[ $alive = 1 ] && [ $rc = 0 ] && [ -s $SS/snap/$M4/$L/OMAStatements/S_q6.trace ] && [ ! -e $H/lake.held ] && tail -1 $SS/prebuild.log | grep -q 'queued: 1 modules, exit 0'" "prebuild: a unit stopped before its process group existed, then built in M4 ($(tail -1 $SS/prebuild.log))"
rm -rf $SD $H/setsid.started
# r5 P1: `all` lets the old snapshot go (its use lock) while it waits for the harvest after main moved on (r4 held it
# through the 150 s wait); P2: the heavy pass does the same (r4 built again at once), and a lost race there puts the
# module on no skip list (S_rod: "permission denied")
rm -f $H/lake.held; echo "$SS/snap/$M4" > $H/lake.hold
printf '%s\n' OMAStatements.S_hm OMAStatements.S_rod >> $SS/prebuild.heavy
: > $SS/prebuild.log
MOVED_WAIT=5 LTS_MEMINFO=$MEM bash $D/lts-prebuild all 10 & pb=$!
waitfile $H/lake.held; setmain $M5; $R/bin/lts-fcsync >> $H/state-fcsync.out 2>&1
for _ in $(seq 100); do grep -q 'all: main moved on' $SS/prebuild.log && break; sleep 0.1; done; sleep 0.5
u4=free; if [ -e $SS/snap/$M4/.lts/use.lock ]; then flock -xn $SS/snap/$M4/.lts/use.lock true || u4=held; fi
chk "grep -q 'all: main moved on' $SS/prebuild.log && [ $u4 = free ]" "prebuild all: M4 let go while waiting after main moved on ($u4; $(grep 'moved' $SS/prebuild.log | tail -1))"
rm -f $H/lake.held; echo "$SS/snap/$M5 OMAStatements.S_hm" > $H/lake.hold
waitfile $H/lake.held; setmain $M6; $R/bin/lts-fcsync >> $H/state-fcsync.out 2>&1
for _ in $(seq 100); do grep -q 'heavy: OMAStatements.S_hm: main moved on' $SS/prebuild.log && break; sleep 0.1; done; sleep 0.5
u5=free; if [ -e $SS/snap/$M5/.lts/use.lock ]; then flock -xn $SS/snap/$M5/.lts/use.lock true || u5=held; fi
chk "grep -q 'heavy: OMAStatements.S_hm: main moved on' $SS/prebuild.log && [ $u5 = free ] && [ ! -s $SS/snap/$M6/$L/OMAStatements/S_hm.trace ]" "prebuild heavy: main moved on: M5 let go, a wait before S_hm again ($u5)"
for _ in $(seq 300); do kill -0 $pb 2>/dev/null || break; sleep 0.1; done
rm -f $H/lake.hold; wait $pb; rc=$?
echo "   prebuild.log: $(tail -8 $SS/prebuild.log | tr '\n' '|')"
chk "[ $rc = 0 ] && [ -s $SS/snap/$M6/$L/OMAStatements/S_hm.trace ] && ! grep -qx OMAStatements.S_hm $SS/prebuild.skip && ! grep -qx OMAStatements.S_rod $SS/prebuild.skip && grep -q 'heavy: OMAStatements.S_rod hit a read-only' $SS/prebuild.log" "prebuild heavy: S_hm built in M6; neither it nor S_rod (permission denied) on the skip list"
rm -f $H/lake.held
setmain $M2; $R/bin/lts-fcsync >> $H/state-fcsync.out 2>&1
chk "[ \"\$(readlink -f $R/fcmain)\" = $SS/snap/$M2 ] && [ -s $SS/snap/$M2/$L/OMAStatements/S_snew.trace ]" "main back to M2"
chk "[ -z \"\$(nonew)\" ]" "nothing written directly in /srv/lts with snapshots ($(nonew))"

# ---- 4. lts-state-rollback ----
LTS_USER=root $D/lts-state-rollback > $H/state-rollback.out 2>&1; rc=$?
sed 's/^/   /' $H/state-rollback.out
chk "[ $rc = 0 ] && [ -d $SS/fcmain ] && [ ! -L $SS/fcmain ] && [ \"\$(cat $SS/fcmain/.oma-main)\" = $M2 ] && [ ! -e $SS/fcmain/.lts ] && [ ! -e $SS/fcmain/.oma ] && [ ! -e $SS/snap ] && ls -d $SS/snap.off.* >/dev/null" "rollback: snapshot M2 is the in-place workspace, snap/ set aside"
chk "[ -w $SS/fcmain/$L/OMAStatements/S_snew.olean ] && [ -n \"\$(find $SS/fcmain/$L -type f -perm -u+w | head -1)\" ] && [ -z \"\$(find $SS/fcmain -path $SS/fcmain/.lake/packages -prune -o -type f ! -perm -u+w -print | head -1)\" ]" "rollback: the workspace is writable again"
chk "[ \"\$(git -C $SS/omamain rev-parse HEAD)\" = $M2 ] && [ -f $R/omamain/tools/lint.py ] && [ -f $R/omamain/statements/snew.lean ]" "rollback: main's worktree at M2"
chk "links_ok && [ \"\$(stat -c '%U %a' $R)\" = 'root 755' ]" "rollback: links at the old paths, /srv/lts root's"
LTS_USER=root $D/lts-state-rollback > $H/state-rollback2.out 2>&1; rc=$?
chk "[ $rc = 0 ] && links_ok && [ \"\$(cat $SS/fcmain/.oma-main)\" = $M2 ]" "rollback again: nothing to do ($(tail -1 $H/state-rollback2.out))"

# ---- 5. the old scripts on the rolled-back tree ----
cp $OLD/lts-fcsync $R/bin/lts-fcsync; rm -f $R/bin/lts-snap
touch $H/state.mark; sleep 1
run old-after-rollback $OLD/lts-check '' "$P1 -- old"
ok '.verdict=="accepted" and .env_commit=="'$M2'"'
setmain $M3; $OLD/lts-fcsync > /dev/null 2>&1; rc=$?
chk "[ $rc = 0 ] && [ \"\$(cat $R/fcmain/.oma-main)\" = $M3 ] && [ -f $SS/fcmain/OMAStatements/S_sd.lean ] && [ \"\$(git -C $SS/omamain rev-parse HEAD)\" = $M3 ]" "old lts-fcsync updates the workspace and worktree in place"
run old-import $OLD/lts-check '' $'import OMAStatements.S_sd\ntheorem OMA.solution : type_of% @Foo.bar := trivial -- old import'
ok '.verdict=="accepted" and .env_commit=="'$M3'" and .build=="lake"'
chk "[ -s $SS/fcmain/$L/OMAStatements/S_sd.trace ] && [ $SS/fcmain.lock -nt $H/state.mark ]" "old lts-check builds in place, under the lock through the link"
echo 'def S_q : Nat := 1' > $SS/fcmain/OMAStatements/S_q.lean
echo OMAStatements.S_q | bash $OLD/lts-prebuild queued; rc=$?
chk "[ $rc = 0 ] && [ -s $SS/fcmain/$L/OMAStatements/S_q.trace ] && [ \"\$(tail -1 $SS/prebuild.log | grep -c 'queued: 1 modules, exit 0')\" = 1 ] && [ $SS/prebuild.unit.log -nt $H/state.mark ]" "old lts-prebuild writes its log and unit log through the links"
$OLD/lts-kill j_000000000000000000000abc; rc=$?
chk "[ $rc = 0 ]" "old lts-kill"
chk "[ -z \"\$(nonew)\" ] && [ \"\$(stat -c '%U %a' $R)\" = 'root 755' ]" "old scripts wrote nothing directly in /srv/lts ($(nonew))"
rm -rf $MEM $FB
echo "PASS $pass FAIL $fail"
