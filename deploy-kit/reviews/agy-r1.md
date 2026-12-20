# Independent Code Review: `deploy-kit/hetzner/install.sh` (`bootstrap`) and `deploy-kit/hf-space/`

## Verdict
**Request changes (do not deploy as-is).**
1. **`hetzner/install.sh` (`bootstrap`)** matches the `fcmain.base` layout expected by `lts-fcsync`/`lts-snap`/`lts-check`, but will stall or fail on a fresh box because `lts-fcsync`'s `git archive` runs against a blob-less `oma.git` with zero prefetched blobs (plus idempotency and permission edge cases).
2. **`hf-space/`** has two critical blockers/security regressions — `leanfastd`'s `bwrap` sandbox still exposes `/srv/lts/state/work` (leaking concurrent submissions and plaintext `OMA_AUDIT_*` nonces even with `SANDBOX=1`), and Hugging Face's container seccomp/AppArmor runtime may block `unshare(CLONE_FS)` and user namespaces outright — along with `keys.json` exposure to `lts-check`'s `bwrap` sandboxes, no-retention gaps (`store/commands`, `store/crash` rename, unchecked swap), warm-up stalls/disk exhaustion, and a ~2.5 GB image-layer copy-up waste.

---

## Findings

### Critical

#### C1. `leanfastd`'s bubblewrap sandbox leaves `/srv/lts/state/work` readable, leaking concurrent submissions and plaintext `OMA_AUDIT_*` nonces even in sandbox mode
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:107-110` (interacting with `deploy-kit/hetzner/files/srv/lts/bin/lts-check:36,750-792`)
- **What is wrong**: On the production VM, `leanfastd` runs as user `lf`, while `/srv/lts/state/work` is `lts:lts 0700` (`install.sh:53`) and `lts-check` creates job directories and content copies with `umask 077` (`lts-check:36`), so the kernel blocks `leanfastd` from reading `/srv/lts/state/work`. In `hf-space`, `lf` and `lts` collapse to uid 1000 (`lts`), and `start.sh:107-110` runs `leanfastd` with `--ro-bind / /`, hiding `/srv/lts/api` (`--tmpfs`) and `/srv/lts/state/audit.key` (`--ro-bind /dev/null "$KEY"`), **but never hides `/srv/lts/state/work`**. Because `leanfastd` receives file contents over `/run/leanfast/leanfastd.sock`, it never needs filesystem access to `/srv/lts/state/work`.
- **Concrete failure scenario**:
  1. *Cross-job confidentiality breach*: Untrusted compile-time Lean code (macro/elaborator bypassing parser-only `lint.py`, which `README.md:163` explicitly warns is *"a parser, not a sandbox"*) runs inside `leanfastd` with `SANDBOX=1`, lists `/srv/lts/state/work/j_*` and `/srv/lts/state/work/c/*`, reads other concurrent submitters' private Lean proofs, and prints them into diagnostics returned in the verdict JSON `log`.
  2. *Audit-marker secrecy bypass*: `lts-check:752,790` writes the full audited file — containing the secret `OMA_AUDIT_<32-hex-hmac>` marker in plaintext — into `/srv/lts/state/work/j_<id>/run/<B>` and `/srv/lts/state/work/c/<sha256>/<B>`, and passes that path as the file name to `leanfast`. Compile-time Lean code can read its own audited file on disk and extract the exact HMAC marker directly, defeating `--ro-bind /dev/null "$KEY"`.
- **Suggested fix**: Add `--tmpfs /srv/lts/state/work` (and `--tmpfs /srv/lts/state/fcwant --tmpfs /srv/lts/timing`) to the `bwrap` command in `start.sh:107-110`.

#### C2. `unshare(CLONE_FS)` and unprivileged user namespaces (`bwrap`) are likely blocked by Hugging Face Spaces' seccomp/AppArmor profile
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:55-75`, `deploy-kit/hf-space/README.md:59-68`
- **What is wrong**: `start.sh:55-56` unconditionally aborts (`FATAL: this runtime refuses unshare(CLONE_FS)`) if `os.unshare(os.CLONE_FS)` fails, and `start.sh:61-69` aborts unless `bwrap --unshare-all` succeeds or `LTS_ALLOW_NO_SANDBOX=1` is set. Both Docker's default seccomp profile and Kubernetes `RuntimeDefault` seccomp block `unshare(2)`, `clone(CLONE_NEWUSER)`, and `mount(2)` with `EPERM`, and Hugging Face Docker Spaces do not allow passing `--security-opt seccomp=unconfined` or `apparmor=unconfined`.
- **Uncertainty**: I cannot test Hugging Face's live Spaces runtime offline from here; as `README.md:64` notes, whether HF allows `unshare(CLONE_FS)` is currently unverified.
- **Concrete failure scenario**: After a 30–60 minute Space image build, the container starts and immediately crash-loops on `start.sh:55` with `Operation not permitted`, never opening port 7860. Even if `unshare(CLONE_FS)` succeeds while user namespaces are blocked, the Space cannot run sandboxed and forces `LTS_ALLOW_NO_SANDBOX=1` (losing process/network/filesystem isolation).
- **Suggested fix**: Before building the full image on HF, run a minimal 10-line Docker Space probing `python3 -c 'import os; os.unshare(os.CLONE_FS)'` and `bwrap --unshare-all ... true`. If HF blocks `unshare(CLONE_FS)`, `leanfastd` will need a non-`unshare` execution path (or cannot run on HF Spaces).

---

### High

#### H1. `hetzner/install.sh` `bootstrap` runs `lts-fcsync` (`git archive`) on a `--filter=blob:none` clone with zero prefetched blobs
- **Location**: `deploy-kit/hetzner/install.sh:94-96, 138-139` (interacting with `deploy-kit/hetzner/files/srv/lts/bin/lts-fcsync:196`)
- **What is wrong**: `install.sh:94` creates `/srv/lts/oma.git` with `git clone --bare --filter=blob:none` (all commit trees, **zero blobs**). Then `bootstrap()` runs `sudo -u lts -H /srv/lts/bin/lts-fcsync` (`install.sh:139`) without prefetching blobs first (and without checking `[ -f /srv/lts/oma.git/HEAD ]`). `lts-fcsync:196` runs `git archive --format=tar "$main" tools data statements reductions | lts-snap update "$T"`. Unlike a sparse checkout, `git archive` on a blob-less partial clone lazily fetches missing blobs individually rather than in one pack. (Notably, `hf-space/rootfs/opt/lts-space/bootstrap.sh:14-15,35-44` already documents and works around both this lazy-fetch issue and GitHub's slowness serving `--filter=blob:none` over 346k commits.)
- **Concrete failure scenario**: On a fresh Ubuntu box built via `install.sh base && install.sh toolchain && install.sh bootstrap`, `toolchain` may first crawl/fail cloning 346k commits' trees; even if it finishes, `bootstrap` stalls inside `lts-fcsync` issuing ~90,000 sequential HTTPS promisor fetches to GitHub until GitHub rate-limits/resets connections and `lts-fcsync` exits non-zero with no snapshot created.
- **Suggested fix**: In `install.sh` `bootstrap()`, check `[ -f /srv/lts/oma.git/HEAD ]` and, when `[ ! -L $S/fcmain ]`, batch-prefetch `tools data statements reductions` via a temporary sparse worktree (as `hf-space/rootfs/opt/lts-space/bootstrap.sh:37-44` does) before running `lts-fcsync`. (Note: do **not** blindly copy `--filter=tree:0` to Hetzner `toolchain` unless `lts-prebuild all`'s `git log --diff-filter=A` is also replaced, because `lts-prebuild all` needs commit trees.)

#### H2. Even in `SANDBOX=1` mode, `lts-check`'s `bwrap` sandboxes (`lint.py`, `prooflen.py`, `lake build`) can read `/srv/lts/api/keys.json` and `/srv/lts/api/lts.db`
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:74, 152, 159`, `deploy-kit/hf-space/Dockerfile:139` (interacting with `deploy-kit/hetzner/files/srv/lts/bin/lts-check:369, 415, 490`)
- **What is wrong**: On the production VM, `lts-check` runs as `lts`, while `/srv/lts/api` is `ltsapi:ltsapi 0700` (`install.sh:52`) and `keys.json` is `ltsapi:ltsapi 0600` (`install.sh:154`), so none of `lts-check`'s `bwrap` children can open `/srv/lts/api/*`. In `hf-space`, `lts-api` and `lts-check` share uid 1000 (`lts`), `/srv/lts/api` is `lts:lts 0700`, and the verbatim upstream `lts-check` only hides `audit.key` (`--ro-bind / / "${HIDEKEY[@]}"`), **not `/srv/lts/api`**. `start.sh` hid `/srv/lts/api` only for `leanfastd`, leaving it readable inside `prooflen.py`, `lint.py`, and `lake build`.
- **Concrete failure scenario**: `lint.py` parses and evaluates untrusted submitted Lean files (e.g., `**` expressions noted at `lts-check:412`). Any code-execution bug in `lint.py` or `prooflen.py` (or a compromised module during `lake build`) reads `/srv/lts/api/keys.json` (all gateway HMAC secrets) and `/srv/lts/api/lts.db` (all queued submissions across keys) and leaks them via stderr/error messages.
- **Suggested fix**: In `SANDBOX=1` mode, place a small wrapper (e.g. `/opt/lts-space/sandbox/bwrap`) ahead of `/usr/bin` on `RUNPATH` that injects `--tmpfs /srv/lts/api` before `--`/the command and `exec`s `/usr/bin/bwrap`. This closes the gap while keeping upstream `lts-check` byte-for-byte unchanged.

#### H3. No-retention regressions vs production: `store/commands` is writable via rename, `store/crash` is renameable in no-sandbox mode, and host swap is never checked
- **Location**: `deploy-kit/hf-space/Dockerfile:141-143`, `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:47-51, 101-113`
- **What is wrong**:
  1. `Dockerfile:141-143` makes `/var/lib/leanfast/state/store` owned by `lts` (`0755`) and its subdirectories `store/crash` and `store/commands` owned by `root:root 0755`. Because uid 1000 owns and has write permission on the parent directory `store/`, POSIX permits uid 1000 to `rename()`/`rmdir()` a root-owned empty subdirectory and `mkdir` a writable replacement. Inside `SANDBOX=1`, `start.sh:108` protects `store/crash` via `--ro-bind /opt/lts-space/empty "$C"` (mountpoint returns `EBUSY` on rename), **but omits `--ro-bind` for `store/commands`** (regressing `leanfastd.service:21` `ReadOnlyPaths=.../store/commands`). In `SANDBOX=0` (no-sandbox mode), **neither** `store/crash` nor `store/commands` is a mountpoint, so `store/crash` can be renamed and replaced with a writable directory.
  2. Production disables swap and verifies `swapon --show` is empty (`install.sh:31-33, 174`; `CUTOVER.md:29`: *"Swap would keep pages of checked files on disk"*). `start.sh` never checks `/proc/swaps` and `README.md` does not disclose swap risk in its *Security* section.
- **Concrete failure scenario**: (a) Compile-time code in `leanfastd` renames `/var/lib/leanfast/state/store/commands` (both modes) or `store/crash` (`SANDBOX=0`) and recreates it writable, defeating the empty read-only directory invariant until restart. (b) On a container host with swap enabled (no `MemorySwapMax=0` cgroup guarantee from inside the container), RAM pages of `leanfastd` or `lts-api` holding submitted Lean files or `keys.json` secrets are paged to host swap.
- **Suggested fix**: Add `--ro-bind /opt/lts-space/empty /var/lib/leanfast/state/store/commands` to `start.sh:108` and verify `store/commands` alongside `store/crash` in `start.sh:49,101`. Check `/proc/swaps` in `start.sh` at startup (warn loudly or fail closed unless overridden) and document the host-swap limitation in `README.md`.

#### H4. Warm-up / prebuild defects: permanent `SIGSTOP` stall on the recommended 256 GB tier, container cgroup memory blindness, concurrent `lts-prebuild queued` collision, dropped chunks, and CPU-tier disk exhaustion
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:124-146`, `deploy-kit/hf-space/rootfs/opt/lts-space/shims/systemctl:4`, `deploy-kit/hf-space/rootfs/opt/lts-space/shims/systemd-run:6-16`, `deploy-kit/hf-space/README.md:27-28, 94, 110-112` (interacting with `deploy-kit/hetzner/files/srv/lts/bin/lts-prebuild:63, 83-86, 142-150`)
- **What is wrong**:
  1. *Stall on recommended 256 GB tier*: `lts-prebuild:85-86` sends `SIGSTOP` to its `lake build` process group (including `timeout`, while still holding `$BUILD_LOCK`!) whenever `leanfastd` RSS exceeds `LTS_LF_PAUSE_GB` (default **30 GB**) and only resumes below `LTS_LF_RESUME_GB` (default **26 GB**). Neither `start.sh` nor `README.md` sets these variables, even though `README.md:111` configures the 256 GB tier with `LF_MEMORY_IDLE_RESTART_GB=90` and `LF_MEMORY_SOFT_GB=110`.
  2. *No container memory cap*: `shims/systemd-run` drops `-p MemoryMax=16G`, and `lts-prebuild:63` reads host `/proc/meminfo` (not cgroup memory limits), so `memavail()` does not see container memory pressure on a large multi-tenant host.
  3. *Collision between `warm-up` and `lts-prebuild-feed`*: Both invoke `lts-prebuild queued`, simultaneously clobbering `/srv/lts/state/prebuild.queued.log` (`lts-prebuild:142`) and fighting over `$BUILD_LOCK` (`warm-up` holds it for 200-module chunks up to 1500 s, starving `lts-prebuild-feed` to exit 99 after 600 s since `lts-prebuild-feed` writes no `fcwant` file). `shims/systemctl` always returns `exit 3` (inactive), masking the overlap.
  4. *Silently dropped chunks & missing `.setup.json` sweep*: `start.sh:140-143` ignores `lts-prebuild queued`'s exit code — any preemption by a check (`rc=98`), snapshot move (`rc=96`), timeout (`rc=124`), or single broken module in a 200-module chunk permanently skips the remaining modules in that chunk (`i += n`). Also `lts-prebuild queued` never calls `sweep()`, leaving ~5 MB `*.setup.json` files (~1 GB per chunk) until `lts-prebuild-feed`'s 5-minute sweep (current snapshot only).
  5. *Disk exhaustion on CPU tiers*: `README.md:27-28` says *"any CPU tier with at least 16 vCPU and 64 GB"* works while `LTS_PREBUILD_ALL` defaults to `1`. A full warm-up writes ~39 GB of `.olean`s on top of an ~18–22 GB image plus snapshots and `leanfast` store (`store_cap_gb: 100`), exceeding the ~50 GB ephemeral root disk typical of HF CPU Spaces.
- **Suggested fix**: Derive `LTS_LF_PAUSE_GB`/`LTS_LF_RESUME_GB` from `LF_MEMORY_SOFT_GB`/`LF_MEMORY_IDLE_RESTART_GB` (or expose/document them), serialize `warm-up` and `lts-prebuild-feed` via a shared lock file (with `warm-up` yielding to queued jobs and retrying preempted chunks), read cgroup `memory.max`/`memory.current` if present, default `LTS_PREBUILD_ALL=0` on small disks (checking `df` before warming up), and state the ≥ 200 GB disk requirement in `README.md`.

#### H5. `Dockerfile` duplicates ~2.5 GB of `/mnt/oma/elan` across layers, risks HF builder disk/timeout limits, and aged images can hang on cold-start `git archive`
- **Location**: `deploy-kit/hf-space/Dockerfile:91-106, 154-158`, `deploy-kit/hf-space/rootfs/opt/lts-space/bootstrap.sh:37-44, 74`, `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:83-87`
- **What is wrong**:
  1. *2.5 GB OverlayFS copy-up*: `Dockerfile:91-98` creates `/mnt/oma/elan` (~2.5 GB) in one `RUN` layer; the next `RUN` layer (`Dockerfile:99-106`) executes `chown -R root:root /mnt/oma && chmod -R a+rX,go-w /mnt/oma`, modifying metadata on every file in `/mnt/oma/elan` and forcing OverlayFS to copy-up the entire ~2.5 GB toolchain into the second layer. Combined with Mathlib (~9–10 GB), `oma.git` + `fcmain.base` + `snap/<main>` (~175k files from `BOOTSTRAP_AT_BUILD=1`), the final image approaches ~18–22+ GB uncompressed (plus ~8–10 GB intermediate in `leanfast-build`), threatening HF's builder disk quota and build timeout (~30–60 min; `README.md:34` already estimates 30–60 min).
  2. *Aged-image cold-start hang*: `bootstrap.sh:37` only runs the sparse-checkout batch blob prefetch when `[ ! -L $S/fcmain ]`. With `BOOTSTRAP_AT_BUILD=1`, `$S/fcmain` exists in the image. On a cold restart weeks later, `start.sh:84` runs `bootstrap.sh` -> `lts-fcsync` **without a timeout** (before `lts-api` binds port 7860); `lts-fcsync:196`'s `git archive` lazily fetches every added/changed statement/reduction blob since image build one by one over HTTPS.
- **Uncertainty**: Exact current HF Spaces builder timeout and builder disk limits vary by tier/platform policy and could not be verified offline.
- **Suggested fix**: Run `chown -R root:root /mnt/oma/elan && chmod -R a+rX,go-w /mnt/oma/elan` inside `Dockerfile:91-98` and restrict line 106 to `/mnt/oma/fc` (plus non-recursive `/mnt/oma`). In `start.sh:84` / `bootstrap.sh:74`, if `$S/fcmain` already points to a valid snapshot from the image, either batch-prefetch changed paths before `lts-fcsync` or bound the startup sync with a timeout (falling back to the baked-in snapshot and letting the 2-minute sync loop catch up after port 7860 is up).

---

### Medium

#### M1. No-sandbox `keys.json` deletion race/timeout bug and undocumented `ptrace_scope=0` & snapshot-poisoning escalations
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:165-175`, `deploy-kit/hf-space/README.md:160-171`
- **What is wrong**:
  1. In no-sandbox mode (`KEEP_KEYS=0`), `lts-api` binds port 7860 and begins accepting batches before `start.sh:170` completes its 200 ms poll loop and removes `$LTS_KEYS`, leaving a brief window where jobs can run while `keys.json` is still on disk. Conversely, if `lts-api` takes > 20 s to answer `/healthz` (e.g., running `LTS_KILL` on orphan jobs), the loop finishes and line 171 still deletes `$LTS_KEYS` solely on `kill -0 $GW` without verifying `/healthz` succeeded.
  2. `README.md:169` says *"The secrets then exist only in the gateway's memory"*, omitting two important no-sandbox risks: (a) if the host kernel has `kernel.yama.ptrace_scope=0`, uid-1000 compile-time code can read `/proc/<GW>/mem` directly; (b) uid-1000 code can write a backdoored `tools/lint.py` or `tools/oma_guard.lean` into `/srv/lts/state/snap/<40-hex>` and flip `/srv/lts/state/fcmain`, persisting compromised checker code across subsequent jobs until the Space restarts.
  3. Line 168 appends `$GW` to `PIDS` on every restart loop iteration, leaking stale PIDs into `PIDS`.
- **Concrete failure scenario**: Under slow startup (> 20 s) or a bind error race, `keys.json` is deleted before health is confirmed; or an operator relies on `README.md`'s description of no-sandbox mode without realizing snapshot poisoning persists across jobs or `/proc/<GW>/mem` exposes keys when `ptrace_scope=0`.
- **Suggested fix**: Track `ready=0` in the `/healthz` loop and only `rm -f "$LTS_KEYS"` if `ready=1` (else kill `$GW` and `die`). Update `README.md` to document snapshot poisoning and `ptrace_scope=0`. Reset or replace the gateway entry in `PIDS` instead of appending unboundedly.

#### M2. `hetzner/install.sh` `bootstrap` idempotency, umask/permissions, `safe.directory`, and prerequisite edge cases
- **Location**: `deploy-kit/hetzner/install.sh:106-142`
- **What is wrong**:
  1. *Non-idempotent on partial `$B`, broken `$S/fcmain` symlink, or legacy `$S/fcmain` dir*: Line 110 checks `[ -L $S/fcmain ] || [ -d $B/.lake ]`. If `$B` exists as a non-empty directory without `.lake`, line 135 `mv -T $B.new $B` fails (`Directory not empty`). If `$S/fcmain` is a broken symlink, `[ -L $S/fcmain ]` is true so `bootstrap` skips building `$B` and `lts-fcsync` fails (`no workspace at ...`). If `$S/fcmain` is a legacy directory (`-d` and `! -L`), `bootstrap` creates `$B` and then `lts-fcsync:145` fails trying `mv -T "$FCM" "$S/fcmain.base"`.
  2. *Missing `umask 022` and `chmod -R u+w $B.new`*: Unlike `lts-fcsync:21` (`umask 022`) and `hf-space/bootstrap.sh:59` (`chmod -R u+w $B.new`), `bootstrap()` sets neither. Under a strict root umask (`077`), newly created dirs (`OMAStatements`, `OMAReductions`, `.lake`) become `0700 lts:lts`; if any copied file from `/mnt/oma/fc` lacks `u+w` (e.g., `0444`), line 131 `open("lakefile.toml", "w")` fails with `PermissionError`.
  3. *Missing `-c safe.directory='*'`*: Line 109 runs `git -C /mnt/oma/fc rev-parse HEAD` as root. If `/mnt/oma/fc` is owned by `lts` (e.g., interrupted `toolchain` before line 102), Git 2.35+ aborts with dubious ownership (compare `Dockerfile:130`).
  4. *Missing checks*: Does not check `[ -f /srv/lts/fc_rev ]`, `[ -x /srv/lts/bin/lts-fcsync ]`, or warn if `lts-fcsync` writes `/srv/lts/state/fc_mismatch`. Also `B=$S/fcmain.base` on line 107 overwrites the global bundle-dir variable `B` from line 14.
- **Concrete failure scenario**: Re-running `install.sh bootstrap` after a partial manual setup or under `umask 077` fails on `mv -T`, `git rev-parse`, or `PermissionError`, or silently succeeds with a `fc_mismatch` file that causes every subsequent `lts-check` to fault.
- **Suggested fix**: Use `local S=/srv/lts/state BASE=$S/fcmain.base`; check `[ -L $S/fcmain ] && [ -d $S/fcmain/.lake ]` (and handle legacy `-d $S/fcmain`), `rm -rf "$BASE"` before `mv -T "$BASE.new" "$BASE"`, add `umask 022` and `chmod -R u+w "$BASE.new"` inside the `sudo -u lts` block, pass `-c safe.directory='*'` to `git`, check `oma.git/HEAD`, and fail/warn loudly if `[ -f $S/fc_mismatch ]`.

#### M3. Startup health race (`lts-api` answers `/v1/health` before `leanfastd` is ready or while broken) and abrupt `SIGTERM` shutdown (`SIGKILL`s SQLite and in-flight checks)
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:89-90, 117-128, 166-168`
- **What is wrong**:
  1. `start.sh:117` backgrounds `leanfastd_loop` and immediately starts `lts-api` (line 168) without waiting for `/run/leanfast/leanfastd.sock` to respond. `/v1/health` reports `{"ok":true}` even while `leanfastd` is still starting, stuck in the 60 s error sleep (line 102), or crash-looping on a bad config.
  2. `start.sh:90`'s `TERM`/`INT` trap runs `kill "${PIDS[@]}" 2>/dev/null; kill 0 2>/dev/null; exit 0` without waiting. Exiting immediately causes PID 1 (`tini`) to exit, so the kernel immediately `SIGKILL`s `lts-api` (mid-SQLite WAL transaction), `leanfastd`, and any running `lts-check` (skipping its `EXIT` cleanup trap). Furthermore, `PIDS+=($!)` on lines 118, 122, 128, 145 captures the PID of `sed`, not the background subshells, and `bwrap --new-session` puts `leanfastd` in a new session/pgrp unreachable by `kill 0`.
- **Concrete failure scenario**: A client or `smoke.py` polls `/v1/health`, sees `ok: true`, submits a batch, and hits `leanfast: no server answered` (fault) because `leanfastd` wasn't listening yet; or a Space stop/restart `SIGKILL`s `lts-api` and `lts-check` mid-flight without graceful shutdown.
- **Suggested fix**: Wait up to ~30 s for `/run/leanfast/leanfastd.sock` (or `leanfastd ping`) before launching `lts-api`. In the `TERM` trap, signal `GW` and background loops and `wait` briefly (e.g. up to 5–10 s) before exiting.

#### M4. `lts-api` returns HTTP 404 on `GET /` (HF Spaces readiness/UI uncertainty) and `/run/leanfast` breaks if a runtime overmounts `/run` with `tmpfs`
- **Location**: `deploy-kit/hf-space/README.md:7`, `deploy-kit/hf-space/Dockerfile:144-145, 180`, `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:50` (interacting with `lts-api/src/main.rs:1730-1742`)
- **What is wrong**:
  1. `lts-api` defines `/v1/health` and `/healthz` but no `/` route, so `GET /` returns 404.
  2. `Dockerfile:144-145` creates `/run/leanfast` and `/run/lts-space` (uid 1000) in the image, and `start.sh:50` aborts if `/run/leanfast` is not owned by uid 1000. On any container runner that overmounts `/run` with a fresh root-owned `tmpfs` (e.g., `--read-only --tmpfs /run`), uid 1000 cannot recreate `/run/leanfast` and `start.sh:50` dies immediately.
- **Uncertainty**: I cannot verify offline whether Hugging Face's current Docker Space readiness probe accepts 404 on `GET /` or requires 2xx/3xx, nor whether any HF runtime variant overmounts `/run` with `tmpfs`.
- **Concrete failure scenario**: If HF's readiness probe requires `< 400` on `GET /`, the Space stays stuck in `Starting` until `startup_duration_timeout: 1h` kills it; if `/run` is overmounted with `tmpfs`, `start.sh:50` exits immediately with `FATAL: /run/leanfast must be owned by uid 1000`.
- **Suggested fix**: Verify both in the minimal HF probe Space suggested in C2. If `/` must return 200, add a lightweight `/` health route in `lts-api` (or a minimal front proxy on 7860).

#### M5. `Dockerfile` injects `LF_*` build arguments into `leanfast.json` via `sed` without validation
- **Location**: `deploy-kit/hf-space/Dockerfile:161-171`
- **What is wrong**: `LF_CONCURRENCY`, `LF_THREAD_BUDGET`, and `LF_MEMORY_{SOFT,HARD,ABORT,IDLE_RESTART}_GB` are interpolated directly into `sed -i -E` replacements on both `leanfast.json` files without checking numeric format, `sed` metacharacters (`&`, `/`, `\`), `idle <= soft < hard < abort` ordering (enforced by `leanfast`'s `install.sh`), or JSON validity.
- **Concrete failure scenario**: Setting `LF_MEMORY_SOFT_GB=110` in HF Space Variables while forgetting `LF_MEMORY_HARD_GB` (still `34`), or a typo like `110G`, passes `docker build` cleanly and then causes `leanfastd` to fail config parsing in an infinite crash loop at runtime while `/v1/health` continues returning `ok: true`.
- **Suggested fix**: Validate all 6 build args in that `RUN` step (positive integers / floats, `idle <= soft < hard < abort`) so bad sizing fails immediately at build time.

---

### Low

#### L1. `Dockerfile` uses BuildKit-only features without `# syntax=docker/dockerfile:1`
- **Location**: `deploy-kit/hf-space/Dockerfile:1, 67, 111, 174-176`
- **What is wrong**: `COPY --from=lfrelease` (named build context), `RUN --mount=type=bind`, and `COPY --chown --chmod` require BuildKit, but no `# syntax=docker/dockerfile:1` header is present.
- **Concrete failure scenario**: Building locally with a Docker client where BuildKit is disabled fails with syntax errors or tries to evaluate unused `leanfast-url`/`leanfast-local` stages.
- **Suggested fix**: Add `# syntax=docker/dockerfile:1` as line 1 of `Dockerfile`.

#### L2. `smoke.py`'s `broken-lean` case does not assert `failed_check == "compile"`
- **Location**: `deploy-kit/hf-space/smoke.py:54, 94`
- **What is wrong**: Case 2 sets expected `failed_check` to `None`. If `proofs/mo-450771.lean` is later proved on `open-math-agents` main (rejecting at `shortest`) or fails `lint`, `smoke.py` still reports `OK` without ever exercising `leanfastd` — especially with a non-shadow key where case 1 is skipped.
- **Concrete failure scenario**: `smoke.py` exits 0 with a non-shadow key even if `leanfastd` is completely down, once `proofs/mo-450771.lean` lands on main.
- **Suggested fix**: Set expected `failed_check` to `"compile"` for `broken-lean` (and assert `r.get("engine") == "leanfast"`).

#### L3. Stale operator hints and unchecked `grep -c` in `hetzner/install.sh` and `deploy-kit/README.md`
- **Location**: `deploy-kit/hetzner/install.sh:103, 133, 141`, `deploy-kit/README.md:9-12`
- **What is wrong**: `install.sh:103` (`toolchain`) still tells the operator `lts-fcsync makes the first snapshot` instead of `install.sh bootstrap`; `install.sh:141` (`bootstrap`) advises `systemctl start lts-prebuild` even though `finish` hasn't been run yet; `install.sh:133` prints a bare `2` without checking `[ "$n" = 2 ]`; `deploy-kit/README.md:9-12` still says *"a bootstrap step is still to be written"*.
- **Concrete failure scenario**: Operator following `toolchain`'s output skips `bootstrap`, runs `finish`, and hits `lts-fcsync`'s `no workspace at ...`.
- **Suggested fix**: Update the log messages in `install.sh:103,141`, check `[ "$(grep -c 'name = "OMA' lakefile.toml)" = 2 ]`, and update `deploy-kit/README.md`.

#### L4. Minor `bootstrap.sh` edge cases (`umask`, partial `$B`, top-level-only `ls-tree` check)
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/bootstrap.sh:30, 46, 70`
- **What is wrong**: `bootstrap.sh` does not set `umask 022` explicitly; line 30 (`ls-tree refs/heads/main -- tools ...`) only checks the root tree object, not subtrees; lines 46 & 70 share the `mv -T $B.new $B` failure if `$B` exists without `.lake`.
- **Concrete failure scenario**: Low likelihood in a fresh container (since `start.sh` sets `umask 022` and `$B` starts absent), but can fail during manual re-runs or partial builds.
- **Suggested fix**: Add `umask 022`, remove any partial `$B` before `mv -T`, and check a nested path (e.g. `tools/check.sh`) on line 30.

#### L5. `nosandbox/bwrap` shares `/tmp` and drops `--die-with-parent`; HF edge reverse proxy sits outside container no-retention controls
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/nosandbox/bwrap:9-10`, `deploy-kit/hf-space/README.md:131-173`
- **What is wrong**: In no-sandbox mode, `nosandbox/bwrap` drops `--tmpfs /tmp` (so any temporary files written by `lint.py`, `prooflen.py`, or `lake` remain in `/tmp`) and drops `--die-with-parent` (orphaned children if `lts-check` dies without `lts-kill`). Independently, on HF Spaces, Hugging Face's edge proxy terminates TLS in front of port 7860 instead of the VM's header/body-stripping `Caddyfile`, so edge request logging is controlled by HF rather than the Space.
- **Concrete failure scenario**: A crashed `lint.py`/`lake` leaves temp files in `/tmp` in no-sandbox mode; or stakeholders assume HF's edge proxy gives the same zero-header-logging guarantee as `Caddyfile`.
- **Suggested fix**: Document the HF edge proxy trust boundary in `README.md`; optionally give `nosandbox/bwrap` a per-call `mktemp -d` `TMPDIR` cleaned on exit.

---

## Items Verified OK / Explicitly Unverified
- **Verified OK**:
  - `bash -n` passed on all 7 shell scripts (`hetzner/install.sh`, `hf-space` `start.sh`, `bootstrap.sh`, `as-lts`, `nosandbox/bwrap`, `shims/systemctl`, `shims/systemd-run`), and `python3 -m py_compile` passed on `hf-space/smoke.py`.
  - All 10 sha256 entries in `hf-space/rootfs/opt/lts-space/upstream.sha256` match `hetzner/files/srv/lts/bin/*` and `usr/local/sbin/lts-prebuild-feed`, and `LEANFAST_TGZ_SHA256` in `Dockerfile:66` matches `hetzner/releases/0.2.0-rc9w-lake-noret.tgz`.
  - `hf-space/rootfs/{etc,srv,home}` matches `hetzner/files/{etc,srv,home}` identically (except the build-created `toolchain` symlink).
  - `leanfastd` binary's `--require-read-only-config` uses `config_writable_by_me` (not `st_uid == 0`), so it works inside `bwrap --unshare-all` where uid 0 maps to `65534`.
  - `start.sh:15-36` cleanly strips `LTS_KEYS_JSON` via `exec env -u LTS_KEYS_JSON /usr/bin/tini -g -- "$0" --serve` so PID 1's `/proc/1/environ` does not retain the secret.
  - `install.sh` `bootstrap` layout (`fcmain.base`, `.lake/build` copy, `.lake/packages` symlink to `/mnt/oma/fc/.lake/packages`, `OMAStatements`/`OMAReductions` dirs, `snap/` dir) matches `lts-fcsync:147,181-189`, `lts-snap`, and `lean_path_fcmain`.
- **Not verifiable offline (stated plainly)**:
  - Upstream `open-math-agents/tools/check.sh` and `formal-conjectures@9097e2f/lakefile.toml` are not in this repo, so the appended `[[lean_lib]]` TOML entries (`globs = ["OMAStatements.+"]`, `leanOptions = { autoImplicit = true, relaxedAutoImplicit = true }`) were verified for Lake 4.33.1 TOML syntax and `lts-fcsync`/`lts-snap` compatibility, not diffed verbatim against `tools/check.sh`.
  - Upstream `julianibarz/leanfast-public@733ae43`'s `linux/make-release.sh` is not in this repo, so `Dockerfile:41`'s build dependencies (`build-essential binutils`) could not be audited against it.
  - Live Hugging Face Spaces kernel/seccomp/proxy behavior (`unshare(CLONE_FS)`, `bwrap`, `GET /` 404 handling, `/run` mounts, builder disk/timeout) must be probed directly on HF.
