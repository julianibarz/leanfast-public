#!/bin/bash
# lts-prebuild `all` when main moves on mid-unit (FINISH_ON_MOVE): bash prebuild-move.sh /path/to/deploy
# Runs as root in a private mount namespace (tmpfs over /srv/lts, a stub lake over /mnt/oma/elan/bin): nothing of the
# host's real /srv/lts or toolchain is touched, so it runs on a dev VM with a real install. The stub lake "builds" each
# module it is given (1 s each, 3 with LAKE_SLEEP=3, .olean + .trace in the workspace). Checks:
#   F1 FINISH_ON_MOVE unset: main moves after the unit's 2nd module: the unit is stopped (96), the old snapshot keeps a
#      partial build (r6 behaviour, unchanged)
#   F2 FINISH_ON_MOVE=1: the unit finishes in the old snapshot (all 4 built there), logged, then re-pins the new one
#   F3 FINISH_ON_MOVE=1, MOVED_GRACE=3 with a slow lake: stopped after the grace (96)
#   F4 a failing module in a unit finished after the move goes to the skip list (bookkeeping in the old snapshot)
set -u
D=$(readlink -f "$1")
[ "$(id -u)" = 0 ] || { echo "run as root"; exit 2; }
# (the inner script from a file, not stdin: su and git would read the rest of a script fed on stdin)
IN=$(mktemp); trap 'rm -f "$IN"' EXIT
cat > "$IN" <<'INNER'
set -u; D=$1; pass=0 fail=0
chk() { if eval "$1"; then pass=$((pass+1)); else fail=$((fail+1)); echo "   FAIL: $2"; fi; }
mount -t tmpfs -o mode=755 tmpfs /srv/lts
SB=$(mktemp -d); chmod 755 "$SB"; mount --bind "$SB" /mnt/oma/elan/bin
cat > "$SB/lake" <<'EOS'
#!/bin/bash
# stub: lake build M... -> each module: sleep (/srv/lts/lake_sleep s), then .olean/.trace (a module named *Bad* fails)
[ "$1" = build ] && shift; rc=0
for m in "$@"; do r=${m//.//}; sleep "$(cat /srv/lts/lake_sleep 2>/dev/null || echo 1)"
  case $m in *Bad*) echo "error: $m"; rc=1; continue;; esac
  mkdir -p ".lake/build/lib/lean/${r%/*}"; echo o > ".lake/build/lib/lean/$r.olean"; echo t > ".lake/build/lib/lean/$r.trace"
  echo "Built $m"; done; exit $rc
EOS
chmod 755 "$SB/lake"
ST=/srv/lts/state; mkdir -p $ST/snap $ST/fcwant $ST/work; chown -R lts:lts /srv/lts
mkdir -p /srv/lts/bin; install -m 755 "$D/lts-prebuild" /srv/lts/bin/lts-prebuild   # (lts may not read $D)
A=$(printf 'a%.0s' {1..40}) B=$(printf 'b%.0s' {1..40})
su lts -s /bin/bash -c "cd /srv/lts && git init -q --bare oma.git && git init -q src && cd src && git config user.email t@t && git config user.name t &&
  mkdir statements && for s in s1 s2 s3 s4; do echo x > statements/\$s.lean; done && git add -A && git commit -qm k && git push -q ../oma.git HEAD:refs/heads/main"
mksnap() { su lts -s /bin/bash -c "mkdir -p $ST/snap/$1/.lts $ST/snap/$1/OMAStatements $ST/snap/$1/.lake/build/lib/lean &&
  for s in s1 s2 s3 s4 sBad; do echo x > $ST/snap/$1/OMAStatements/S_\$s.lean; done && : > $ST/snap/$1/.lts/use.lock && : > $ST/snap/$1/.lts/build.lock && : > $ST/snap/$1/.lts/ready"; }
flip() { su lts -s /bin/bash -c "ln -sfn $ST/snap/$1 $ST/.fcmain.new && mv -Tf $ST/.fcmain.new $ST/fcmain"; }
built() { ls $ST/snap/$1/.lake/build/lib/lean/OMAStatements/*.trace 2>/dev/null | wc -l; }
reset() { rm -rf "${ST:?}"/snap/*; : > $ST/prebuild.log; rm -f $ST/prebuild.skip $ST/prebuild.heavy; chown lts:lts $ST/prebuild.log; mksnap $A; mksnap $B; flip $A; }
# run ENV...: lts-prebuild all 4 in the background as lts; flips main to B once 2 modules are built in A
run() { case "$*" in *LAKE_SLEEP=3*) echo 3;; *) echo 1;; esac > /srv/lts/lake_sleep   # (lake runs under env -i)
  su lts -s /bin/bash -c "cd /srv/lts && env LTS_LF_PAUSE_GB=100000 MOVED_WAIT=2 $* setsid /srv/lts/bin/lts-prebuild all 4 & echo \$!" > /tmp/pb.pid
  for _ in $(seq 100); do [ "$(built $A)" -ge 2 ] && break; sleep 0.2; done; flip $B; }
waitlog() { for _ in $(seq ${2:-150}); do grep -q "$1" $ST/prebuild.log && return 0; sleep 0.2; done; return 1; }
end() { echo "   [log] $(tr '\n' '|' < $ST/prebuild.log)"
  # every process of this mount namespace but this shell and its ancestors: the test's prebuild and stub lakes only
  # (the host's own lts-prebuild runs in the host's namespace and is never touched)
  local me; me=$(readlink /proc/$$/ns/mnt)
  for _ in 1 2 3; do for p in $(ls /proc | grep -E '^[0-9]+$'); do
      [ "$p" = $$ ] || [ "$p" = "$BASHPID" ] && continue
      [ "$(readlink /proc/$p/ns/mnt 2>/dev/null)" = "$me" ] || continue
      grep -qa -e lts-prebuild -e 'lake' -e sleep /proc/$p/cmdline 2>/dev/null && kill -9 "$p" 2>/dev/null
    done; sleep 0.5; done; true; }
# F1
reset; run LAKE_SLEEP=1
chk 'waitlog "unit stopped after"' "F1: stopped when main moved ($(tail -2 $ST/prebuild.log | tr '\n' '|'))"
chk '[ "$(built $A)" -lt 4 ]' "F1: the old snapshot has a partial build ($(built $A))"
end
# F2
reset; run LAKE_SLEEP=1 FINISH_ON_MOVE=1 MOVED_GRACE=60
chk 'waitlog "finishes in its snapshot"' "F2: the unit finishes after the move ($(tail -2 $ST/prebuild.log | tr '\n' '|'))"
chk 'waitlog "unit finished in the old snapshot" 60' "F2: the unit ends ($(tail -3 $ST/prebuild.log | tr '\n' '|'))"
chk '[ "$(built $A)" = 4 ]' "F2: all of the unit built in the old snapshot ($(built $A) of 4 good modules)"
end
# F4: the unit with sBad: lake fails (exit 1) after the move; sBad on the skip list, the others built in A
reset; su lts -s /bin/bash -c "cd /srv/lts/src && git rm -q statements/s4.lean && echo 'bad statement, other bytes: not a rename of s4' > statements/sBad.lean && git add -A && git commit -qm d && git push -q ../oma.git HEAD:refs/heads/main" || echo "   F4 setup: git failed"
echo "   F4 main adds: $(su lts -s /bin/bash -c 'git -C /srv/lts/oma.git log --format= --name-only --diff-filter=A refs/heads/main' | tr '\n' ' ')"
run LAKE_SLEEP=1 FINISH_ON_MOVE=1 MOVED_GRACE=60
chk 'waitlog "exit 1 .*1 failed" 60' "F4: failed unit after the move: bookkeeping ($(tail -3 $ST/prebuild.log | tr '\n' '|'))"
chk 'grep -qx OMAStatements.S_sBad $ST/prebuild.skip' "F4: S_sBad on the skip list"
end
# F3 (sBad off main again: a unit of the four good modules, 12 s; main moves after ~6 s; grace 3 s)
reset; su lts -s /bin/bash -c "cd /srv/lts/src && git rm -q statements/sBad.lean && git commit -qm e && git push -q ../oma.git HEAD:refs/heads/main" || echo "   F3 setup: git failed"
rm -f $ST/snap/$A/OMAStatements/S_sBad.lean $ST/snap/$B/OMAStatements/S_sBad.lean   # (git log still lists it as added once)
run LAKE_SLEEP=3 FINISH_ON_MOVE=1 MOVED_GRACE=3
chk 'waitlog "unit stopped after" 250' "F3: stopped after the grace ($(tail -3 $ST/prebuild.log | tr '\n' '|'))"
chk '[ "$(built $A)" -lt 4 ]' "F3: partial in the old snapshot ($(built $A))"
end
echo "--- log of the last run"; cat $ST/prebuild.log
echo "PASS $pass FAIL $fail"
INNER
unshare -m --propagation private bash "$IN" "$D" < /dev/null
