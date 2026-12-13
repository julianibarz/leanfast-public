# lts-check: pinning each check to one main commit (`env_pinned`)

Branch `lts-check-parity-r5` of julianibarz/leanfast: `lts-check-parity-r` re-applied on production's
`lts-want-fix` (10c98c8: the helper's swarm-first and quiet rules, the copier's skip list, the prebuild's heavy list;
see "r2: on top of lts-want-fix"), then on a834b9e (prod's prebuild drop-in and the feed's units; see "r3: the
prebuild's units"), then r4 (texts over 128 KB, and the snapshot race seen on lts-dev-1 on Dec 6; see "r4"), then r5
(the answers to the r4 reviews; see "r5" at the end). 49f5957 added per-commit snapshots; the commit after it fixes
what the real-Lean test on lts-dev-1 found (see "Changes after the dev test"). Files are in
`lts-api/deploy/`: `lts-check`, `lts-fcsync`, `lts-snap`, `lts-prebuild`, `lts-kill`, `lts-state-migrate` and
`lts-state-rollback` (new), `harden-users.sh`, `vm-setup.sh`, `lts-helper-copy`, `lts-helper-build`. Tests are
`test/run.sh`, `test/snap.sh`, `test/snap-lake.sh`, `test/timing.sh` and `test/state.sh` (new).

## The problem

Before 49f5957, lts-check read `/srv/lts/fcmain/.oma-main` once and reported it as `env_commit`. Every other read went
to trees that lts-fcsync (every 2 min) updated in place:

- lint, prooflen and oma_audit read `/srv/lts/omamain`.
- Lake and Lean read `/srv/lts/fcmain`.

So a check could see files that were never on main at `env_commit`. Take a statement added during a check and then
reverted on main. The check would compile against that statement, but no main commit ever had both the check's
`env_commit` and that statement.

The legacy layout also has two older holes:

- **Modules removed from main keep their `.olean`.** lts-fcsync never deletes files, and Lean imports through
  `LEAN_PATH`, so a reverted statement stays importable forever.
- **A changed source keeps its old build.** The fast path only checks that `.olean` and `.trace` exist, so a module
  whose source changed (the "add-only" assumption broken) is used with its stale build.

## The layout

`/srv/lts` is root's: lts must not be able to change what ltsapi runs or what lts-check trusts. Everything lts writes
is in its own state dir `/srv/lts/state` (when it exists; older layouts keep it in `/srv/lts` itself).

```
/srv/lts/                          root:root 755
    bin/                           root: lts-api, lts-check, lts-kill, lts-fcsync, lts-snap, lts-prebuild, ...
    leanfast_rel opts_engine parity_checksh lean_path_fcmain     root:root 644 (lts-check refuses them otherwise)
    oma.git/                       lts: the blob-less bare clone lts-fcsync fetches into
    api/                           ltsapi
    fcmain  -> state/fcmain        root's links for the old paths (lean_path_fcmain, lts-helper-copy,
    omamain -> state/omamain       lts-prebuild-feed and leanfastd.service name them)
    work    -> state/work
    fcwant  -> state/fcwant
    fcmain.lock fcsync.lock prebuild.{log,skip,heavy,unit.log} -> state/...   root's links: the files lts wrote here
                                   (anyone reading the old paths; the scripts of lts-want-fix run unchanged)
    state/                         lts:lts 755
        snap/<commit>/             a complete Lake workspace for main at <commit>
            lakefile…, FormalConjectures…  copied or hardlinked from the previous snapshot
            OMAStatements/ OMAReductions/  the merged libraries at <commit>
            .lake/build/…                  build outputs, hardlinked from the previous snapshot where still valid
            .oma/{tools,data,statements,reductions}   main's files at <commit> (lint, prooflen, oma_audit, check.sh)
            .oma-main                      <commit>
            .lts/{use.lock,build.lock,ready}
        fcmain  -> snap/<current>          flip links, renamed over by lts-fcsync (atomic)
        omamain -> snap/<current>/.oma
        audit.key                  the audit marker's key (0600, hidden from every sandbox)
        work/                      per-job work dirs (0700); work/c/<sha256>/ the content-addressed Lean paths
        fcwant/                    module-build requests
        lintfarm/                  lint's reusable link farms (see lts-check)
        fcsync.lock fcmain.lock    the sync lock; the build lock of the legacy (unpinned) workspace
        prebuild.log prebuild.skip prebuild.heavy prebuild.unit.log prebuild.queued.log   lts-prebuild's
        hstage/                    lts-helper-copy's staging dir (made by lts, removed after each chunk)
```

lts-check, lts-fcsync, lts-prebuild and lts-kill pick the state dir the same way: `/srv/lts/state` if it is a
directory, else `/srv/lts`. With the state dir, lts-check also requires `/srv/lts` to be root's and not writable by
group or others. A configuration file is trusted only if it is a regular file (not a symlink) owned by root and not
writable by group or others; anything else is a fault (`server: /srv/lts/<name> is not a regular file owned and
writable only by root`). An empty file counts as absent (the root-owned placeholders made on dev are harmless).

## Snapshots

### lts-fcsync

lts-fcsync runs every 2 min from its timer, and from lts-check when a check needs a newer main. It takes
`state/fcsync.lock`. A snapshot is exactly main's `tools data statements reductions` trees at its commit, on the
fixed workspace base. So:

- **A new main commit whose four trees are those of the current snapshot's commit gets no snapshot** (most commits
  on main only add `proofs/`). Its snapshot would be the current one, byte for byte. The log says
  `main <c>: same trees as snapshot <s>, no new snapshot`.
- **`LTS_FCSYNC_NEED=<commit>`** (set by lts-check for an `oma_commit`): no fetch when main already has the commit,
  and no new snapshot when the current one (made meanwhile by another run, say) contains it or has its trees
  (`current snapshot <s> serves <c>`).

Otherwise, when main has a commit with other trees, it builds the snapshot like this:

1. It copies the current snapshot into `snap/.new.<commit>`:
   - **Hardlinked:** directories (the FC sources and the merged libraries) and, of `.lake/build`, only the modules
     whose build is complete and frozen (every file read-only: inherited or harvested), checked after linking
     (`lts-snap seed`, r5). The sync does not hold the current snapshot's build lock, so a module the current snapshot
     built itself (Lake's files, writable) or is building is left out, and comes over by the harvest (step 5). (From
     the legacy base, the first snapshot, `.lake/build` is linked whole: no Lake runs there.)
   - **Copied:** top-level files and `.lake/config`.
   - **Symlinked:** `.lake/packages`, if it is a real directory.
2. It runs `git archive <commit> tools data statements reductions | lts-snap update`. That step does the following:
   - It writes changed or new files as **new inodes** (tmp file, then rename), never in place.
   - It removes files that main no longer has.
   - It unlinks, in the new snapshot only, the build outputs of:
     - changed, new and removed modules;
     - every module that imports one of them, transitively;
     - modules without a complete build (no `.trace` or `.olean`);
     - outputs whose source is gone;
     - modules with a workspace import that is not built (repeated until nothing changes).
   - It drops `*.setup.json`.
3. It makes every shared file read-only: `chmod a-w`, skipping `.lake/config`. (r5: in a snapshot made from a
   snapshot, every file it shares with it is read-only already, so this changes no file of the current snapshot.)
4. It writes `.oma-main` and the `.lts/` locks, creates `.lts/ready`, renames the directory to `snap/<commit>`,
   then flips `fcmain` and then `omamain`.
5. It harvests and collects garbage. Every other snapshot whose `.lts/ready` exists is harvested first: modules it
   built after it was made are linked into the current snapshot, trace last, under **both** snapshots' build locks
   (10 s wait each; r4: no Lake in either; r5: the current one's first, then the old one's; the current one busy:
   no more harvests this run). A module is linked only if:
   - its source and the sources of all its workspace imports, transitively, are the **same inodes** in both
     snapshots (unchanged sources are hardlinked from snapshot to snapshot), and
   - each of its workspace imports in the current snapshot, **transitively** (r5), is the very build it is in the old
     one (same `.olean` and `.trace` inodes: inherited by both, or harvested; r4).

   A module's imports are read from its build's `.trace` (Lake 4.33.1 lists them under `inputs` → `deps` →
   `imports`), else from a full parse of its header (r5, see "r5"); a module whose imports are not sure is not linked.

   Its `*.setup.json` is never linked (r4). Before linking, the harvest heals what an interrupted harvest left in the
   current snapshot: read-only files of a module without its trace, and read-only setup.json files (r4).

   Then each snapshot is removed if `flock -xn` on its `use.lock` succeeds (no check holds it). The removal order is:
   `ready` first, then rename to `.trash.*`, then delete after the sync lock is released. A snapshot that could not
   be harvested because the lock was busy is kept until a later run, or until it is 2 h old.

### lts-check

**Pinning.** At start, `pin` reads `readlink -f state/fcmain` once, opens `<snap>/.lts/use.lock` and holds
`flock -s` on it until exit. It then checks that `.lts/ready` exists and that `.oma-main` equals the directory name.
If not, the snapshot is being removed, so it resolves the link again (up to 5 tries). r5: it also checks that the
lock it holds is that snapshot's `use.lock` (same inode), and sets `env_pinned` only once `LEAN_PATH` is checked. From
then on it uses only the resolved paths:

- `FCM=<snap>`: the build bind, cwd, the stock engine's `--chdir`, and the import-existence checks.
- `OM=<snap>/.oma`: lint staging, prooflen, oma_audit and the check.sh pin.
- `BUILD_LOCK=<snap>/.lts/build.lock`.
- `LEAN_PATH`: `/srv/lts/fcmain/` (or `/srv/lts/state/fcmain/`) in `lean_path_fcmain` is replaced by `<snap>/`.
- `ENV_COMMIT=<commit>`, which is also used for the shortest rule's `ls-tree`.

**`oma_commit`** (the commit the caller compiled against; the check must run against a main commit that contains it):

- the snapshot's commit contains it (equal or a descendant): nothing to do;
- else, it is on our fetched main and its four trees are the snapshot's: the check runs on the snapshot **as that
  commit**: `env_commit` is the requested commit, `snapshot_commit` the snapshot's. The shortest rule reads
  `env_commit`'s own tree (proofs/ is not in a snapshot), and everything else is the same bytes. No sync;
- else lts-fcsync runs (told the commit), then `pin` again and the same two tests; still not: fault
  `server: main checkout is behind oma_commit <c>` (`(sync busy)` when the sync lock wait ran out).

No git call here may fetch lazily (`GIT_NO_LAZY_FETCH=1`): a commit we lack is the sync's to fetch.

**An imported module not on our main** runs lts-fcsync and then calls `pin` again, which moves the check to the new
snapshot and drops the old hold. If the snapshot changed, the shortest rule and lint run again (`prechecks`), so
everything is read from one commit. A second missing module after a sync is a fault.

**Every re-pin looks `oma_commit` up again** (r5, `repin`): `pin` sets `env_commit` to the snapshot's own commit, so
a check running a requested commit on a snapshot that serves it keeps that commit only if it is resolved again. And
the commit the shortest rule and lint ran on is kept (`PRE_COMMIT`): a verdict whose `env_commit` is another commit is
a fault.

**Verdicts.** Every verdict (accepted, rejected, fault) carries `env_pinned`:

- `true` means the check was pinned to a snapshot, and just before the verdict that snapshot still had `ready` and the
  same `.oma-main`. This cannot fail while the check holds the lock. If it ever does, the verdict is a fault.
- `false` means the legacy layout (`fcmain` is a directory), or a fault raised before pinning (a bad configuration
  file, or a `lean_path_fcmain` entry on the flip link, say).

**Size** (r5). The gateway takes at most 4 MiB of output, and a longer answer lost its verdict. `reason`,
`lint_errors` and `axioms` are capped at 256 Ki characters each (a string cut with `… [truncated: N more characters]`,
a list cut with a last element `… [truncated: N more]`), and should the answer still be over 3.5 MiB encoded, at 16 Ki
characters, and the log at 64 Ki. The verdict never changes.

**Union builds.** A want file's first line is `@<workspace>`. A union build only joins jobs on the same snapshot.
A file without that line (from an older lts-check) counts for the legacy workspace only. lts-kill and the prebuild's
`wantq` are unchanged.

**Timings.** Every result carries, in ms, as far as the check got: `total_ms`, `pin_ms`, `sync_ms` and `sync_runs`
(lts-fcsync runs), `prep_ms` (start to lint), `shortest_ms`, `stage_ms` (lint staging and its removal), `lint_ms`,
`build_ms`, `setup_ms` (the audited file, the content lock), `lean_ms`, `cache_ms` (the leanfastd verdict-log lookup)
and `post_ms` (after Lean to the answer); `lint_farm_new` or `lint_farm_pool` (1) for a statement or reduction;
`build_retry` (1) when a module build lost a race and was retried (r4).

### lts-prebuild

- It calls `pin` before every unit: it holds the snapshot's `use.lock` shared and builds there under its
  `build.lock`. Units therefore follow main.
- A unit that is still running in an old snapshot is not wasted: the next lts-fcsync harvests it.
- `queued` and `all` skip modules whose source is not in the pinned snapshot.
- r4: a unit stops within ~1 s when main's snapshot moves on, and is redone in the new one (see "r4").
- r5: no snapshot is held while waiting (`yield`, the wait after main moved on, the build lock: given up once main
  moves); the heavy pass handles main moving on as the light pass does, and a lost race ("permission denied") puts
  nothing on the skip list there either; a unit is stopped by signalling its process group and its pid, KILL after
  15 s (see "r5").

## Why this, and not the shared-lock alternative

With the shared-lock alternative, lts-check would hold `flock -s` on `fcmain.sync.lock` for the whole check, and sync
would take it exclusively. A check can last 30 min (the Lean limit is 1800 s), so:

- Either sync waits up to 30 min while new checks queue behind it, which collapses throughput.
- Or sync gives up after a bounded wait, and under steady load it starves. Then every check with a newer
  `oma_commit` faults.

That alternative would also still need most of this machinery to be sound: deleting removed modules' sources and
oleans, and invalidating changed modules and their importers. The snapshots never block a check or a sync, and they
fix both legacy holes.

## Lake behaviour this relies on (tested with Lean/Lake 4.33.1, the toolchain in `lean_path_fcmain`)

- **A module's trace hash ignores paths and mtimes.** It depends on the source content, the imports' traces, the
  options and the toolchain. The `.trace` JSON lists absolute paths, but only as a log; `depHash` is what Lake
  compares. A copied workspace with hardlinked `.lake/build` and touched sources gives "All targets up-to-date".
- **Lake writes some outputs in place.** Lean writes `.olean` with tmp+rename, but Lake writes `.ilean`, `.c`, the
  `*.hash` files and `.trace` with `O_TRUNC`, in place, trace last. A rebuild through a shared, writable hardlink
  would therefore write into the other snapshot. (r4, from Lake 4.33.1's source: a rebuild first removes the module's
  outputs; what it then opens for writing in place is `ir/<module>.setup.json`, first, and the `.trace`, last.)
- **Freezing turns that into a failure, not corruption.** With the outputs read-only and Lake running as a normal
  user, a stale module behind a shared file fails with `permission denied (error code: 13)`, and the other snapshot
  is unchanged. lts-snap removes every output Lake could find out of date, so this should never happen. If it does,
  it shows up as a fault ("could not build imported module(s)"), never as a wrong verdict.

`test/snap-lake.sh` checks all of this end to end with the real Lake, running as an unprivileged user.

## Measured on lts-dev-1 (real Lean 4.33.1, real main)

- **lts-fcsync takes 11-56 s per snapshot**: the hardlink copy (and the freeze and lts-snap's walk) visit ~0.5 M
  directory entries, and each hardlink updates an inode. Snapshots are now made only for commits that change
  tools/, data/, statements/ or reductions/, and a check asking for a commit that only added proofs runs at once on
  the current snapshot (no sync at all).
- **Disk: under 0.1 GB per snapshot** (directory blocks; hardlinks use no inodes, no file data is copied).
- **The migration left `fcmain.base` (752 MB) and `omamain.legacy.*` (643 MB).** Both can be deleted after a week
  (once a few snapshots have come and gone), unless `.lake/packages` of the snapshots links into `fcmain.base`
  (`readlink /srv/lts/state/snap/*/.lake/packages`).
- Statements were ~7 s slower than with the old build (median 2 s, new 12 s first run / 10 s rerun) with the same
  Lean and lint. Causes found outside Lean and lint (see "Changes after the dev test"): the lint staging of a
  statement or reduction made one link per file of main's statements/ (38,674) or reductions/ (23,075) and removed
  them at exit (median 1.2 s per statement check here with `test/timing.sh`, now 0.19 s: lint's link farms; more
  on a busy VM disk); and an `oma_commit` ahead of the snapshot meant a sync: a
  GitHub fetch plus, with every new main commit, a new snapshot (11-56 s) or a wait for the sync lock behind one.

## Tests (all on the branch, all passing here)

| Suite | Result | What it covers |
|---|---|---|
| `test/run.sh` (legacy layout) | 323/323 (r5) | The parity suite, plus `env_pinned: false` on every verdict; r4: texts over 128 KB, a NUL in Lean's output; r5: answers over 4 MiB capped, lts-kill removes the content-addressed copy. |
| `SNAP=1 test/run.sh` | 325/325 (r5) | The same on per-commit snapshots in `/srv/lts`, plus `env_pinned: true`, the union build ignoring another snapshot's want file, `oma_commit` served by a snapshot with its trees. |
| `STATE=1 test/run.sh` | 328/328 (r5) | The same in `/srv/lts/state`, plus `/srv/lts` writable by group refused. |
| `test/snap.sh` | 79/79 (r5) | The real lts-fcsync, lts-snap and lts-state-migrate with stub Lean, lint and lake; r4: the race of Dec 6 (see "r4"); r5: R1-R5 (see "r5"). |
| `test/timing.sh` | 5/5 | A statement check with main's real file counts: the timing fields, and where the time goes. |
| `test/state.sh` | 41/41 (r5) | The production sequence: the legacy layout made by the old scripts, lts-state-migrate, the new scripts in the state dir (prebuild `all` with the heavy list), snapshots on, lts-state-rollback, then the old lts-check, lts-fcsync, lts-prebuild and lts-kill of lts-want-fix; nothing but links in `/srv/lts` at any point. r3: lts-prebuild-feed in both layouts (sweep, queued list, `lts-prebuild queued` started), a flip link outside `snap/` not swept, the prebuild's bind and `LEAN_NUM_THREADS`. r4: a prebuild unit stopped by a flip and redone in the new snapshot. r5: P1-P3, the prebuild (see "r5"). |
| `test/snap-lake.sh` | 23/23, `STATE=1` 23/23 (r5, real Lake 4.33.1 here) | The real Lake 4.33.1 and Lean, as an unprivileged user (`STATE=1` for the state dir); r5: the repair of a read-only trace, Lake's trace imports, the header parser against `lean --deps`. |

`test/run.sh` covers, besides the parity suite: lint refusals as rejections (one and two errors, a crash and an
inconsistent result as faults), every audit case in both output modes (bare: accepted, sorry, no axioms, wrapped
list, custom axiom, forged before / after / with a fake marker, swallowed, a warning between marker and report
(fault), a warning after the report, extra text, an odd marker line, value problems, reductions), configuration
files (writable, not root's, a symlink, an empty placeholder), `oma_commit` (equal, older, ahead with the same trees,
ahead with other trees and a sync that brings it, a sync that does not, a busy sync, a commit with the same trees
that is not on main), lint's link farm (made, given back without the file, taken again, given back after a
rejection), and the timing fields.

`test/snap.sh` covers:

- **Migration:** the legacy dir becomes the base. A module not on main loses its source and build, an unfinished
  build is dropped, an unchanged build is kept as a hardlink, and the files are read-only.
- **The reviewer scenario:** main moves from M1 to M2, adding a statement, while Lean is running. Lean's cwd and
  `LEAN_PATH` stay on M1 and M2's statement is not visible. The verdict says `env_commit=M1` and `env_pinned=true`.
  M1 is kept while the check holds it and removed by the next sync.
- **Main moves while lint runs:** lint sees M2's tree throughout, and the check's own import is built in M2.
- **Revert:** at M3, nothing of the reverted statement is left. Its M2 build is not harvested, and importing it is a
  fault with `env_commit=M3`.
- **`oma_commit` ahead:** the check re-pins to M4. The changed module and its importer are dropped in M4 only, a
  module the old snapshot built later is harvested, and the module whose source changed is not.
- **Import not on our main:** it re-pins, lint runs again, and `checks` is listed once.
- **Bounded sync-lock wait:** exit 75. **Leftovers** of an interrupted sync are cleaned up. **Moving main back**
  reuses its snapshot. **A symlink that is not a snapshot:** fault.
- **A commit that only adds a proof (M6):** no snapshot; a check with `oma_commit` M6 runs on M4's snapshot as M6
  (`snapshot_commit` M4), and the shortest rule reads M6's tree (the proof is there). lts-fcsync told a commit the
  current snapshot serves builds nothing.
- **lts-state-migrate** from the 49f5957 layout: snapshots and flip links move into `/srv/lts/state`, the old paths
  become links, the old audit key and `audit_allow_bare` go, `/srv/lts` and the configuration become root's 755/644;
  a second run changes nothing; checks, imports, syncs and a bad flip link then work in the state dir.

`test/snap-lake.sh` covers: unchanged modules hardlinked and up to date in the next snapshot; the next snapshot
rebuilds exactly the changed module and its importer, and the old snapshot's files are unchanged and still up to
date; a harvested module is up to date; nothing is left of removed modules; writing through a shared link is
refused; a commit that only adds a proof makes no snapshot.

All scripts pass `bash -n`. shellcheck is clean, apart from 3 pre-existing SC2029 infos in lts-helper-copy (r5: `shellcheck -S warning` finds nothing in the deploy scripts and tests; `leanfast-retention.sh`, prod's file unchanged, has 1 error and 1 warning of its own).

## Moving to the state dir (lts-dev-1 now, lts-check-1 with the snapshot switch)

lts-dev-1 runs the 49f5957 layout (snapshots in `/srv/lts/snap`, `/srv/lts` root:lts 1775 with root-owned
placeholders). To move it:

1. **Quiesce:** `systemctl stop lts-api lts-fcsync.timer lts-fcsync lts-prebuild`; wait until `ls /srv/lts/work`
   shows no `j_*`.
2. **Install** the new scripts, root-owned, 755: `lts-check lts-kill lts-fcsync lts-snap lts-prebuild
   lts-state-migrate lts-state-rollback` into `/srv/lts/bin/` (lts-snap next to lts-fcsync).
3. **Run** `sudo /srv/lts/bin/lts-state-migrate` (or `harden-users.sh`, which quiesces, installs, migrates, checks
   and restarts). It moves `snap/ work/ fcwant/ fcsync.lock fcmain.lock prebuild.log prebuild.skip
   prebuild.heavy prebuild.unit.log` into `/srv/lts/state`, makes `state/fcmain` and `state/omamain` name the moved
   snapshot, replaces the old paths with root's links `fcmain omamain work fcwant fcsync.lock fcmain.lock
   prebuild.{log,skip,heavy,unit.log} -> state/...`, removes `/srv/lts/audit.key` (a new key is made in the
   state dir: leanfast's cache misses once per file) and `/srv/lts/audit_allow_bare`, and sets `/srv/lts` root:root
   755 (no sticky bit) and the configuration files root:root 644. It leaves `oma.git`, `api/`, `fcmain.base` and
   `omamain.legacy.*` where they are. Moves are renames: instant, hardlinks kept. A second run does nothing.
4. **Check:** `ls -la /srv/lts /srv/lts/state`; `sudo -u lts touch /srv/lts/x` must fail; `readlink -f /srv/lts/fcmain`
   names `/srv/lts/state/snap/<commit>`; in a moved snapshot, `lake build --no-build` of a few built modules must say
   up to date (the workspace path changed; Lake's traces do not depend on it, as for every new snapshot).
5. **Restart:** `systemctl start lts-fcsync.timer lts-prebuild lts-api`.

leanfastd.service's `ReadOnlyPaths=/srv/lts/work` now names a link into the state dir; ProtectSystem=strict already
makes everything read-only, so the entry can stay (or become `/srv/lts/state/work`).

For a host still on the legacy in-place layout (lts-check-1 today), the same script moves the in-place `fcmain` and
the `omamain` worktree into the state dir (`git worktree repair` tells git), then the snapshot switch below runs in
the state dir.

## Switching snapshots on (lts-check-1, after the state dir)

1. **Look at the workspace.** Run `ls -la /srv/lts/state/fcmain /srv/lts/state/fcmain/.lake`. Check whether
   `.lake/packages` is a symlink (into `/mnt/oma/fc/.lake/packages`) or a real directory. If it is a real directory,
   snapshots symlink to it, and `state/fcmain.base` must be kept. Check free disk space; about 1 GB is plenty.
2. **Optional, recommended: one-time staleness check of the legacy builds** (outputs of sources changed in place
   before this change). Run it under the build lock, read-only:

   ```
   sudo -u lts bash -c 'cd /srv/lts/state/fcmain && find .lake/build/lib/lean/OMAStatements .lake/build/lib/lean/OMAReductions -name "*.trace" |
     sed "s|^.lake/build/lib/lean/||; s|\.trace$||; s|/|.|g" > /tmp/mods
     exec 9>/srv/lts/state/fcmain.lock; flock 9
     bwrap --unshare-all --die-with-parent --ro-bind / / --tmpfs /tmp --ro-bind /tmp/mods /tmp/mods --dev /dev --proc /proc --chdir /srv/lts/state/fcmain \
       env -i PATH=/mnt/oma/elan/bin:/usr/bin:/bin ELAN_HOME=/mnt/oma/elan HOME=/home/lts xargs -a /tmp/mods lake build --no-build > /tmp/verify 2>&1
     grep -oE "Building [^ ]+" /tmp/verify | cut -c10- | tr -d "«»" | tr . / | sort -u > /tmp/stale
     while read -r f; do rm -f /srv/lts/state/fcmain/.lake/build/lib/lean/$f.trace; done < /tmp/stale; wc -l /tmp/stale'
   ```

3. **Quiesce** as above.
4. **Switch on.** Run `sudo -u lts mkdir /srv/lts/state/snap && sudo -u lts /srv/lts/bin/lts-fcsync`. The first run
   moves `state/fcmain` to `state/fcmain.base` and `state/omamain` to `state/omamain.legacy.<ts>`, builds
   `snap/<main>` (expect 20-60 s), and flips the links. It prints one `snapshot … {stats}` line: `built_kept` should be
   close to the number of built modules, and `incomplete`, `orphan` and `dirty` small.
5. **Verify.** `readlink -f /srv/lts/fcmain` points into the snapshot. A known proof through the gateway (or
   `sudo -u lts /srv/lts/bin/lts-check '{"job_id":"j_…","path":"proofs/…"}' < f.lean`) returns `"env_pinned":true` and
   `env_commit` equal to the snapshot's name. One module with an import builds in the snapshot (`build: lake`).
6. **Restart** the timer, the prebuild and the gateway.
7. **Clean up after a week:** `rm -rf /srv/lts/state/omamain.legacy.* /srv/lts/omamain.legacy.*`,
   `git -C /srv/lts/oma.git worktree prune`, and `rm -rf /srv/lts/state/fcmain.base /srv/lts/fcmain.base` (unless
   `.lake/packages` lives inside it).

**Changing the workspace itself** (lakefile, the formal-conjectures sources or commit, the toolchain): never edit
files inside a snapshot, because they are shared hardlinks. Prepare a new workspace directory as
`state/fcmain.base`, stop the timer, `rm /srv/lts/state/fcmain` (the link), and remove `snap/<current>` once nothing
holds it. Then run lts-fcsync, which builds the next snapshot from the base. lts-snap's invalidation covers only
main's merged libraries and `.oma`, not FC sources.

## Rollback

`lts-state-rollback` (root) goes back to the legacy, unpinned layout in which the scripts of `origin/lts-want-fix` run
unchanged; it keeps the state dir and `/srv/lts` root's. Tested by `test/state.sh` (below).

1. Quiesce: `systemctl stop lts-api lts-fcsync.timer lts-fcsync lts-prebuild`; no `j_*` in `/srv/lts/state/work`.
2. `sudo /srv/lts/bin/lts-state-rollback`. With snapshots on, the current snapshot becomes the in-place workspace
   `state/fcmain` (one rename; its files made writable again, its `.lts/` and `.oma/` removed), `snap/` is set aside as
   `snap.off.<time>`, and `state/omamain` becomes main's sparse worktree at the snapshot's commit again (oma.git is
   blob-less: git may fetch). It (re)makes root's links at every old path the old scripts use: `fcmain omamain work
   fcwant fcmain.lock fcsync.lock prebuild.log prebuild.skip prebuild.heavy prebuild.unit.log -> state/...`. Without
   snapshots (only the state dir) it only checks the links. A second run does nothing.
3. Either keep the new scripts (no `snap/` = legacy mode in every one of them), or install the old ones:
   `git show origin/lts-want-fix:lts-api/deploy/<f>` for `lts-check lts-kill lts-fcsync lts-prebuild` into
   `/srv/lts/bin/` (root, 755). They write their locks, logs and lists through root's links into the state dir, and
   create nothing in `/srv/lts` itself. Old copies of `lts-helper-copy` work too (`/srv/lts/fcmain.lock` is a link).
4. Start the timer, the prebuild and the gateway.
5. Later: `rm -rf /srv/lts/state/snap.off.*`, and `state/fcmain.base` unless `state/fcmain/.lake/packages` links
   into it. The rolled-back workspace's build outputs were hardlinks shared with those dirs: a Lake rebuild in place
   writes through to them, so do not switch snapshots on again before deleting them.

Undoing the state dir itself (lts writing `/srv/lts` again) is not needed for the old scripts; if ever wanted:
`chown lts:lts /srv/lts`, then replace each link by its target (`rm /srv/lts/X && mv /srv/lts/state/X /srv/lts/X`).

## What to test on lts-dev-1 with real Lake and Lean

1. **Real-Lake suite.** `bash test/snap-lake.sh <deploy dir> /mnt/oma/elan/toolchains/leanprover--lean4---v4.33.1/bin`
   and the same with `STATE=1`. It creates a user `ltst` and works in `/tmp/lkroot`.
2. **The state migration** (above), then the checks of the next list.
3. **leanfastd across snapshots.** Whether `deps_by_content: true` keeps result-cache hits and warm headers when the
   same imports come from `snap/A/...` and then `snap/B/...`; that a request from B after A was removed works; that
   leanfastd can read `/srv/lts/state/snap`. If leanfast keys on paths, cache hits drop at each new snapshot
   (performance, not correctness); fewer snapshots now (proof-only commits make none).
4. **The stock engine** (statements and reductions with `opts_engine=stock`) inside a snapshot.
5. **A flip during a real check** and **prebuild across a flip**, as before.
6. **Load**: many concurrent checks with sync running; the lts-fcsync journal (`same trees` lines against `snapshot`
   lines) and each result's timing fields.

## Risks

- **leanfastd caching by path** (above).
- **The first snapshot inherits whatever the legacy builds are.** Skip step 2 of the switch and a stale legacy
  `.olean` stays stale. That is the old hole, not a new one.
- **A Lake rebuild through a shared file.** Only through a bug in lts-snap's invalidation or harvest (r4: the race of
  Dec 6 was the harvest). lts-check retries once (`build_retry: 1`); a second failure is a fault (EACCES), never a
  wrong verdict. Grep faults for "permission denied" and results for `build_retry`.
- **Sync cost per snapshot:** 11-56 s on dev. Only commits that change tools/, data/, statements/ or reductions/
  make one; a check whose `oma_commit` is such a commit waits for it.
- **The harvest needs both snapshots' build locks within 10 s each** (r4: the old one's too). A long-held lock delays
  the removal of old snapshots, by up to 2 h, after which they are removed without a harvest. That costs disk and
  rebuilds, not correctness. The prebuild no longer keeps a unit running in an old snapshot.
- **Snapshot directories are named by commit,** so moving main back reuses the old snapshot (immutable: correct).
  A snapshot may stand for later commits with the same four trees: their checks say `snapshot_commit`.
- **Everything assumes a single writer per snapshot build dir** (its `build.lock`) and that nobody edits files under
  `snap/`. lts-helper-copy resolves the snapshot and uses its build lock, but it holds no use lock. If a copy lands in
  a snapshot that is removed meanwhile, that copy is wasted.
- **Lint link farms** take inodes: up to 12 farms per names of statements/ (38,674 links each) and reductions/
  (23,075). A farm is checked against main's names when taken; farms of names unused for 30 min are removed.

## Changes after the dev test

1. **Bare axiom reports are read.** Lean 4.33.1 (stock and leanfast alike) prints information messages without a
   position, so every proof, disproof and reduction faulted unless `/srv/lts/audit_allow_bare` existed. Now a bare
   report counts only if it is the single report-shaped message right after the secret marker message, itself bare,
   with nothing report-shaped after it; anything else between marker and report is a fault, never an accept. Position
   checks stay when positions are present. The flag file is gone (lts could have created it). Forms read:
   `'X' depends on axioms: [..]` (a long list wrapped over lines), `'X' does not depend on any axioms`, and main's
   `#oma_axioms` report (one line, same words). A marker line in an unexpected form is a fault.
2. **A lint refusal is `rejected`**, with check.sh's wording (`lint: ` + the errors joined by `; `),
   `failed_check: lint`, `lint_rejected: true`, `lint_errors`. A lint crash, timeout, memory kill or inconsistent
   result stays a fault.
3. **The state dir** (above): lts writes only in `/srv/lts/state`; lts-check refuses configuration files that are not
   root's alone; `lts-state-migrate` moves a host there.
4. **This file** is in the branch.
5. **Statements' extra time.** lint staging now reuses link farms (above): a statement check with main's real
   statements/ went from 1.2 s to 0.19 s of staging here. An `oma_commit` that only differs from the snapshot's
   commit by proofs no longer syncs, lts-fcsync makes no snapshot for such commits, and skips the fetch when main
   already has the commit asked for. No lazy fetch in the `oma_commit` lookup. Every result carries the timing
   fields, so the next dev run can attribute what is left.
6. **lts-fcsync speed:** fewer snapshots (point 5); a snapshot itself still walks the whole tree (11-56 s on dev).

## r2: on top of lts-want-fix

`lts-check-parity-r2` = `origin/lts-want-fix` (10c98c8) + the three commits of `lts-check-parity-r`, with:

- **lts-prebuild** keeps both sides: the snapshot pin (`pin` before every unit, `$BUILD_LOCK`) and the state dir, and
  10c98c8's heavy list (modules whose lean exited 137 in a unit are built one per lake build after the light pass).
  The heavy list and the unit log moved into the state dir (`state/prebuild.heavy`, `state/prebuild.unit.log`) like the
  log and skip list; the heavy pass re-pins before every module and drops a module no longer on main; `queued` writes
  its own `prebuild.queued.log` (it can run beside `all` in another snapshot, under another lock, and would overwrite
  the unit log `all` reads for exit 137). `LTS_MEMINFO` (tests only) stands in for /proc/meminfo.
- **lts-helper-copy** keeps 47cfd56's skip list and minimum chunk, and stages, flags and locks in prod's state dir:
  `state/hstage` (made by lts, not by root in a dir lts writes), `state/fcwant`, `state/fcmain.lock` (legacy) or the
  snapshot's `.lts/build.lock`.
- **lts-helper-build** (6e33a72, 47cfd56) runs on l2s-lean-3 as the swarm user, in that box's own `/srv/lts`: not
  affected by prod's layout (comment only; and two shellcheck findings fixed).
- **lts-state-migrate** also moves `prebuild.heavy` and `prebuild.unit.log`, and leaves root's links at the old paths
  of every file it moves (not only the directories), so readers of the old paths and the old scripts keep working;
  it no longer creates or chowns anything in the state dir as root (as lts, via runuser), and refuses a symlinked
  `state`.
- **lts-state-rollback** (new; above) and **test/state.sh** (new).
- The systemd units need no change: `lts-prebuild.service` and `lts-fcsync.service` run as lts (WorkingDirectory
  `/srv/lts` is only read); `leanfastd.service`'s `ReadOnlyPaths=/srv/lts/work` names a link into the state dir.

## r3: the prebuild's units (on a834b9e)

`lts-check-parity-r3` = `origin/lts-want-fix` a834b9e (adds what was only on lts-check-1:
`lts-prebuild.service.d/helper.conf` with `RED_ORDER=newest LEAN_NUM_THREADS=8`, `MemoryHigh=infinity`,
`MemoryMax=24G`; `lts-prebuild-feed.service` and `.timer`) + the four r2 commits (no conflicts: a834b9e only adds
files) + one commit that makes the units right in the state-dir layout:

- **Units vs the state dir.** None of `lts-prebuild.service`, its drop-in, `lts-prebuild-feed.service` or the
  transient `lts-prebuild-queued` sets `ProtectSystem`, `ReadWritePaths` or `PrivateTmp`, so nothing needs
  `/srv/lts/state` added. `lts-prebuild.service` runs as lts with `WorkingDirectory=/srv/lts` (read only);
  everything it writes (`prebuild.log/.skip/.heavy/.unit.log`, `prebuild.queued.log`, the build's output) is in
  `state/` or the pinned snapshot, and its locks are `state/fcmain.lock` (legacy) or the snapshot's
  `.lts/build.lock`. Should a unit ever get `ProtectSystem=strict`, it needs `ReadWritePaths=/srv/lts/state` (not
  `/srv/lts/fcmain`: a link, resolved once when the unit starts).
- **The bwrap bind.** lts-prebuild binds `$FCM/.lake` where `$FCM` is the snapshot `pin` resolved (`readlink -f`,
  checked to be `state/snap/<40 hex>`, held under its use lock) and re-pins before every unit and every heavy
  module, so each lake build binds the snapshot current when it starts, never the link. (lts-want-fix's lts-prebuild
  binds `/srv/lts/fcmain/.lake`, which bwrap resolves once: right only in the legacy layout, which is where
  lts-state-rollback leaves it.) test/state.sh checks the bind's source.
- **lts-prebuild-feed** (root, every minute) swept `/srv/lts/fcmain/.lake/build/ir/OMA*/*.setup.json` as root
  through `/srv/lts/fcmain -> state/fcmain -> state/snap/<c>`, a chain whose last link lts controls: root deleting
  through it could be pointed at any `*.setup.json` on the host. Now it resolves `state/fcmain`, uses it only when it
  is `state/snap/<40 hex>` (or the legacy in-place dir), and runs the sweep as lts (`runuser -u lts`), who wrote
  those files; a link elsewhere is logged and not swept. The queue part is unchanged: `sqlite3 -readonly
  /srv/lts/api/lts.db` (ltsapi's, read as root), `/run/lts-prebuild-queued.list`, `systemd-run ... -p User=lts
  /srv/lts/bin/lts-prebuild queued` (which pins the current snapshot itself). `LTS_ROOT`, `LTS_USER`, `LTS_RUN`:
  tests only.
- **LEAN_NUM_THREADS.** The drop-in's `LEAN_NUM_THREADS=8` never reached Lake: lts-prebuild's build runs
  `env -i PATH=... lake build`, which clears it (also in lts-want-fix's lts-prebuild, so on prod today the prebuild's
  lake and lean run with every core). lts-prebuild now passes it through (`LEAN_NUM_THREADS=<n>` in the `env -i`
  list, 1-999 only). **A behavior change on prod**: the `all` pass gets at most 8 threads, as the drop-in meant; to keep
  today's behavior, drop `LEAN_NUM_THREADS=8` from the drop-in. `lts-prebuild-queued` (transient, not covered by the
  drop-in) is unchanged. `RED_ORDER=newest` is the script's default already.
- **harden-users.sh** also stops `lts-prebuild-feed.timer`, `lts-prebuild-feed` and `lts-prebuild-queued` while it
  migrates, installs `lts-prebuild-feed` to `/usr/local/sbin`, the drop-in and the feed's units (not
  `lts-prebuild.service`: prod's is kept), and restarts the feed's timer if enabled. lts-state-migrate's and
  lts-state-rollback's quiesce notes name the feed and `lts-prebuild-queued` too.
- `systemd-analyze verify` on the three units (with the drop-in): no findings besides the absent executables in the
  test container.

## r4: big texts through pipes; the snapshot race of Dec 6 (lts-dev-1)

`lts-check-parity-r4` = `lts-check-parity-r3` (3e38873) + fbf015c (the log to jq through `--rawfile`, from
`lts-check-jqfix`) + two commits: the rest of the argument-size fix, and the fix of the race below.

### Texts over 128 KB

Linux refuses one argument (or environment string) over 128 KB (`MAX_ARG_STRLEN`): the program does not start. fbf015c
moved Lean's log out of jq's arguments (`--rawfile log <(printf %s "$log")`). That is right, and the process
substitution works where lts-check runs: bash, as lts through sudo, outside any sandbox (bwrap wraps only lake, lean,
lint and prooflen; `lts-api.service` sets no `PrivateDevices`/`ProtectProc`; systemd's private `/dev` would have
`/dev/fd` anyway). It fails only where `/dev` has no `fd` link (shown here with a bare tmpfs on `/dev`). r4 moves
every other text of unbounded size off the command line too, each of which also gave "checker printed no verdict"
(jq not started) or a fault instead of check.sh's verdict:

- `reject`'s reason and extra JSON: a lint refusal is `"lint: " + every error`, and `lint_errors`;
- `res`'s reason and `axioms`: "uses forbidden axioms: <list>" for a file that declares thousands of axioms;
- `fault`'s and `tfault`'s reason ("could not build imported module(s) <every import>");
- lint's result to the audited-file builder (a python argument), the theorem name to the axiom reader.

They go through `--rawfile`/`--slurpfile` on a process substitution, or stdin. A NUL in Lean's output made grep call
`out.log` binary, so the error lines were not found and a "does not compile" became the fault "exit 1 without an
error line": `grep -a`. A NUL cannot be in a bash string (dropped); invalid UTF-8 becomes U+FFFD in jq.
`test/run.sh` adds a ~300 KB Lean log (rejected, the log kept), a NUL and invalid UTF-8 in the log, 3000 lint errors,
12000 forbidden axioms. fbf015c alone fails three of the four, r3 all four.

### The race: "could not build imported module(s) OMAStatements.S_mo_100026 ... permission denied ... S_mo_100026.setup.json"

Seen once on lts-dev-1 around 17:50Z, just after lts-fcsync made a new snapshot (17:47); the fault named
`/srv/lts/state/snap/dc8a94cc…/.lake/build/ir/OMAStatements/S_mo_100026.setup.json`.

**What Lake 4.33.1 writes in place.** From its source (`src/lake/Lake/Build/Module.lean` `Module.buildLean`,
`Actions.lean` `compileLeanModule`, `Common.lean` `buildAction`): a module that is out of date, or has no trace, is
rebuilt by (1) removing its outputs (`clearOutputArtifacts`: `.olean`, `.ilean`, `.c`, … — unlinks, which a read-only
file does not prevent), (2) writing `ir/<module>.setup.json` with `IO.FS.writeFile` (O_TRUNC, in place, *not* removed
first), (3) Lean writing the outputs anew, (4) writing `<module>.trace` in place. So the files a rebuild opens for
writing are the setup.json and the trace, and the setup.json first. (This corrects "Lake writes .ilean, .c, the hash
files in place" above: in 4.33.1 they are removed first.)

**Where a read-only setup.json comes from.** Only from the harvest. `lts-snap update` drops every `*.setup.json` of a
new snapshot (r3 `lts-snap`:174-177) before lts-fcsync makes its files read-only (r3 `lts-fcsync`:134); Lake's own are
writable (umask 022); lts-helper-copy excludes them. But `lts-snap harvest` linked *all* of a module's files from the
old snapshot into the current one, the setup.json included, after `chmod a-w` on each (r3 `lts-snap`:249-259). So
after a flip, every module a pinned check or prebuild unit built in the old snapshot arrives in the current one with
a read-only setup.json shared with the old snapshot (and is made read-only in the old one as well).

**Why Lake then rebuilt that module.** It must have been out of date, or without its trace, in that snapshot. The r3
scripts allow both:

1. *The harvest is not atomic per module and nothing repairs it.* It links file by file, trace last
   (r3 `lts-snap`:249-264). lts-fcsync is run synchronously by lts-check (`sync_main`, an `oma_commit` ahead or a
   missing import, r3 `lts-check`:195-196), and lts-kill (gateway timeout or cancel) kills lts-check's whole process
   tree (`kill_tree`), lts-fcsync and its harvest included; a stop of lts-fcsync.service does the same. A module whose
   links stopped before the trace stays in the current snapshot as read-only links without a trace: the fast path
   (r3 `lts-check`:399-400) sends every check importing it to Lake, which fails on the setup.json; and no later
   harvest takes the module again (`rel not in cb.files`, r3 `lts-snap`:224).
2. *The harvest accepts a module whose imports are other builds.* It requires the imports to be built in the current
   snapshot (`cb.traced(d)`, r3 `lts-snap`:246), not to be the builds the module was compiled against. Right after a
   flip the same chain is often built twice: by checks still pinned to the old snapshot, and by checks or the
   prebuild on the new one. Lake's trace of a module hashes its imports' `.olean` bytes; if the two builds of an
   import differ, the harvested module is out of date in the current snapshot.

Either way Lake removes the module's outputs and fails on the read-only setup.json, so the module stays unbuilt in
that snapshot and every check importing it faults (on the setup.json; in case 2, once that is swept, on the
read-only trace), until the next snapshot (18:01) drops it (no `.olean`) and every setup.json. (lts-prebuild-feed, where it runs, deletes each minute a current snapshot's
setup.json older than 5 min whose module has a newer trace: in case 2 that leaves a window of about a minute after
the harvest; in case 1 there is no trace, and nothing removed it.) Never a wrong verdict: the build failure is a fault. Also, the harvest held only the current
snapshot's build lock (r3 `lts-fcsync`:151-157) while it made files of the old snapshot read-only, where a pinned
check or a prebuild unit could still be running Lake.

Which of 1 and 2 happened at 17:50 needs lts-dev-1's state (not looked at from here; read-only):

```
S=/srv/lts/state/snap/dc8a94cc*        # if it still exists (removed once unused after 18:01)
stat -c '%h %a %i %n' $S/.lake/build/ir/OMAStatements/S_mo_100026.setup.json $S/.lake/build/lib/lean/OMAStatements/S_mo_100026.*
journalctl -u lts-fcsync --since '2026-12-06 17:40Z' --until '2026-12-06 18:10Z'
journalctl -u lts-api --since '2026-12-06 17:40Z' --until '2026-12-06 18:10Z' | grep -iE 'kill|cancel|timeout'
```

A setup.json of mode 444 is a harvested one (Lake writes 644; 2 links while the old snapshot exists): with no
`.trace` beside it, 1; with a `.trace` (and no `.olean`: Lake removed it before failing), 2.

### The fix

- **lts-snap harvest** never links a `*.setup.json`; links a module only when each of its workspace imports in the
  current snapshot is the very build it was compiled against in the old one (same `.olean` and `.trace` inodes:
  inherited by both, or harvested), else leaves it for the current snapshot to build; and first **heals** what an
  interrupted harvest left: a module without a complete build whose files are read-only loses its files (in the
  current snapshot only), and a read-only setup.json goes. Its output says `healed`.
- **lts-fcsync** harvests under both build locks, the old snapshot's and the current one's (10 s each): never while a
  Lake runs in either. A busy lock defers the harvest to a later run (the 2 h rule unchanged).
- **lts-check**, a lost race: when its module build fails with "permission denied" (error code 13), it pins again
  (the newest snapshot). On a new snapshot the shortest rule and lint run again and the build is redone there, so
  the whole check reads that one snapshot. On the same snapshot it first removes, under the build lock and in that
  snapshot only, every output of the modules Lake could not write (a removal unlinks one name; the other snapshots
  keep their files), and builds once more. A second failure is a fault ("… (exit 1, after a retry)"). The result
  says `build_retry: 1`. A check otherwise stays on its snapshot for its whole run (as before), and a `lean_path_fcmain`
  entry left on the flip link (a form the pin cannot rewrite) is a fault.
- **lts-prebuild** stops a unit within ~1 s when main's snapshot moves on (and does not start one in a snapshot that
  is no longer current: exit 96), so that the old snapshot's harvest is not held up by a unit of up to 3 h; `all`
  re-pins after `MOVED_WAIT` (150 s: one lts-fcsync run harvests what the unit finished), `queued` once at once. A
  unit that hit "permission denied" puts no module on the skip list.

### Tests

`test/lake-snap.stub` (installed by `test/snap.sh`) does what Lake 4.33.1 does above, refuses to write a read-only
file as Lake running as lts would (the tests run as root), and can hold a build (`lake.hold`) or make each `.olean`
differ (`lake.nondet`). `test/snap.sh` (+20 checks):

- **A. main swapped during a build.** A check's lake holds in snapshot M7 after S_q, at S_r; M8 is made meanwhile
  (S_q shared, the half-built S_r and every setup.json left out); a sync while the lake holds does not harvest M7;
  the check ends accepted with `env_commit` M7; the next sync harvests S_r into M8 without its setup.json.
- **B. an interrupted harvest** (killed at a module's trace): the module is rebuilt as new files in the current
  snapshot (the old one's untouched); r3's leftover (a read-only setup.json of an unbuilt module) is removed by the
  retry (`build_retry: 1`); the next lts-fcsync heals a partial module and harvests it whole.
- **C. a lost race while main moved on:** the check pinned to M9 fails on a read-only output, re-pins to M10, runs
  lint again and builds there: accepted, `env_commit` M10, `build_retry: 1`.
- **D. an import built anew in the current snapshot** (`.olean` bytes differ per build): its importer built in the old
  snapshot is not harvested; a check builds it in the current one.

With r3's lts-check, lts-fcsync and lts-snap the same file fails 12 of its checks, with lts-dev-1's message
("could not build imported module(s) OMAStatements.S_t (exit 1)", "permission denied (error code: 13, …/.lake/build/
ir/OMAStatements/S_t.setup.json)"). `test/state.sh` (+2): a `lts-prebuild queued` unit held in M2 while main moves
to M3 is stopped and built in M3.

On lts-dev-1 with the real Lake (not run here): `test/snap-lake.sh` as before, and the r4 cases by hand — a check
importing a module built in the old snapshot right after a flip, and `lts-fcsync` killed (`kill -9`) during its
harvest (`journalctl -u lts-fcsync`), then a check importing the module: accepted, no "permission denied".

## r5: the answers to the r4 reviews

`lts-check-parity-r5` = `lts-check-parity-r4` (d2c556f) + the lts-kill fix (a separate commit, made to be picked onto
prod's lts-want-fix scripts as they are; see 7.) + the fixes below. Line numbers are r4's.

### Must fix

1. **The same-snapshot retry lost the requested commit** (lts-check:106, :456-465). `pin` sets `env_commit` to the
   snapshot's commit, and the retry looked `oma_commit` up again only when the snapshot changed: a check for M6
   (proofs only, served by M4's snapshot) that lost a race was retried on M4 and accepted with `env_commit` M4, while
   lint and the shortest rule had read M6. Now every re-pin goes through `repin`, which looks `oma_commit` up again
   (the start, a missing import's sync, the retry); `prechecks` records the commit it read (`PRE_COMMIT`), runs again
   when a re-pin changes it, and a verdict whose `env_commit` is not that commit is a fault (`pinned_still`).
   Test: snap.sh R1 (`oma_commit` M12P served by M12, a lost race retried there: `env_commit` M12P, `lint_commit`
   M12P, `snapshot_commit` M12, lint run once).
2. **The permission-denied retry and HEAL** (lts-check:422-428, :454-466). The retry on the same snapshot is now a
   repair done entirely under the build lock (`REPAIR_PY`):
   - the modules are those named on Lake's "permission denied" lines only: the path on the line (the setup.json
     form, `permission denied (error code: 13, <path>)`) or on the `file: <path>` line Lake 4.33.1 prints after it
     (the trace form, seen with the real Lake here), under the pinned snapshot's `lib/lean` or `ir`;
   - for each: all its files when it is not fully built (no `.olean` or `.trace`, or an empty one: a 0-byte `.olean`
     is not built), else only its read-only `setup.json` and read-only `.trace` (Lake tried to rebuild it, so that
     trace is stale). A module another check has just rebuilt is fully built and writable: nothing of it goes;
   - then a real build (no fast path, no union), then the check that every repaired module has a non-empty `.olean`
     and `.trace`, both writable (written by Lake here, not shared links), the trace not older than the `.olean`, and
     `lake build --no-build` of the check's imports (Lake finds everything up to date). Anything else: a fault
     ("… (exit 97, after a retry)"), never an accept.

   Codex's case (Lake writes the `.olean`, then is refused the read-only trace: `built()` true, and r4's retry skipped
   its body) is snap.sh R2 with the stub, and snap-lake.sh with the real Lake 4.33.1 (the repair removes only the
   trace; Lake rebuilds; verified; `--no-build` up to date; the other snapshot unchanged). Two concurrent checks:
   snap.sh R3 (c2's retry leaves the S_k2 that c1 built and is loading untouched; r4 removed it and c1 faulted).
3. **lts-fcsync copied and froze the current snapshot without its build lock** (lts-fcsync:121, :132-134). It now
   links, of `.lake/build`, only the modules whose build is complete and frozen (`lts-snap seed`: every file
   read-only, each link checked to be the inode seen, a module with any writable file or a setup.json left out), so
   no file Lake may be writing is linked and the freeze (`chmod a-w`) touches only the new snapshot's own files. What
   the current snapshot built itself comes over by the harvest, under both build locks, as for any old snapshot. No
   wait on the build lock, so a flip is never deferred. (The legacy base, the first snapshot's source, is linked
   whole: no Lake runs there.) The cost: a module built in the current snapshot reaches the next one by the harvest,
   at the flip or a later run, instead of at once. Test: snap.sh R4 (a snapshot made while a Lake holds the current
   one's build lock: its own S_k4 and the unfinished S_k5 stay writable and are not linked, the frozen S_q is; S_k4
   harvested once the lock is free), and the r4 swap test (A) now expects S_q harvested, not shared at once.
4. **Harvest could link stale modules.**
   - *Header parser* (lts-snap:59-65): replaced by a full parse of Lean 4.33.1's header (`header`): whitespace,
     `--` and nested `/- -/` comments anywhere between tokens (`/- c -/ import X`), `module`, `prelude`,
     `[public] [meta] import [all] X`, one name per `import`, the header ending at the first other token. Where it
     could read otherwise than Lean (a tab, a BOM, an unterminated comment, a doc comment, `import` without a name, a
     name not followed by a space, comment or end) it says *unsure*. snap-lake.sh checks it against `lean --deps` of
     the real Lean 4.33.1 on 25 headers (21 it is sure of: all agree).
   - *Lake's metadata*: Lake 4.33.1's `.trace` lists a module's imports (`inputs` → `["deps", [..., ["imports",
     [["X transitive imports (legacy)", h], ["X:importAllArts", h]]]]]`, a hash alone for none; checked on real
     traces in snap-lake.sh). `.olean`/`.ilean` were not used: the trace is JSON and is written last.
     `deps` takes the imports from the trace when there is one, else from the header; unsure (a JSON trace of
     another form, an unsure header without a trace, or both and they differ): not linked.
   - *Transitive closure* (lts-snap:282): a module is linked only when every module it imports, transitively, is in
     the current snapshot the very build it is in the old one (or harvested in this run).
   - `update` (the new snapshot) uses the header's imports and the trace's together, and drops the build of a module
     whose imports are unsure (`dropped.unsure`).

   Tests: snap.sh R5 (`/- c -/ import S_da`: S_dm dropped with S_da changed; C → B → A with A built anew: C not
   harvested, nor `/- c -/ import S_ca`; a module without imports harvested; the header cases), snap-lake.sh.
5. **`lts-prebuild all`**: (a) `yield` and the wait after main moved on (`moved_wait`) give the snapshot back
   (`unpin`) first, and the wait for the build lock (in 5 s slices) ends with 96 when main moves; (b) the heavy pass
   puts nothing on the skip list after "permission denied"; (c) the heavy pass handles 96 as the light pass does:
   log, sweep, let the old snapshot go, wait `MOVED_WAIT`, then again in the new snapshot unless the module came
   over built. Tests: state.sh P1, P2.
6. **A unit just started could miss its kill** (lts-prebuild:57-72). The unit is signalled as its process group and
   as its pid (`sig`); a stop is TERM (and CONT), then KILL after 15 s. Test: state.sh P3 (a slow `setsid`: main
   moves before the group exists; the unit stops and is built in the new snapshot; r4 stayed in the old one).
7. **lts-kill left the submission on disk** (lts-kill:12-14). lts-check writes the content-addressed dir's hash to
   `$W/cd` before it makes the dir; lts-kill, after the kill, reads it (64 hex digits, else nothing), and removes
   `work/c/<hash>` and its lock unless another job with the same file holds the lock (that job removes it when it
   exits). The path is `${W%/*}/c/<hash>`, the job's own work root: it cannot leave it, and the same line works with
   prod's `/srv/lts/work`. Commit `bc62afe` (lts-kill and two lines of lts-check), alone: it cherry-picks cleanly onto
   origin/lts-want-fix (tried in a scratch worktree, not pushed), and prod's scripts with it remove the copy in the
   fake tree. Test: run.sh (all three layouts): the copy another job holds stays, the killed job's copy goes.

### Minor

- **Size of the answer**: `fit` (see "lts-check", Size). run.sh: 40000 lint errors (4.4 MB) and 300000 forbidden
  axioms (~5 MB): rejected, under 4 MiB, the lists and reasons cut with their markers (r4: 9 MB, no verdict).
- **Module lists**: written to `$W/mods` (and `$W/union`), read inside the sandbox (`lake_in`): no list on
  lts-check's own command lines (timeout, bwrap, env). Lake itself still takes the names as arguments.
- **heal** tolerates a file gone meanwhile (FileNotFoundError: the setup.json sweep).
- **Lock order of the harvest**: the current snapshot's build lock first, then the old one's; the current one busy
  for 10 s ends this run's harvests (no 10 s wait per old snapshot).
- **`env_pinned`** is set only after `LEAN_PATH` is checked (and false again as soon as a re-pin drops the old hold).
  Test: snap.sh (`lean_path_fcmain` on the flip link: fault, `env_pinned` false; r4 said true).
- **pin** checks that the lock it holds is the snapshot's `use.lock` (same inode); lts-prebuild's pin too.

### Not a fix: Lean's messages in stored results

Codex noted that the log of a stored result (Lean's messages) can quote the submission. The retention rule agreed on
Dec 5 (site maintainer) keeps the hash, the verdict and the log for a job; the log is therefore allowed, and r5 changes
nothing there. (The file itself is erased at the job's final state: its work dir, and with 7. its content-addressed
copy.)

### Tests (r5)

All in the repo, all run here: see the table in "Tests". Each new test fails on r4's scripts (the new tests run with
r4's lts-check, lts-fcsync, lts-snap, lts-prebuild and lts-kill): run.sh 4 checks of the size caps and 2 of lts-kill
(plus each later check's "left in work" until the copy is swept); snap.sh 13; state.sh 4; snap-lake.sh 3.

Not tested here: `pin`'s use.lock inode check (it needs the lock file replaced between the open and the check); the
real Lake for the concurrent case and for the prebuild (the stubs do what Lake 4.33.1 does in each case, and the real
Lake 4.33.1 runs snap-lake.sh here).

## r6 on prod (Dec 6): the first snapshot's dropped builds (57590c3, fd66d29)

At the switch (22:19Z), the first snapshot made from the migrated in-place workspace (`fcmain.base`) kept 45,508 module
builds and dropped 1,406 as `unsure` and (its stats said) 17,390 as `dep_unbuilt`. Every one of them was built and up to
date for Lake in `fcmain.base` (`lake build --no-build`, read-only, on a sample of reductions, FormalConjecturesUtil and
FormalConjectures modules: "All targets up-to-date"). Two bugs in `lts-snap`, one after the other.

### 57590c3: Lake's module-system captions

`trace_imports` accepted only `<M> transitive imports (legacy)` (and any `:<facet>`). Lake 4.33.1 writes one pair per
import (`addImport`, `ModuleImportInfo.nil`, `computeExportInfo` in `src/lean/lake/Lake/Build/Module.lean`): a file that
is not a `module` with `(legacy)` + `:importAllArts`; a `module` with `(public)` + `:importArts`, `(meta)` +
`:importArts (meta)` for `meta import`, `(all)` + `:importAllArts` for `import all`. FormalConjectures,
FormalConjecturesForMathlib and FormalConjecturesUtil are `module`s: all 1,406 builds were "bad", so `unsure`, and
`update` dropped them and the 16,236 reductions that import them (the stats counted 1,154 unsure modules a second time
as `dep_unbuilt`). On prod's 63,372 traces the captions are exactly those (80,686 legacy pairs, 2,160 public, 24 meta,
5 traces with no imports). Now:

- the caption regex is exactly Lake's set; any other caption is still `bad` (fail closed);
- `update` reads every build's imports (`edges_of`) before the `dep_unbuilt` pass: `edges_of` drops an unsure build,
  and an importer visited before it kept its build (an importer of an unsure module could survive);
- `dep_unbuilt` no longer counts a module `edges_of` already dropped as unsure.

On `fcmain.base` the fixed `update` keeps 63,150, drops none. Tests (snap-lake.sh, real Lake 4.33.1): a module-system
library built in the legacy base (`module` with a plain, a `meta` and an `import all` import; a non-module importing it)
is kept by the first snapshot, up to date for Lake there, linked into the next; `trace_imports` reads the four forms;
an unsure module (a trace with an unknown caption) is dropped with both its importers, whatever the walk order.

### fd66d29: harvest compares sources by bytes when the inodes differ

`harvest`'s `same_src` compared inodes only. `lts-fcsync` links the workspace's directories into a new snapshot
(`cp -al`) but copies its top-level files (`cp -a`): `FormalConjecturesUtil.lean` and
`FormalConjecturesForMathlib.lean` get a new inode in every snapshot, so no module importing them (all of
FormalConjectures; the reductions through it) was ever harvested, from `fcmain.base` or from one snapshot to the next.
Harvesting `fcmain.base` into the current snapshot with 57590c3 linked 279 of 17,642 candidates. `same_src` now also
accepts two regular files of the same size and the same bytes (Lake's trace hashes the source's bytes: the same input).
The rest of the harvest is unchanged: the whole import closure must have the same sources, and every import must be,
in the current snapshot, the very build it is in the old one (same `.olean` and `.trace` inodes).

Test (snap-lake.sh): a top-level module `FCT` (a copy, another inode, in each snapshot) and `FCU.E` importing it, built
in K1 after K2 was made: harvested into K2, up to date for Lake. 33/33 and `STATE=1` 33/33 on lts-dev-4; 57590c3's
lts-snap fails the 2 new checks, r6's 4 of 57590c3's.

### On prod

`lts-snap` fd66d29 (sha256 5522c439…) installed at 22:57Z, then `lts-snap harvest /srv/lts/state/fcmain.base <current>`
as lts under `fcsync.lock` and the current snapshot's build lock, lts-prebuild stopped meanwhile (lts-api not):
17,363 of 17,363 candidates linked in 51 s (279 more at 22:54 with 57590c3). The prebuild's count went from 17,205
unbuilt to 591; the next snapshot (f30b72d) kept 63,753 builds, `dep_unbuilt` 0, `unsure` 0, seed linked 63,753.
Scripts and logs: `scratch/lts-api/parity-r6/seedfix/` (deploy-seedfix.sh, rollback-seedfix.sh: the previous lts-snap
back; harvested links stay, they are valid builds). Not run on these two fixes: snap.sh and state.sh (their fake
`/srv/lts` tree needs a VM without a real install).

## Shadow runs (4554d1b) and the gateway binary

`lts-api/bin/lts-api` is the gateway built from 4554d1b on lts-dev-4 (Ubuntu 26.04, cargo/rustc 1.93.1,
`cargo build --release --locked`; GLIBC ≤ 2.39; `cargo test` 19/19), sha256 in `bin/SHA256SUMS`, running on lts-check-1
since 22:58Z Dec 6 with `LTS_SHADOW_KEYS=lts-shadow-1` (drop-in `lts-api.service.d/shadow.conf`). Smokes on prod: a site
key with `skip_checks` → 400; the shadow key with `["lint"]` → 400; the shadow key with `["shortest"]` on main's own
proof at HEAD → accepted, `shadow: true`, `parity: "shadow"`, `checks[0]` `shortest_skipped`; the site key on the same
file → rejected by `shortest`; both jobs' content erased at their final state. Scripts and logs:
`scratch/lts-api/shadow-skip/` (deploy-shadow.sh, rollback-shadow.sh, shadow-smoke.py).
