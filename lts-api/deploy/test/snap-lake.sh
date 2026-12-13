#!/bin/bash
# lts-fcsync snapshots with the REAL Lake/Lean (no stubs): bash snap-lake.sh /path/to/deploy LEAN_BIN_DIR
# Runs as root; every snapshot, build and Lake call runs as an unprivileged user (ltst; file modes matter: shared
# build outputs are read-only). Checks: unchanged modules stay built across commits (hardlinked, Lake: up to date),
# changed modules and their importers are rebuilt, a removed module leaves no .olean, the old snapshot is never
# written through a link, modules built in an old snapshot are harvested into the current one, unused snapshots go,
# a commit that only adds a proof makes no snapshot. STATE=1: the same in the state dir ($R/state, lts-state-migrate).
# shellcheck disable=SC2015,SC2016,SC2034,SC2086  # A && pass || fail; $vars expanded by the inner shell (or in chk's eval); test paths have no spaces
set -u
D=$1 LB=$2
U=ltst; id $U >/dev/null 2>&1 || useradd -m $U
R=/tmp/lkroot; rm -rf $R; mkdir -p $R; chown $U $R
S=$R; if [ "${STATE:-0}" = 1 ]; then S=$R/state; mkdir $S; chown $U $S; fi
pass=0 fail=0
chk() { if eval "$1"; then pass=$((pass+1)); else fail=$((fail+1)); echo "   FAIL: $2"; fi; }
as() { su $U -s /bin/bash -c "export PATH=$LB:/usr/bin:/bin LTS_ROOT=$R; $1"; }
# open-math-agents main: K1 (sa, sb, sc, rx imports sa, ry imports sb), K2 (sa changed), K3 (sb and ry removed)
as "git init -q --bare $R/oma.git && git init -q $R/src && cd $R/src && git config user.email t@t && git config user.name t && git config commit.gpgsign false
  mkdir -p tools data statements reductions && echo lint > tools/lint.py && echo '{}' > data/catalog.json
  echo 'def S_sa : Nat := 1' > statements/sa.lean; echo 'def S_sb : Nat := 2' > statements/sb.lean; echo 'def S_sc : Nat := 3' > statements/sc.lean
  printf 'import OMAStatements.S_sa\ndef R_rx : Nat := S_sa + 1\n' > reductions/rx.lean
  printf 'import OMAStatements.S_sb\ndef R_ry : Nat := S_sb + 1\n' > reductions/ry.lean
  echo 'def S_sd : Nat := 4' > statements/sd.lean; printf 'import OMAStatements.S_sd\ndef R_rz : Nat := S_sd + 1\n' > reductions/rz.lean
  git add -A && git commit -qm K1 && git tag K1
  echo 'def S_sa : Nat := 7' > statements/sa.lean && git commit -qam K2 && git tag K2
  git rm -q statements/sb.lean reductions/ry.lean statements/sd.lean && git commit -qm K3 && git tag K3
  mkdir -p proofs && echo x > proofs/p.lean && git add -A && git commit -qm K4 && git tag K4
  git push -q $R/oma.git HEAD:refs/heads/main 'refs/tags/*:refs/tags/*'"
git config --global --add safe.directory "$R/oma.git" 2>/dev/null
K1=$(git -C $R/oma.git rev-parse K1) K2=$(git -C $R/oma.git rev-parse K2) K3=$(git -C $R/oma.git rev-parse K3) K4=$(git -C $R/oma.git rev-parse K4)
setmain() { as "git -C $R/oma.git update-ref refs/heads/main $1"; }
# the legacy workspace: a Lake project with the two merged libraries
as "mkdir -p $S/fcmain/OMAStatements $S/fcmain/OMAReductions $S/fcmain/.lake && cd $S/fcmain &&
  printf 'import Lake\nopen Lake DSL\npackage fcm\nlean_lib OMAStatements\nlean_lib OMAReductions\n' > lakefile.lean &&
  echo leanprover/lean4:v4.33.1 > lean-toolchain && mkdir $S/snap"
L=.lake/build/lib/lean
lk() { as "cd $1 && lake build ${*:2} 2>&1"; }
# r6 fix: a library of the base built with Lean's module system (as FormalConjectures is), before the migration:
# FCU.B is a `module` with a plain, a `meta` and an `import all` import ((public), (meta), (all) in its trace); FCU.D,
# not a module, imports it ((legacy)). The first snapshot must keep all four builds (r6 dropped them as "unsure").
as "cd $S/fcmain && printf 'lean_lib FCU\n' >> lakefile.lean && mkdir FCU &&
  printf 'module\npublic def fa : Nat := 1\n' > FCU/A.lean && printf 'module\npublic def fm : Nat := 2\n' > FCU/M.lean &&
  printf 'module\ndef fc : Nat := 3\n' > FCU/C.lean &&
  printf 'module\nimport FCU.A\nmeta import FCU.M\nimport all FCU.C\npublic def fb : Nat := 4\n' > FCU/B.lean &&
  printf 'import FCU.B\ndef fd : Nat := fb\n' > FCU/D.lean"
# and FCV.A whose trace names an import in a form Lake 4.33.1 never writes: unsure, so its build goes, and with it the
# builds of both importers, whichever order they are visited in (FCV.Y and FCV.B: before and after FCV.A in os.walk or not)
as "cd $S/fcmain && printf 'lean_lib FCV\n' >> lakefile.lean && mkdir FCV && printf 'import FCU.D\ndef va : Nat := 1\n' > FCV/A.lean &&
  printf 'import FCV.A\ndef vb : Nat := va\n' > FCV/B.lean && printf 'import FCV.A\ndef vy : Nat := va\n' > FCV/Y.lean"
o=$(lk $S/fcmain FCU.D FCV.B FCV.Y); as "sed -i 's/FCU.D transitive imports (legacy)/FCU.D transitive imports (weird)/' $S/fcmain/$L/FCV/A.trace"
chk "grep -q '(weird)' $S/fcmain/$L/FCV/A.trace" "FCV.A's trace given an unknown caption"
# and a top-level module (FCT.lean: lts-fcsync copies the workspace's top-level files into each snapshot, a new inode
# every time, as FormalConjecturesUtil.lean) built in the base; FCU.E imports it and is built only later, in K1
as "cd $S/fcmain && printf 'lean_lib FCT\n' >> lakefile.lean && printf 'def ft : Nat := 5\n' > FCT.lean && printf 'import FCT\ndef fe : Nat := ft\n' > FCU/E.lean"
o=$(lk $S/fcmain FCT); chk "echo \"\$o\" | grep -q 'Build completed successfully'" "top-level module FCT built in the legacy workspace ($o)"
o=$(lk $S/fcmain FCU.D); chk "echo \"\$o\" | grep -q 'Build completed successfully'" "module-system library built in the legacy workspace ($o)"
setmain "$K1"; as "$D/lts-fcsync" > /tmp/snaplake.1 2>&1
S1=$S/snap/$K1
chk "[ \"\$(readlink $S/fcmain)\" = $S1 ] && [ \"\$(readlink $S/omamain)\" = $S1/.oma ] && [ -d $S/fcmain.base ]" "migration: symlinks flipped to the first snapshot"
chk "[ -f $S1/OMAStatements/S_sa.lean ] && [ -f $S1/OMAReductions/R_rx.lean ] && [ -f $S1/.oma/tools/lint.py ] && [ \"\$(cat $S1/.oma-main)\" = $K1 ]" "K1 sources"
chk "[ -s $S1/$L/FCU/B.olean ] && [ -s $S1/$L/FCU/D.trace ] && grep -q '\"dep_unbuilt\": 2, \"unsure\": 1' /tmp/snaplake.1 && [ ! -e $S1/$L/FCV/A.olean ] && [ ! -e $S1/$L/FCV/B.olean ] && [ ! -e $S1/$L/FCV/Y.olean ] && [ -s $S/fcmain.base/$L/FCV/Y.olean ]" "first snapshot keeps the module-system builds; only FCV.A unsure, both its importers dropped ($(grep -o '\"dropped\".*' /tmp/snaplake.1))"
o=$(lk $S1 --no-build FCU.D); chk "echo \"\$o\" | grep -q 'up-to-date'" "Lake: FCU.D (and FCU.B) up to date in K1 without a build ($o)"
fti=$(python3 -I -c 'import runpy,sys; t=runpy.run_path(sys.argv[1],run_name="x")["trace_imports"]; print(t(sys.argv[2]+"/FCU/B.trace"), t(sys.argv[2]+"/FCU/D.trace"))' $D/lts-snap $S1/$L)
chk "[ \"$fti\" = \"['FCU.A', 'FCU.C', 'FCU.M'] ['FCU.B']\" ]" "trace_imports on module-system traces: (public), (meta), (all), (legacy) ($fti)"
o=$(lk $S1 OMAReductions.R_rx OMAReductions.R_ry OMAReductions.R_rz); echo "$o" | tail -1
chk "echo \"\$o\" | grep -q 'Build completed successfully'" "build in K1"
md5_1=$(md5sum $S1/$L/OMAStatements/S_sa.* | md5sum)
# K2: sa changed -> S_sa and R_rx rebuilt; S_sb/R_ry/S_sc stay (hardlinks)
# a check pinned to K1 (its use lock held) keeps K1 alive across the sync
exec 5<"$S1/.lts/use.lock"; flock -s 5
setmain "$K2"; as "$D/lts-fcsync" > /tmp/snaplake.2 2>&1
S2=$S/snap/$K2
chk "[ -d $S1 ] && [ \"\$(readlink $S/fcmain)\" = $S2 ]" "K1 kept while a check holds it; fcmain flipped to K2"
chk "[ \"\$(stat -c %i $S1/$L/OMAStatements/S_sb.olean)\" = \"\$(stat -c %i $S2/$L/OMAStatements/S_sb.olean)\" ] && [ \"\$(stat -c %i $S1/$L/OMAReductions/R_ry.trace)\" = \"\$(stat -c %i $S2/$L/OMAReductions/R_ry.trace)\" ]" "unchanged modules shared by hardlink"
chk "[ ! -e $S2/$L/OMAStatements/S_sa.olean ] && [ ! -e $S2/$L/OMAReductions/R_rx.olean ] && [ -e $S1/$L/OMAStatements/S_sa.olean ]" "changed module and its importer dropped in K2 only"
chk "[ -z \"\$(find $S2/$L $S2/OMAStatements -type f -perm /222)\" ]" "shared sources and outputs read-only"
chk "[ \"\$(stat -c %i $S1/$L/FCU/D.trace)\" = \"\$(stat -c %i $S2/$L/FCU/D.trace)\" ] && [ \"\$(stat -c %i $S1/$L/FCU/B.olean)\" = \"\$(stat -c %i $S2/$L/FCU/B.olean)\" ]" "module-system builds carried into K2 (seed + update keep them)"
o=$(lk $S2 --no-build OMAReductions.R_ry); chk "echo \"\$o\" | grep -q 'up-to-date'" "Lake: hardlinked R_ry up to date in K2 ($o)"
o=$(lk $S2 OMAReductions.R_rx OMAReductions.R_ry); echo "$o" | grep -E 'Built|Build'
chk "[ \"\$(echo \"\$o\" | grep -c 'Built')\" = 2 ] && echo \"\$o\" | grep -q 'Built OMAStatements.S_sa' && echo \"\$o\" | grep -q 'Built OMAReductions.R_rx'" "K2 rebuilt exactly S_sa and R_rx"
chk "[ \"\$(md5sum $S1/$L/OMAStatements/S_sa.* | md5sum)\" = \"$md5_1\" ]" "K1's outputs untouched by K2's build"
o=$(lk $S1 --no-build OMAReductions.R_rx OMAReductions.R_ry); chk "echo \"\$o\" | grep -q 'up-to-date'" "K1 still up to date ($o)"
# harvest: K1 builds S_sc after K2 was made (a check pinned to K1); the next sync links it into K2 and removes K1
as "$D/lts-fcsync" > /tmp/snaplake.3 2>&1
chk "[ -d $S1 ]" "K1 still kept while held"
o=$(lk $S1 OMAStatements.S_sc); chk "echo \"\$o\" | grep -q 'Built OMAStatements.S_sc'" "S_sc built in K1"
o=$(lk $S1 FCU.E); chk "echo \"\$o\" | grep -q 'Built FCU.E' && [ \"\$(stat -c %i $S1/FCT.lean)\" != \"\$(stat -c %i $S2/FCT.lean)\" ] && cmp -s $S1/FCT.lean $S2/FCT.lean" "FCU.E (imports the top-level FCT, a copy with another inode in each snapshot) built in K1 ($o)"
exec 5<&-
as "$D/lts-fcsync" > /tmp/snaplake.4 2>&1 # (the check ended: harvest, then remove)
chk "[ ! -e $S1 ] && [ -s $S2/$L/OMAStatements/S_sc.trace ]" "K1 removed after its S_sc was harvested into K2"
chk "[ -s $S2/$L/FCU/E.trace ]" "FCU.E harvested into K2: its import's source is a copy (same bytes, another inode)"
o=$(lk $S2 --no-build FCU.E); chk "echo \"\$o\" | grep -q 'up-to-date'" "Lake: harvested FCU.E up to date in K2 ($o)"
chk "[ -s $S2/$L/OMAReductions/R_rz.trace ]" "R_rz built in K2 (harvested from K1), before S_sd is removed"
o=$(lk $S2 --no-build OMAStatements.S_sc); chk "echo \"\$o\" | grep -q 'up-to-date'" "Lake: harvested S_sc up to date in K2 ($o)"
# K3: sb and ry removed from main: their sources and outputs are gone (Lean cannot import them via LEAN_PATH)
setmain "$K3"; as "$D/lts-fcsync" > /tmp/snaplake.5 2>&1
S3=$S/snap/$K3
# review r6, finding 3: S_sd removed from main while R_rz, which imports it, stays: R_rz's build (shared from K2) goes
chk "[ -f $S3/OMAReductions/R_rz.lean ] && [ ! -e $S3/$L/OMAReductions/R_rz.olean ] && [ ! -e $S3/$L/OMAStatements/S_sd.olean ]" "a module importing a removed one loses its build in K3 ($(grep -o '\"dropped\".*' /tmp/snaplake.5))"
o=$(lk $S3 OMAReductions.R_rz); chk "! echo \"\$o\" | grep -qi 'permission denied' && ! echo \"\$o\" | grep -q 'Built OMAReductions.R_rz'" "Lake in K3: R_rz fails on its missing import, never through a shared file ($(echo "$o" | grep -m1 -i error))"
chk "[ ! -e $S3/OMAStatements/S_sb.lean ] && [ ! -e $S3/$L/OMAStatements/S_sb.olean ] && [ ! -e $S3/$L/OMAReductions/R_ry.olean ] && [ ! -e $S3/.oma/statements/sb.lean ]" "removed modules leave nothing in K3"
o=$(lk $S3 --no-build OMAReductions.R_rx OMAStatements.S_sc); chk "echo \"\$o\" | grep -q 'up-to-date'" "K3: R_rx and S_sc up to date without a build ($o)"
chk "[ ! -e $S2 ]" "K2 removed (unused)"
# K4 only adds a proof: no snapshot (K3's stands for it)
setmain "$K4"; as "$D/lts-fcsync" > /tmp/snaplake.6 2>&1
chk "[ \"\$(readlink $S/fcmain)\" = $S3 ] && [ ! -e $S/snap/$K4 ] && grep -q 'same trees' /tmp/snaplake.6" "a commit that only adds a proof makes no snapshot ($(cat /tmp/snaplake.6))"
# a stale module behind a shared read-only file can never be written through: Lake fails instead (EACCES)
as "cd $R && cp -al $S3 $R/snapx && rm $R/snapx/OMAStatements/S_sc.lean && echo 'def S_sc : Nat := 9' > $R/snapx/OMAStatements/S_sc.lean"
before=$(md5sum $S3/$L/OMAStatements/S_sc.* | md5sum)
o=$(lk $R/snapx OMAStatements.S_sc)
chk "echo \"\$o\" | grep -qi 'permission denied' && [ \"\$(md5sum $S3/$L/OMAStatements/S_sc.* | md5sum)\" = \"$before\" ]" "write through a shared link refused ($o)"
# r5: that is Codex's case (Lake wrote a new .olean, then was refused the shared, read-only trace: "permission denied"
# and, on the next line, "file: <trace>"). lts-check's repair (its REPAIR_PY, run as lts-check runs it) removes only
# that trace, here; Lake then rebuilds S_sc; the repaired module passes the check; S3 is unchanged.
RP=$(sed -n "/^  REPAIR_PY='$/,/^'$/p" $D/lts-check | sed '1d;$d'); printf '%s\n' "$o" > /tmp/snaplake.denied
rep=$(as "python3 -I -c '$(printf %s "$RP" | sed "s/'/'\\\\''/g")' repair $R/snapx < /tmp/snaplake.denied")
o2=$(lk $R/snapx OMAStatements.S_sc)
ver=$(as "echo OMAStatements/S_sc | python3 -I -c '$(printf %s "$RP" | sed "s/'/'\\\\''/g")' verify $R/snapx && echo verified")
o3=$(lk $R/snapx --no-build OMAStatements.S_sc)
chk "[ \"$rep\" = OMAStatements/S_sc ] && echo \"\$o2\" | grep -q 'Built OMAStatements.S_sc' && [ \"$ver\" = verified ] && echo \"\$o3\" | grep -q 'up-to-date' && [ \"\$(md5sum $S3/$L/OMAStatements/S_sc.* | md5sum)\" = \"$before\" ]" "repair of the read-only trace with the real Lake: rebuilt, verified, up to date; K3 unchanged ($rep|$ver|$o3)"
# r5: Lake's .trace names a module's imports (lts-snap reads them: trace_imports), and lts-snap's header parser agrees
# with Lean's own (`lean --deps`) on every header it is sure of
ti=$(python3 -I - $D/lts-snap $S3/$L <<'EOP'
import runpy, sys
g = runpy.run_path(sys.argv[1], run_name="lts_snap")
t = g["trace_imports"]
print(t(sys.argv[2] + "/OMAReductions/R_rx.trace"), t(sys.argv[2] + "/OMAStatements/S_sa.trace"))
EOP
)
chk "[ \"$ti\" = \"['OMAStatements.S_sa'] []\" ]" "trace_imports on Lake 4.33.1's traces: R_rx imports S_sa, S_sa nothing ($ti)"
hl=$(python3 -I - $D/lts-snap $S3 $LB/lean <<'EOP'
import os, re, runpy, subprocess, sys, tempfile
g = runpy.run_path(sys.argv[1], run_name="lts_snap")
root, lean = sys.argv[2], sys.argv[3]
A, B = "OMAStatements.S_sa", "OMAStatements.S_sc"
cases = ["import A\n", "/- c -/ import A\n", "import A B\n", "prelude\nimport A\n", "module\nimport A\npublic import B\n",
         "/-! doc -/\nimport A\n", "/-- doc -/\nimport A\n", "-- x\n/- a /- n -/ -/import A--y\nimport\n  B\n",
         "import «OMAStatements».S_sa\n", "import A\ndef x := 1\nimport B\n", "module\nmeta import A\nimport all B\n",
         "import A/- x -/import B\n", "module module\nimport A\n", "prelude prelude\nimport A\n", "meta public import A\n",
         "import A prelude\nimport B\n", "public import A\n", "import A\r\nimport B\r\n", "set_option x 1\nimport A\n",
         " import A\n", "import A -- c\nimport B", "import\tA\n", "\ufeffimport A\n", "import A\n/-\nimport B\n", "import A,\n"]
env = dict(os.environ, LEAN_PATH=root + "/.lake/build/lib/lean")
bad, sure_n = [], 0
for c in cases:
    text = c.replace("A", A).replace("B", B) if "«" not in c else c
    with tempfile.NamedTemporaryFile("w", suffix=".lean", delete=False, encoding="utf-8") as f:
        f.write(text)
    out = subprocess.run([lean, "--deps", f.name], env=env, capture_output=True, text=True).stdout
    os.unlink(f.name)
    got = sorted(set(re.findall(r"lib/lean/(OMAStatements/\w+)\.olean", out)))
    mods, sure = g["header"](text)
    if sure:
        sure_n += 1
        if sorted(set(g["mod_rel"](m) for m in mods)) != got:
            bad.append((text, mods, got))
print("ok %d" % sure_n if not bad else "differ: %r" % bad)
EOP
)
chk "[[ \"$hl\" == ok* ]]" "header parser = lean --deps on the headers it is sure of ($hl)"
cat /tmp/snaplake.[1-5]
echo "PASS $pass FAIL $fail"
