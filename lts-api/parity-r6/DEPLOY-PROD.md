# parity-r6 (branch lts-check-parity-r6, commit 2ff8d6a+, see branch head) = r5 da2671b + these things

1. `parity_checksh` also lists main's current tools/check.sh (cb82443b…, main c19a4042 of 2026-12-06 21:15Z). Its only
   change since the reviewed f04e8e768 (28dd2e89…) is the `check times:` stderr line (lap/trap); verdicts and exits
   are the same. Without this every r5 accept would be a fault ("parity: changed").
2. lts-check's RC==1 env-fault regex no longer lists `maximum recursion` (thread "Return real verdicts for
   recursion-depth errors"): a positioned maxRecDepth error in the body is check.sh's "does not compile" reject.
   `deep recursion` and `stack overflow` stay faults. Prod may already carry this as a hot patch.
3. Prod's Caddyfile access log and switch-opts2.sh from lts-prod-jq-opts2 (2373559). NO core-dump drop-in: the rc9w
   switch sets LimitCORE=0 (cores hold submitted files). 4. lts-check: client gets LEANFAST_NO_RETENTION=1; log =
   head 8 KB + tail 12 KB. 5. lts-prebuild: pauses (SIGSTOP) while leanfastd RSS > 30 GB, resumes < 26 GB
   (LTS_LF_PAUSE_GB / LTS_LF_RESUME_GB). The r5 procedure below otherwise applies unchanged (shas updated for lts-check and
   parity_checksh). Prod's lts-check (5a40aa50, jq --rawfile) is superseded: r4's fbf015c/99e1182 carry that fix.
6. lts-check: timing fields build_modules / build_union_modules (modules Lake compiled); optional root-owned
   /srv/lts/lake_env (NAME=VALUE per line) adds env to the sandboxed `lake build` (for lake-serve). Absent = no change.

Test on a dev VM first: real-Lean parity set + closed PR #33066 (proofs/oeis-a027171.lean, theorem declared inside
`namespace OMA.S_oeis_a027171`: CI fails it; r6 must reject it at the statement guard / `_root_` audit).

# Deploying lts-check-parity-r5 on lts-check-1 (prod)

Branch `lts-check-parity-r5` of julianibarz/leanfast, commit `da2671b3c1b5b972d217591a0cb6a3820726d132`
= production's `lts-want-fix` (a834b9e: 10c98c8 + prod's prebuild drop-in and feed units) + the parity-r commits
(check.sh parity, per-commit snapshots, root-owned `/srv/lts` with lts's state dir) + the r2 integration commit + the
r3 commit (the feed and the units in the state-dir layout) + r4 (fbf015c, 99e1182, d2c556f: texts over 128 KB, the
snapshot race of Dec 6) + r5: bc62afe (lts-kill removes the killed job's content-addressed copy), 74859fe (lts-check:
the retry keeps the requested commit, the lost-race repair under the build lock, answers under 4 MiB), 276cf18
(lts-snap, lts-fcsync: a new snapshot links only frozen modules of the current one; the harvest checks the whole import
closure, imports from Lake's trace or a full header parse), 124e3d3 (lts-prebuild: no snapshot held while waiting,
the heavy pass, the unit's stop), da2671b (PINNING). Background, layout and the snapshot design: `PINNING.md`
(sections "r2", "r3", "r4" and "r5").

**r5 against r4.** Only `lts-check`, `lts-kill`, `lts-fcsync`, `lts-snap` and `lts-prebuild` changed (and the tests
and PINNING.md); no layout, unit, configuration or migration change. What changes in behavior:

- a check whose module build loses a race is retried as before (`build_retry: 1`), but on the same snapshot the
  repair now runs under the build lock, removes only what Lake was refused (read-only setup.json or trace, or the
  files of a module not fully built), rebuilds and verifies; a failed verification is a fault ("after the repair …");
  a check for a proofs-only `oma_commit` keeps `env_commit` = that commit through the retry;
- results are capped under 4 MiB (`reason`, `lint_errors`, `axioms` cut with "… [truncated: N more …]");
- lts-kill removes the killed job's `work/c/<sha256>` copy as well;
- a new snapshot links only the current snapshot's frozen modules; what the current snapshot built itself reaches
  the new one by the harvest (at the flip, or the next run when a Lake holds the old build lock), not at once. The
  `snapshot …` line ends with `seed: {"linked": …, "own": …, "incomplete": …, "raced": …, "other": …}`, and its
  stats have `dropped.unsure` (modules whose imports could not be read for sure: their build is dropped);
- the prebuild lets go of the old snapshot while it waits, handles main moving on in the heavy pass, and stops a
  unit reliably.

**Hosts already on r3 or r4 (lts-dev-1)** take r5 by: step 0's checks with the r3 or r4 shas (rollback C/D list
them), step 1 (backup), step 2 (quiesce), installing the five changed scripts (step 3's first line; the others are the
same files), then step 7's start line and step 8. No migration, no snapshot switch. On a host on r3, r4's notes apply
too (read-only `*.setup.json` left by r3's harvests: the first r5 snapshot drops them, the harvest heals the current
one, and a check meeting one repairs it).

**lts-check-1 (prod, on lts-want-fix)** takes the whole procedure below.

**The prebuild (`lts-prebuild.service`, `all 2000`) is running on prod now.** This procedure stops it (step 2: its lake
build is killed; every module it finished keeps its trace), migrates its log, skip and heavy lists into the state dir
(step 4), and starts it again (step 5 optionally, step 7): it resumes, recomputing what is unbuilt from the traces and
skipping what the moved lists name. Its drop-in `helper.conf` and the feed's units stay as they are on prod (the same
files as a834b9e: step 0 checks).

**One behavior change in the prebuild:** the drop-in's `LEAN_NUM_THREADS=8` now reaches lake (it was dropped by the
build's `env -i`, so today the prebuild uses every core). To keep today's behavior, remove `LEAN_NUM_THREADS=8` from
`/etc/systemd/system/lts-prebuild.service.d/helper.conf` and `systemctl daemon-reload` before step 7.

What this changes on prod, in order: (1) the check.sh-parity checker (shortest rule, statement guard, axiom audit;
`parity_checksh`), (2) lts's writable state moves to `/srv/lts/state` and `/srv/lts` becomes root's, (3) checks are
pinned to per-commit snapshots. Each step has its own smoke test; stop after (2) if (3) should wait.

## Files (this folder) and their sha256

Install from a copy of this folder on the VM (say `/tmp/r5`), after `cd /tmp/r5 && sha256sum -c SHA256SUMS`.

| File | sha256 | Goes to |
|---|---|---|
| lts-check | `7e1938a0380cb405cf9b44ee9c5ca91c39023eeb81fc3c3571788c47bae12a36` | /srv/lts/bin/ (root 755); r5 (r4: `77788e2…`, r3: `8615137…`) |
| lts-kill | `131085e9d40f43facb808a01a28b7e731b27168db77e8e4efe3133724e3e8031` | /srv/lts/bin/ (root 755); r5 (r3 and r4: `b7f5150…`) |
| lts-fcsync | `d93aeddb5a3059dbb89813c491a170a905225d14e7eb46ec80c59b0258705407` | /srv/lts/bin/ (root 755); r5 (r4: `ad13795…`, r3: `4bbda10…`) |
| lts-snap | `15b3c5cbd7866b97085ab5ca8920bca3ad1129b80eb72ff82f66402b2bab023b` | /srv/lts/bin/ (root 755), next to lts-fcsync; r5 (r4: `a141ecb…`, r3: `193b2e2…`) |
| lts-prebuild | `f6fdea503c75df5efd00856c07710b1e626ab98dbe4d5a3e4d45067f35d5f671` | /srv/lts/bin/ (root 755); r5 (r4: `40560a8…`, r3: `10a46cd…`) |
| lts-prebuild-feed | `6349a06f7644b7c760105afb75ca8d3b1b4466b283f006899db343023617caaa` | /usr/local/sbin/ (root 755; replaces prod's) |
| lts-state-migrate | `da477976cbd63a6f8054ec52a61fa00e5a13852a624ac61e2609a33d82c67d3d` | /srv/lts/bin/ (root 755) |
| lts-state-rollback | `ffca2fb0116de55587beb0f4144e239d4d02b9e303955bf52e069c07acbcc7e0` | /srv/lts/bin/ (root 755) |
| parity_checksh | `dc94dbbc5e5c846ce0370da041b73b8e1ea9b9ed7015ea3eb306570d7189cdbb` | /srv/lts/parity_checksh (root 644) |
| lts-helper-copy | `0511515a7ee6b05e029b6a02a5168ee2b56d72b6ceebe659488d6769950b717c` | the Mac (the copier runs there) |
| lts-helper-build | `6173c264cf31735bb9284780004c9411aa35ffdecbc663d70e90c31fb365ce16` | l2s-lean-3 (optional: comment and shellcheck fixes only, same behavior) |
| harden-users.sh | `4265aa357324c1681f62e2fd4584d07be97029c9baabc6a9e4f2e359c8e759ca` | not run in this procedure (its checks are repeated below) |
| vm-setup.sh | `ad1b049f4bc539fdf6af6ab1127e157758e1ddc85f0c5489fa64b63c22fadf21` | new VMs only |
| lts-prebuild-feed.service | `6cc755ad02bac8e6252daa0b3d00d5ebccb876dd7d884123f47efef391aff4a0` | not reinstalled: as on prod (step 0 compares) |
| lts-prebuild-feed.timer | `0484b0b4c1c42ed5ea3fae3a79be154ec59aab27cf20a56443d500d42f2998bb` | not reinstalled: as on prod |
| lts-prebuild.service.d/helper.conf | `6e125a281c572cb505a13fe46700907beaaeb98a0907db38d1b5de1c85028b72` | not reinstalled: as on prod (see the behavior change above) |
| PINNING.md | `f2d68b5ba43c51a348a07ebe4785d8ab6487be47095ddd086cb7ac93cc900c41` | docs (r5 section at the end) |
| test/* | see SHA256SUMS | stub harness; `test/snap-lake.sh` with the real Lake 4.33.1 (run here for r5: 23/23 in both layouts) |

Unchanged from r4 (same sha256): lts-prebuild-feed, lts-state-migrate, lts-state-rollback, parity_checksh,
lts-helper-copy, lts-helper-build, harden-users.sh, vm-setup.sh, the feed's units and the drop-in.

The scripts being replaced (origin/lts-want-fix, for the rollback; also backed up in step 1; on a host already on
r3 or r4, the backup holds those: see rollback C and D for their shas):

| File | sha256 (lts-want-fix) |
|---|---|
| lts-check | `0f1b990410ca92643d87b36fb79a05fa2ca706b3c1f009167d76e9b9a02b6ee4` |
| lts-fcsync | `b460e289d435d3c4707633cbb34de930ebf42b0270e86cacfaf76e1860cdda71` |
| lts-prebuild | `702159fe870915e64639f0ef6dc93ebee9fa03b44b8e7fbf703efa7a3e911819` |
| lts-prebuild-feed | `1202a8e035ac0af3aa713c108c6a8b764636c7152c2bd505f90674218f6eba12` (/usr/local/sbin) |
| lts-kill | `6fa2a36c911d148b7f3103b81848dabe95703cd3bb474c6589bc609c2a57f2cd` |
| lts-helper-copy | `943fdf54cdf0a28ca8bbb4dde19108ed33978b2f51a24ba31ec76f958bb3cfd7` |
| lts-helper-build | `7adebf04dce2ff8db4f9b9940461b1cb4ba0b9c400b3e3f224ea69477af2937b` |

Unchanged and not reinstalled: lts-api, the systemd units (lts-api, lts-fcsync, lts-prebuild and its drop-in,
lts-prebuild-feed service and timer, leanfastd), lean_path_fcmain, sudoers.

## 0. Look first (read-only)

```
sha256sum /srv/lts/bin/* /usr/local/sbin/lts-prebuild-feed   # expect the lts-want-fix shas above (a host on r3/r4: theirs, rollback C/D); anything else: stop and find out why
sha256sum /etc/systemd/system/lts-prebuild-feed.service /etc/systemd/system/lts-prebuild-feed.timer \
  /etc/systemd/system/lts-prebuild.service.d/helper.conf    # expect the a834b9e shas above
systemctl cat lts-prebuild lts-prebuild-feed | grep -E 'Protect|ReadWrite|ReadOnly|PrivateTmp|User='   # none but User=lts
systemctl status lts-prebuild --no-pager | head -5         # running: note what it is building (tail prebuild.log)
stat -c '%U:%G %a %n' /srv/lts /srv/lts/* ; ls -la /srv/lts
readlink /srv/lts/fcmain; ls -la /srv/lts/fcmain/.lake     # legacy: a real dir; .lake/packages symlink or dir?
git -C /srv/lts/oma.git worktree list                      # the omamain worktree
df -h /srv; free -g
systemctl is-active lts-api lts-fcsync.timer lts-prebuild lts-prebuild-feed.timer lts-prebuild-queued leanfastd
tail -20 /srv/lts/prebuild.log; wc -l /srv/lts/prebuild.skip /srv/lts/prebuild.heavy
git -C /srv/lts/oma.git show refs/heads/main:tools/check.sh | sha256sum; cat /tmp/r5/parity_checksh
```

- If `/srv/lts` is already `root:root 755` (an earlier harden-users.sh did that) and `prebuild.heavy` or
  `prebuild.unit.log` do not exist, the running 10c98c8 prebuild cannot create them: its lake builds never start and
  every unit goes to the skip list. Look for `exit 1 … failed` lines in prebuild.log. The migration below fixes it;
  afterwards, consider emptying the skip entries added since 10c98c8 went live.
- If main's check.sh sha differs from `parity_checksh`, every accept becomes a fault ("the GitHub checker decides")
  until check.sh is re-reviewed. Then do not install `parity_checksh` in step 3 (checks report `parity: "unpinned"`).
- The configuration files (`leanfast_rel`, `opts_engine`, `lean_path_fcmain`, `parity_checksh`) must be regular files,
  not symlinks: lts-check refuses them otherwise (migrate sets them root 644 and warns about symlinks).

## 1. Copy, verify, back up

```
# from the Mac: scp -r <this folder> lts-check-1:/tmp/r5
cd /tmp/r5 && sha256sum -c SHA256SUMS
T=$(date +%s); sudo cp -a /srv/lts/bin /root/lts-bin.pre-r5.$T; sudo cp -a /usr/local/sbin/lts-prebuild-feed /root/lts-bin.pre-r5.$T/
sudo cp -a /srv/lts/prebuild.log /srv/lts/prebuild.skip /srv/lts/prebuild.heavy /root/ 2>/dev/null; ls -la /srv/lts > /tmp/srv-lts.pre-r5.$T
```

## 2. Quiesce

Pick a quiet moment (stopping lts-api ends its running checks). Stop the Mac copier (`lts-helper-copy`) first.

```
sudo systemctl stop lts-api lts-prebuild-feed.timer lts-prebuild-feed lts-prebuild-queued lts-fcsync.timer lts-fcsync lts-prebuild
systemctl is-active lts-prebuild lts-prebuild-queued lts-prebuild-feed.timer   # all inactive (the running prebuild is stopped)
tail -3 /srv/lts/prebuild.log               # its last unit; what it finished keeps its trace, the rest is redone after the restart
ls /srv/lts/work | grep '^j_'               # wait until empty
pgrep -u lts -a 'lake|lean|lts-check'       # wait until empty
```

The feed's timer is stopped first so it does not start `lts-prebuild-queued` during the move; for `lts-prebuild`,
`systemctl stop` ends its whole cgroup, the setsid'd lake build included (Restart=on-failure does
not restart a unit stopped this way).

## 3. Install

```
cd /tmp/r5
sudo install -o root -g root -m 0755 lts-check lts-kill lts-fcsync lts-snap lts-prebuild lts-state-migrate lts-state-rollback /srv/lts/bin/
sudo install -o root -g root -m 0755 lts-prebuild-feed /usr/local/sbin/lts-prebuild-feed
sudo install -o root -g root -m 0644 parity_checksh /srv/lts/parity_checksh     # see step 0 about the sha
sha256sum /srv/lts/bin/lts-* /usr/local/sbin/lts-prebuild-feed /srv/lts/parity_checksh   # compare with the table
```

## 4. Migrate to the state dir

```
sudo /srv/lts/bin/lts-state-migrate
```

It moves `work/ fcwant/ fcmain.lock prebuild.log prebuild.skip prebuild.heavy prebuild.unit.log` (and the legacy
`fcmain` dir and the `omamain` worktree, with `git worktree repair`; a "repair: gitdir incorrect" line is git saying
what it fixed) into `/srv/lts/state`, leaves root's links at all the old paths, and makes `/srv/lts` root:root 755.
A second run prints only `done`. Check:

```
ls -la /srv/lts /srv/lts/state
sudo -u lts touch /srv/lts/x && echo FAIL || echo ok          # must fail
sudo -u lts test -w /srv/lts/state/work && echo ok
git -C /srv/lts/oma.git worktree list                          # omamain now at /srv/lts/state/omamain
sudo -u lts git -C /srv/lts/state/omamain status --short | head -3
for f in /srv/lts/leanfast_rel /srv/lts/opts_engine /srv/lts/parity_checksh /srv/lts/lean_path_fcmain; do [ -e $f ] && stat -c '%U %a %F %n' $f; done
wc -l /srv/lts/state/prebuild.skip /srv/lts/state/prebuild.heavy; tail -2 /srv/lts/prebuild.log   # the lists and log moved, readable at the old paths
```

## 5. Smoke, unpinned (state dir, no snapshots yet)

```
sudo -u lts /srv/lts/bin/lts-fcsync; echo rc=$?               # legacy mode: in place, rc=0
J=j_$(openssl rand -hex 12)
sudo -u lts /srv/lts/bin/lts-check '{"job_id":"'$J'","path":"proofs/<a known proof>.lean"}' < known.lean | jq .
```

Expect `verdict: accepted`, `env_pinned: false`, `parity: "reviewed"` (or `"unpinned"` without parity_checksh),
`checks` ending in `axioms`. Also one file with `import OMAStatements.<something not built>` (`build: "lake"`), and a
statement check. `ls /srv/lts/state/work` empty afterwards. If anything is off here, roll back (below, variant A,
then reinstall the old scripts) before going on.

Optionally start everything now and run unpinned for a while: `sudo systemctl start lts-fcsync.timer lts-prebuild
lts-prebuild-feed.timer lts-api`. The prebuild resumes: `tail -f /srv/lts/state/prebuild.log` shows `all: N unbuilt`
(N = what it had left, less what finished before the stop), units in `state/`, no `cannot pin`; `ps -u lts -o args |
grep 'lake build'` shows `LEAN_NUM_THREADS=8` in its env list (unless removed from the drop-in). Quiesce again (step 2)
before step 6.

## 6. Switch snapshots on

PINNING.md "Switching snapshots on", steps 1-2 (look at `.lake/packages`; optional staleness check, now under
`/srv/lts/state/fcmain` and `state/fcmain.lock`). Then, quiesced:

```
sudo -u lts mkdir /srv/lts/state/snap && sudo -u lts /srv/lts/bin/lts-fcsync; echo rc=$?
readlink -f /srv/lts/fcmain                                    # /srv/lts/state/snap/<main commit>
```

lts-fcsync prints one `snapshot <c> … {stats}` line (expect 20-60 s): `built_kept` close to the number of built
modules, `incomplete`, `orphan`, `dirty` small. `state/fcmain` became `state/fcmain.base`, the worktree
`state/omamain.legacy.<ts>`.

## 7. Smoke, pinned, then start

```
J=j_$(openssl rand -hex 12)
sudo -u lts /srv/lts/bin/lts-check '{"job_id":"'$J'","path":"proofs/<a known proof>.lean"}' < known.lean | jq '{verdict,env_commit,env_pinned,snapshot_commit,build,parity}'
S=$(readlink -f /srv/lts/fcmain); sudo -u lf test -r "$S/.lake/build/lib/lean/OMAStatements" && echo "leanfastd user can read the snapshot"
```

Expect `accepted`, `env_pinned: true`, `env_commit` = the snapshot's name. Also an import that needs a build
(`build: "lake"`, built inside the snapshot), a statement and a reduction (with `opts_engine` as on prod). Then:

```
sudo systemctl start lts-fcsync.timer lts-prebuild lts-prebuild-feed.timer lts-api
python3 client.py …                     # one known proof through the gateway, as usual
tail -5 /srv/lts/state/prebuild.log     # the prebuild resumed: "all: N unbuilt", units in the current snapshot
journalctl -u lts-prebuild-feed -n 5 --no-pager   # no "not a snapshot" line
```

Restart the Mac copier with the new `lts-helper-copy` (it stages in `state/hstage`, locks the snapshot's build lock).

## 8. Watch (first hours, then daily for a week)

- `journalctl -u lts-fcsync -f`: `snapshot …` lines only for commits that change tools/data/statements/reductions,
  `same trees` lines otherwise; no errors; `ls /srv/lts/state/snap | wc -l` stays small (old ones are removed once no
  check holds them).
- `tail -f /srv/lts/state/prebuild.log`: units following the current snapshot, `N failed, M heavy` counts,
  `light pass done`, `heavy: <module> exit 0`; never `cannot pin a snapshot`. `/srv/lts/prebuild.log` is the same file.
- Verdicts: faults with "permission denied" (a Lake rebuild through a shared file that the retry could not repair;
  r4: results with `build_retry: 1` are the lost races it did repair: a few right after a snapshot flip are expected
  on a host that ran r3, whose harvest left read-only `*.setup.json` files; steadily more means a bug),
  "does not name a snapshot", "is not a regular file owned and writable only by root"; `env_pinned` true on all.
- Timing fields of results (`pin_ms`, `sync_ms`, `stage_ms`, `lint_ms`) against the pre-deploy latency.
- `df -h /srv` (snapshots are hardlinks; a stuck old snapshot costs disk), leanfastd cache hit rate across snapshots.
- `tail -f /srv/lts/state/prebuild.log`: r4 `all: main moved on, unit stopped …; re-pinning` once per flip during a
  unit; `unit hit a read-only shared output` should not appear.
- `find /srv/lts/state/snap/*/.lake/build/ir -name '*.setup.json' ! -perm /222 | wc -l`: read-only setup.json files
  (r3 harvests); 0 once every r3 snapshot is gone (the next snapshot after the install drops them, and the first
  harvest heals the current one).
- r5: the `snapshot …` lines of lts-fcsync: `seed:` (`linked` close to the current snapshot's frozen modules; `own`
  what it built itself since its flip, which the harvest brings next; `raced` near 0) and `dropped.unsure` near 0
  (more: modules whose header or trace lts-snap cannot read for sure; look at one with `python3 -I -c 'import runpy;
  g=runpy.run_path("/srv/lts/bin/lts-snap", run_name="x"); print(g["header"](open("<file>").read()))'`).
- r5: faults "after the repair, not rebuilt here as new files" or "Lake does not find the modules up to date" (the
  repair's verification refused an accept: look at the module named), and `build_retry: 1` results (each a lost race
  repaired); `env_commit` of a check with `oma_commit` equal to that commit.
- r5: `tail /srv/lts/state/prebuild.log`: `heavy: <module>: main moved on …` and `heavy: <module> hit a read-only
  shared output` lines are expected once in a while; `ls /srv/lts/state/work/c | wc -l` stays near the number of
  running checks (killed jobs leave nothing now).
- `journalctl -u lts-prebuild-feed`: a `fcmain names …, not a snapshot` line means the flip link points somewhere
  unexpected (nothing is swept then); `ls /srv/lts/state/snap/*/.lake/build/ir/OMAStatements/*.setup.json | wc -l`
  stays small.
- Nothing new in `/srv/lts` but links: `find /srv/lts -mindepth 1 -maxdepth 1 -newer /srv/lts/state/snap ! -type l ! -name state ! -name bin`.

## 9. Rollback

Tested in `test/state.sh` (migrate -> snapshots -> rollback -> the lts-want-fix scripts run on the result).

**A. Back to unpinned, keep the new scripts** (snapshots off; parity and the state dir stay):

```
# quiesce as in step 2, then
sudo /srv/lts/bin/lts-state-rollback
sudo -u lts /srv/lts/bin/lts-fcsync; echo rc=$?                 # legacy mode, in place
sudo systemctl start lts-fcsync.timer lts-prebuild lts-prebuild-feed.timer lts-api
```

The prebuild resumes in the in-place workspace. The current snapshot becomes the in-place workspace `state/fcmain` (writable again), `snap/` moves to
`state/snap.off.<time>`, `state/omamain` is main's worktree again, and root's links at the old paths are checked.
Without snapshots (rollback from step 5) it only checks the links.

**B. Back to the lts-want-fix scripts** (parity off too): do A, then before starting the services

```
sudo install -o root -g root -m 0755 /root/lts-bin.pre-r5.<T>/lts-check /root/lts-bin.pre-r5.<T>/lts-kill \
  /root/lts-bin.pre-r5.<T>/lts-fcsync /root/lts-bin.pre-r5.<T>/lts-prebuild /srv/lts/bin/
sha256sum /srv/lts/bin/lts-check /srv/lts/bin/lts-kill /srv/lts/bin/lts-fcsync /srv/lts/bin/lts-prebuild   # the lts-want-fix shas
```

(`lts-snap`, `lts-state-*` and `/srv/lts/parity_checksh` can stay: the old scripts ignore them. Keep the new
`/usr/local/sbin/lts-prebuild-feed`: it sweeps the legacy workspace as lts; the old one deletes as root through
`/srv/lts/fcmain`, which after the migration names lts's own dir.) The old scripts write
`fcmain.lock`, `prebuild.{log,skip,heavy,unit.log}` through root's links into `/srv/lts/state`, and reach `fcmain`,
`omamain`, `work`, `fcwant` through the directory links: `/srv/lts` stays root's. The old Mac copier works as well.
Smoke: one known proof (`verdict: accepted`, no `env_pinned` field), `tail /srv/lts/prebuild.log`.

**Clean-up after a rollback:** `sudo rm -rf /srv/lts/state/snap.off.*`, and `/srv/lts/state/fcmain.base` unless
`state/fcmain/.lake/packages` links into it. Do not switch snapshots on again before that (the rolled-back
workspace's outputs are hardlinks shared with them).

**C. Back to r3 on a host that was on r3** (snapshots stay on): quiesce as in step 2, then (with the r3 lts-kill too,
from the same backup)

```
sudo install -o root -g root -m 0755 /root/lts-bin.pre-r5.<T>/lts-check /root/lts-bin.pre-r5.<T>/lts-fcsync \
  /root/lts-bin.pre-r5.<T>/lts-snap /root/lts-bin.pre-r5.<T>/lts-prebuild /root/lts-bin.pre-r5.<T>/lts-kill /srv/lts/bin/
sha256sum /srv/lts/bin/lts-check /srv/lts/bin/lts-fcsync /srv/lts/bin/lts-snap /srv/lts/bin/lts-prebuild   # the r3 shas
sudo systemctl start lts-fcsync.timer lts-prebuild lts-prebuild-feed.timer lts-api
```

r3's shas (parity-r3 bundle): lts-check `861513796b96d04ed9dff958ecbd9b27bce1eff1c912615f33d5a821f214217a`,
lts-fcsync `4bbda1073055e7ea17f8f2909f675c5419a4165b15f89b7336c372a386f791cd`,
lts-snap `193b2e2dffe4f70c1a1467a33ec92bced1780a6f7acfd17f329b4a84d9de6cf3`,
lts-prebuild `10a46cdaa12b43eae709a9fd67363cdb96229e35c5c954d05da9196aea7d2f14`.
(fbf015c's lts-check, the jq fix alone on r3: `a17d09134622bdea3292f0690dfae8ae3ac634ef1a540dd7300e7b47c6398db8`.)
Nothing in the state dir or the snapshots needs undoing: r4 and r5 write the same files, and r3 reads what they
leave (they only link fewer files in a harvest or a new snapshot, and remove partial ones).

**D. Back to r4 on a host that was on r4** (snapshots stay on): as C, with the r4 files from the backup
(`/root/lts-bin.pre-r5.<T>`: lts-check, lts-kill, lts-fcsync, lts-snap, lts-prebuild), then start. r4's shas
(parity-r4 bundle): lts-check `77788e263fb46dc821c026f26d942513cbc1fd8a8092e64409d1e194e9594c1f`,
lts-kill `b7f51507502ae8726daba3a062d9aef09f0ec57734e64eaf3ce8aea63c3192f6`,
lts-fcsync `ad13795010b0071a118680d44e50d04c5ad6622c9fbfae1aa5e5a039e271e748`,
lts-snap `a141ecbb4a362d5c86722c44eb8890ab05a48c304adcb7b7cb62a69d8a43b64c`,
lts-prebuild `40560a8f05e2f2bd8094b6763dc08d837961ac32f6afa1d68a2075c31037636b`. Nothing in the state dir or the
snapshots needs undoing: r5 writes the same files (and `work/<job>/cd`, which r4 ignores), and r4 reads what r5 leaves
(r5 only links fewer files into a new snapshot, and removes fewer in a repair). For a host on r3, C applies with the
r3 lts-kill (`b7f5150…`, the same as r4's).

**The lts-kill fix alone on prod's lts-want-fix scripts** (if prod keeps lts-want-fix for a while): commit `bc62afe`
cherry-picks onto origin/lts-want-fix unchanged (lts-kill, and two lines of lts-check that name the content dir in the
job's work dir). The results: lts-kill `e1d71f1404ec6b47f2649495ec12c83bedb10bda704c447238ae8ab8711d7b21`, lts-check
`dc7da8b7565f7a858914397ba3fe13c319c5a76c306c6feeb36dc0b755da48e6` (built and run in a scratch worktree here: a
killed check's copy is gone; not in this folder, not pushed). Install both together (lts-kill reads the file the new
lts-check writes; either alone changes nothing).

**Clean-up after a good week (no rollback):** PINNING.md "Switching snapshots on", step 7.
