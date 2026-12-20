# Independent Code Review — Round 3: `deploy-kit` (`3c688f1`)

## Verdict
**Approve (0 remaining Critical, 0 remaining High kit defects).**
All three blocking Critical/High kit defects from Round 2 (**R1 C1 / `work/c`**, **R2 N1**, **R2 N2**) are cleanly resolved in `3c688f1`, the `cgroupns=host` half of **R2 N4** is also fixed with no regressions, and all 4 portable regression suites plus `bash -n` syntax checks pass. Only minor non-blocking Medium/Low hygiene items remain, alongside the two inherited/external decisions below.

---

## Round-2 Critical & High Findings Status

| ID | Severity | Summary | Status | Evidence (`file:line`) & Notes |
|---|---|---|---|---|
| **R1 C1** (`work/c`) | Critical | `leanfastd` sandbox exposed `/srv/lts/state/work/c` (concurrent submissions + plaintext `OMA_AUDIT_*` nonces) | **RESOLVED** | `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:176-183` removes `mkdir -p /srv/lts/state/work/c` and `--ro-bind /srv/lts/state/work/c /srv/lts/state/work/c`, leaving `--tmpfs /srv/lts/state/work` to mask the entire work tree (both `j_<id>/` and `c/<sha256>/`, as well as `/srv/lts/work -> state/work`). Safe with `lts-check:625,790-792,808-809`: the `leanfast` client runs outside the sandbox as `lts` with `cwd=$FCM` (still visible read-only via `--ro-bind / /`), reads `$RUNF`, and sends the bytes over `/run/leanfast/leanfastd.sock` — matching the Hetzner VM where user `lf` already gets `EACCES` on `0700 lts:lts` `/srv/lts/state/work` (`deploy-kit/hetzner/install.sh:91`). Covered by `deploy-kit/hf-space/tests/sandbox-wrapper-test.sh:27-30`. |
| **R2 N1** (R1 H4) | Critical | `prebuild_init()` ran `jq` on `//`-commented JSONC `leanfast.json`, crashing `hf-space` on every startup | **RESOLVED** | `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:16-22` parses `"memory_soft_gb"` with `sed -nE 's/^[[:space:]]*"memory_soft_gb":[[:space:]]*([0-9]+)(\.[0-9]+)?,?[[:space:]]*$/\1/p' ... \| head -1` and validates `[[ $soft =~ ^[0-9]+$ ]] && (( soft > 4 ))`. Works on the shipped `deploy-kit/hf-space/rootfs/etc/leanfast/0.2.0-rc9w-lake-noret/leanfast.json:37` (`28` → `28/24`) as well as integer/decimal `LF_MEMORY_SOFT_GB` rewrites from `deploy-kit/hf-space/Dockerfile:170-173`. Verified directly against the shipped file in `deploy-kit/hf-space/tests/warmup-test.sh:72-77`. |
| **R2 N2** (R1 H1) | High | `hetzner/install.sh` `oma_clone()` used `--filter=tree:0`, breaking `lts-prebuild all` (`git log --name-only`) | **RESOLVED** | `deploy-kit/hetzner/install.sh:31-37` restores `--bare --filter=blob:none` (timeout `LTS_OMA_CLONE_TIMEOUT_S:-7200`), keeping all historical commit trees required by `lts-prebuild:46` / `lts-prebuild.service:9` while preserving `oma_prefetch()` (`deploy-kit/hetzner/install.sh:44-57,176`) so `lts-fcsync` receives blobs in one batch. Verified by `deploy-kit/hetzner/tests/bootstrap-prefetch-test.sh:63-70,101-135` (asserting historical trees are present, source blobs are absent post-clone, and selected blobs are batch-prefetched before `lts-fcsync`). |

---

## Regression Check on `3c688f1`
- **`own_cgroup()` (`deploy-kit/hf-space/rootfs/opt/lts-space/guards.sh:5-8,14`, `start.sh:29`, `tests/guards-test.sh:19-22`)**: Correctly resolves the container's own cgroup v2 directory from `/proc/self/cgroup` for both `cgroupns=private` (`0::/`) and `cgroupns=host` (`0::/<subpath>`), closing the cgroup-resolution half of **R2 N4**. `start.sh:133` sources `guards.sh` before `prebuild_init` (`start.sh:157`), and `start.sh:29` falls back cleanly (`own_cgroup 2>/dev/null || echo /sys/fs/cgroup`) when `start.sh` is sourced standalone in tests. Fail-closed behavior on missing or cgroup-v1 files is preserved.
- **`sed ... | head -1` under `set -uo pipefail` (`start.sh:10,19-20`)**: Safe — `start.sh` does not enable `set -e`, `leanfast.json` has a single `"memory_soft_gb"` line (no `SIGPIPE`), and line 21 explicitly validates `$soft` before exporting thresholds.
- **No new Critical or High regressions found.**

---

## Remaining Non-Blocking Items (Medium / Low, Carried from R2)
- **R2 N3 (Medium)**: `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:50,67-75` — `prebuild_warmup` still resolves `F` once before the multi-hour loop (missing `.setup.json` sweeps in newer snapshots after `fcmain` flips) and omits transient low-memory `rc=97` from the retry list.
- **R2 N4 part 2 (Medium)**: `deploy-kit/hf-space/rootfs/opt/lts-space/shims/systemd-run:30-36` — `prebuild.feed-waiting` can orphan if the waiting feed shim is `SIGKILL`ed.
- **R2 N5 (Low)**: `bootstrap.sh:42` unconditional sparse checkout on cold start, `sandbox/bwrap:9-14` `--` boundary, and minor stale notes in `deploy-kit/hf-space/README.md:75,146,161`.

---

## Decisions, Not Kit Defects (Unchanged from R2)
- **`lts.db` retaining checker results (`result.log`) for 7 days**: Inherited production gateway/API contract (`lts-api`, `lts-check:832-835`, `RUNBOOK.md:215`; likewise `leanfastd-run.sh` logging to `/var/lib/leanfast/state/log/leanfastd.log`). Changing result retention or redacting compiler output is a separate product/API policy decision outside this kit.
- **Hugging Face Spaces runtime capability (`unshare(CLONE_FS)` and `bwrap` user namespaces)**: Unverifiable external runtime prerequisite. The kit fails closed on both probes (`start.sh:129-138`, `guards.sh:28-31`) with no unsandboxed fallback; validate with a minimal live HF probe Space before deploying the full image.

---

## Verification Performed
- Ran all 4 portable test suites (`exit 0`): `deploy-kit/hf-space/tests/guards-test.sh` (14 checks), `deploy-kit/hf-space/tests/sandbox-wrapper-test.sh` (4 checks), `deploy-kit/hf-space/tests/warmup-test.sh` (31 checks, including the real shipped `leanfast.json`), and `deploy-kit/hetzner/tests/bootstrap-prefetch-test.sh`.
- Ran `bash -n` on all 12 shell scripts under `deploy-kit/hetzner` and `deploy-kit/hf-space` (all OK).
- Inspected the full code diff of `3c688f1` against `start.sh`, `guards.sh`, `install.sh`, `lts-check`, `Dockerfile`, and `leanfast.json`.
