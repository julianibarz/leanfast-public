# Independent Code Review — Round 2: `deploy-kit` Fixes (`605c851..a471c0d`)

## Verdict
**Request changes (do not deploy `a471c0d` as-is).**
1. The round-1 fixes cleanly closed `/srv/lts/api` isolation (`sandbox/bwrap`), no-retention (`store/commands`, swap guard, removal of unsandboxed mode), Dockerfile layer copy-up, and aged-image sync bounds, and all 4 portable test suites pass.
2. However, **2 Critical** and **1 High** issues block deployment: a new `jq` parse error on JSONC `leanfast.json` unconditionally crashes `hf-space` on startup (**N1**), `leanfastd`'s sandbox still re-exposes `/srv/lts/state/work/c` with concurrent proofs and plaintext `OMA_AUDIT_*` nonces (**R1 C1**), and switching Hetzner `oma.git` to `--filter=tree:0` breaks `lts-prebuild all` (**N2** / **R1 H1**).

---

## Round-1 Critical & High Findings Status

| R1 ID | Summary | Status | Evidence (`file:line`) & Notes |
|---|---|---|---|
| **C1** | `leanfastd` sandbox exposes `/srv/lts/state/work` (concurrent submissions + plaintext `OMA_AUDIT_*` nonces) | **PARTLY** *(still Critical)* | `hf-space/rootfs/opt/lts-space/start.sh:176,181` masks `work/` with `--tmpfs /srv/lts/state/work` (hiding `j_<id>/`), **but** immediately re-binds `--ro-bind /srv/lts/state/work/c /srv/lts/state/work/c`. Because `lts-check:750-752,790` writes the full audited file (submission + plaintext `OMA_AUDIT_<32-hex-hmac>`) into `work/c/<sha256>/<B>`, both C1 exploits still succeed. See `work/c` judgment below. |
| **C2** | `unshare(CLONE_FS)` and `bwrap` user namespaces likely blocked by HF Spaces seccomp/AppArmor | **PARTLY** *(downgraded: external runtime prerequisite)* | `start.sh:127-134`, `guards.sh:22-25`, `README.md:59-67`, and removal of `nosandbox/bwrap` + `LTS_ALLOW_NO_SANDBOX` (`tests/guards-test.sh:20-22`). Kit now fails closed with no unsafe fallback; live HF runtime support remains unverifiable offline. See **(b)** below. |
| **H1** | `hetzner/install.sh` `bootstrap` runs `lts-fcsync` (`git archive`) on blob-less `oma.git` without prefetch | **PARTLY** *(introduces High N2)* | `hetzner/install.sh:46-59,147,178` adds `[ -f "$LTS_ROOT/oma.git/HEAD" ]` and `oma_prefetch()` (verified by `hetzner/tests/bootstrap-prefetch-test.sh`). However, `oma_clone()` (`install.sh:32-39,128`) switched Hetzner `oma.git` to `--filter=tree:0`, breaking `lts-prebuild all` (`lts-prebuild.service:9`, `lts-prebuild:46`, `install.sh:182`). See **N2**. |
| **H2** | `lts-check`'s `bwrap` sandboxes can read `/srv/lts/api/keys.json` and `lts.db` | **RESOLVED** | `hf-space/rootfs/opt/lts-space/sandbox/bwrap:7-16` is placed first on `RUNPATH` (`start.sh:138-139,195,203,217`, `as-lts:4`, `Dockerfile:179`), injecting `--tmpfs /srv/lts/api` immediately after `--ro-bind / /` on every `bwrap` call (`prooflen.py`, `lint.py`, `lake_in`, stock `lean`, `lts-prebuild`, `leanfastd`) and failing closed (exit 125) if `--ro-bind / /` is absent. Verified by `tests/sandbox-wrapper-test.sh`. |
| **H3** | No-retention regressions: `store/commands` renameable, `store/crash` renameable in no-sandbox mode, swap unchecked | **RESOLVED** | Unsandboxed mode deleted (`1e4bba6`); `store/commands` is checked root-owned at boot (`start.sh:121`), verified root-owned & empty before every `leanfastd` start (`start.sh:169-172`), and `--ro-bind` mounted read-only (`start.sh:179`, tested for `EBUSY`/`EROFS` in `sandbox-wrapper-test.sh:23-26`). `guards.sh:7-18` + `start.sh:135-136` fail closed unless no swap device exists or cgroup v2 `memory.swap.max=0` (`tests/guards-test.sh:9-15`). |
| **H4** | Warm-up/prebuild: 256 GB `SIGSTOP` stall, cgroup blindness, `warm-up`/`feed` collision, dropped chunks & `.setup.json` sweep, small-disk exhaustion | **PARTLY** *(introduces Critical N1 + Medium N3)* | Cgroup `LTS_MEMINFO` (`start.sh:24-38,156`), shared `prebuild.lock` + feed priority (`shims/systemd-run:20-37`), logged exit recovery (`shims/systemd-run:41-49`), retries (`start.sh:60-78`), 120 GiB disk gate (`start.sh:43-46`), and README 200 GB requirement (`README.md:28,95`) are in place. **However**, `prebuild_init` (`start.sh:18-19`) crashes unconditionally on JSONC `leanfast.json` (**N1**), and warm-up leaves a stale-snapshot sweep bug and misses `rc=97` retry (**N3**). |
| **H5** | `Dockerfile` 2.5 GB `/mnt/oma/elan` copy-up + aged-image cold-start `git archive` hang | **RESOLVED** | `Dockerfile:99` fixes `/mnt/oma/elan` ownership in its own layer and `Dockerfile:107-108` limits layer 2 to `/mnt/oma/fc` + non-recursive `/mnt/oma`. `bootstrap.sh:39-50,81-82` fetches main, batch-prefetches blobs (bounded 1200 s), and bounds `lts-fcsync` to `LTS_BOOT_SYNC_TIMEOUT_S:-900` with fallback to the baked-in snapshot. |

---

## New Findings (Introduced in `587c465..a471c0d`)

### Critical

#### N1. `prebuild_init()` runs `jq` on JSONC `leanfast.json` (`//` comments), unconditionally crashing `hf-space` on startup
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:16-20, 155`, `deploy-kit/hf-space/rootfs/etc/leanfast/0.2.0-rc9w-lake-noret/leanfast.json:1-45`, `deploy-kit/hf-space/tests/warmup-test.sh:72`
- **What is wrong**: `leanfast.json` is JSONC with `//` comment lines starting at line 1 (not stripped by `Dockerfile:138,170-174`). Standard `jq` rejects `//` comments: running `start.sh:18-19`'s exact `jq` command against `rootfs/etc/leanfast/0.2.0-rc9w-lake-noret/leanfast.json` fails with exit code 5 (`jq: parse error: Invalid numeric literal at line 1, column 3`). Because `start.sh:155` runs `prebuild_init || die "cannot initialize prebuild memory limits"` unconditionally before starting `leanfastd` or `lts-api`, **the container fails to start on every boot**, even when `LTS_PREBUILD_ALL=0` or `LTS_LF_PAUSE_GB`/`LTS_LF_RESUME_GB` are explicitly set. `tests/warmup-test.sh:72` missed this because it synthesized comment-free JSON (`{"memory_soft_gb":110}`).
- **Suggested fix**: Strip `//` comment lines before piping to `jq` (e.g., `sed -E 's|^[[:space:]]*//.*||' "$cfg" | jq -er ...`), and add a test case in `tests/warmup-test.sh` that runs `prebuild_init` against the real `rootfs/etc/leanfast/0.2.0-rc9w-lake-noret/leanfast.json`.

---

### High

#### N2. `hetzner/install.sh` `oma_clone()` switched Hetzner `oma.git` to `--filter=tree:0`, breaking `lts-prebuild all` (`lts-prebuild.service`)
- **Location**: `deploy-kit/hetzner/install.sh:32-39, 128, 182, 200` (interacting with `deploy-kit/hetzner/files/etc/systemd/system/lts-prebuild.service:9` and `deploy-kit/hetzner/files/srv/lts/bin/lts-prebuild:46`)
- **What is wrong**: Commit `7e602df` copied `hf-space`'s `--filter=tree:0` + depth-1 tip pack clone into `hetzner/install.sh:32-39`. As `hf-space/rootfs/opt/lts-space/bootstrap.sh:16-18` and `hf-space/README.md:133-136` explicitly note, a `--filter=tree:0` clone has no pre-clone commit trees, which is why `hf-space` replaced `lts-prebuild all` with `prebuild_warmup`. On Hetzner, however, `lts-prebuild.service:9` still runs `/srv/lts/bin/lts-prebuild all 2000`, and `install.sh:182` explicitly instructs operators after `bootstrap` to run `systemctl start lts-prebuild`. `lts-prebuild:46` runs `git log --format= --name-only --diff-filter=A refs/heads/main -- statements` (and `reductions`), forcing Git to lazily fetch missing tree objects for ~346,000 historical commits over HTTPS until it stalls or GitHub rate-limits it.
- **Suggested fix**: On Hetzner, either keep a tree-bearing clone/bundle for `oma.git` when `lts-prebuild all` is used, or replace/adapt `lts-prebuild.service`'s warm-up path on fresh `toolchain`+`bootstrap` boxes so it does not run `git log --diff-filter=A` over pre-clone history (e.g., chunked `lts-prebuild queued` from `$FCM/{OMAStatements,OMAReductions}` like `hf-space`).

---

### Medium

#### N3. `prebuild_warmup` sweeps `.setup.json` only in the initial boot snapshot `$F` and omits transient memory-kill `rc=97` from retries
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:48, 65-78` (interacting with `deploy-kit/hetzner/files/srv/lts/bin/lts-prebuild:84, 143, 160`)
- **What is wrong**:
  1. `start.sh:48` resolves `F=$(cd "$state/fcmain" && pwd -P)` once at startup, while the warm-up loop runs for many hours and `lts-fcsync` flips `$state/fcmain` to new snapshots (and deletes old snapshots). Because `lts-prebuild queued` (`lts-prebuild:143`) always pins the *current* `$state/fcmain`, lines `65-70` sweep a stale/deleted snapshot `$F` once main advances, leaving ~5 MB `*.setup.json` files in the active snapshot until `lts-prebuild-feed` sweeps (which itself blocks while waiting on `prebuild.lock` when jobs are queued).
  2. `lts-prebuild:84` returns `97` when a unit is killed under transient low memory (`< 6 GB`), which production `lts-prebuild all` retries (`lts-prebuild:160`). `start.sh:73` only retries `98|96|99|124`, so exit `97` permanently skips the rest of the 200-module chunk.
- **Suggested fix**: Resolve the current snapshot path (`readlink -f "$state/fcmain"`) inside the loop before sweeping `.setup.json`, and include `97` in `start.sh:73`.

#### N4. `swap_guard()` and `prebuild_meminfo()` read root `/sys/fs/cgroup` without checking `/proc/self/cgroup`; `prebuild.feed-waiting` can orphan on `SIGKILL`
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/guards.sh:8, 12-17`, `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:27-31`, `deploy-kit/hf-space/rootfs/opt/lts-space/shims/systemd-run:20-37`
- **What is wrong**:
  1. On container runtimes that use `cgroupns=host` (where `/proc/self/cgroup` is `0::/<subpath>` rather than `0::/`), `/sys/fs/cgroup` is the host root cgroup and lacks `memory.swap.max` and `memory.max`. `swap_guard` then refuses to start even if the container's own cgroup sets `memory.swap.max=0` (fail-closed, false refusal), while `prebuild_meminfo` silently falls back to host `/proc/meminfo` (losing cgroup memory awareness on a multi-tenant host).
  2. In `shims/systemd-run:30-36`, if the feed's `systemd-run` process is `SIGKILL`ed (e.g., OOM-killed) while waiting for `prebuild.lock`, its `EXIT` trap does not remove `$RUN/prebuild.feed-waiting`. Since `lts-prebuild-feed:31` exits before calling `systemd-run` whenever `lts.db` has no queued jobs, `warm-up` (`systemd-run:23`) would spin indefinitely until another job is queued.
- **Suggested fix**: Resolve the cgroup v2 directory from `awk -F: '$1=="0"{print $3}' /proc/self/cgroup` under `/sys/fs/cgroup`; write `$$` into `prebuild.feed-waiting` and let `warm-up` ignore/remove it if `kill -0` fails.

---

### Low

#### N5. Unconditional 90k-file sparse checkout on every `hf-space` cold start, `sandbox/bwrap` `--` boundary, and stale `README.md` notes
- **Location**: `deploy-kit/hf-space/rootfs/opt/lts-space/bootstrap.sh:42-50`, `deploy-kit/hf-space/rootfs/opt/lts-space/sandbox/bwrap:9-14`, `deploy-kit/hf-space/README.md:75, 146, 161`
- **What is wrong**:
  1. `bootstrap.sh:42` (`if :; then`) checks out and deletes ~90,000 files into `$S/.omaprefetch` on every container start, even when `refs/heads/main` already matches the baked-in snapshot's trees.
  2. `sandbox/bwrap:9-14` does not stop scanning at `--` (harmless for current fixed callers, but stopping at `--` avoids rewriting command arguments).
  3. `README.md:75` still states `403ed63a…850fa8` is *not* in `parity_checksh` (added in `587c465`), and `README.md:146,161` omit `store/commands` alongside `store/crash`.

---

## Judgments on Deliberately Unchanged Items & `work/c`

### (a) `lts.db` storing checker results (`result.log`) for 7 days
- **Judgment**: **Not a critical/high finding for this kit — inherited production behaviour belonging to a separate product/API decision.**
- **Rationale**: The kit deploys the pinned upstream `lts-api` binary (`upstream.sha256`, unchanged from the production VM since Dec 5) and `lts-check` (which caps `log` via `loghead` at 19 KiB, `lts-check:832-835`, while `leanfastd` runs with `no_retention: true`, `result_cache: false`). The site's asynchronous API reads stored verdicts and compiler diagnostics from `lts-api` after job completion, so altering `lts.db` retention or redacting `result.log` is a gateway/API contract change outside the deploy kit's scope. On HF Spaces, ephemeral storage already bounds `lts.db` to container lifetime (shorter than the VM's persistent disk). `RUNBOOK.md:215` already documents that `lts.db` retains error texts that may quote submitted lines.

### (b) Whether Hugging Face's runtime permits `unshare(CLONE_FS)` and unprivileged user namespaces (`bwrap`)
- **Judgment**: **Not a critical/high code defect in this kit — an unverifiable external runtime question belonging to a live HF probe decision.**
- **Rationale**: In round 1, this was Critical because an unsandboxed fallback (`LTS_ALLOW_NO_SANDBOX=1`) existed alongside the unverified runtime dependency. Commit `1e4bba6` removed the unsandboxed fallback completely and made `unshare(CLONE_FS)` (`start.sh:127-128`) and `bwrap --unshare-all` (`start.sh:132-133`, `guards.sh:22-25`) strictly fail-closed, documented in `README.md:59-67`. No further offline code change in this kit can answer what HF Spaces' seccomp/AppArmor policy permits; the right next step is a small live probe Space on HF checking `unshare(CLONE_FS)`, `bwrap --unshare-all`, `/proc/swaps` + `memory.swap.max`, and `GET /` 404 readiness before investing in a full Space build.

### `work/c` readable by `leanfastd` in `hf-space`
- **Judgment**: **YES — this IS a remaining Critical (at minimum High) security finding FOR THIS KIT, NOT production parity.**
- **Rationale**: The rationale in `d17155c` (`start.sh:174-175`) — that user `lf` on the production VM reads `work/c` and needs it to check — is contradicted by the production kit and binary:
  1. **Production blocks `lf` from reading `work/c`**: `hetzner/install.sh:93` and `lts-state-migrate:48` set `/srv/lts/state/work` to `0700 lts:lts`; `lts-check:36` sets `umask 077` before creating `work/c`, `work/c/<sha256>`, and `work/c/<sha256>/<B>`; and `leanfastd.service:6-7` runs `leanfastd` as `User=lf, Group=lf`. `hetzner/install.sh:79` adds `lts` to group `lf`, **not** `lf` to group `lts` (`ReadOnlyPaths=/srv/lts/work` in `leanfastd.service:21` only makes the mount read-only; it does not bypass POSIX `0700 lts:lts`). Thus user `lf` gets `EACCES` on `/srv/lts/state/work` on the production VM.
  2. **`leanfastd` does not need filesystem access to `work/c`**: the `bin/leanfast` client (running as `lts` in `lts-check:809`) reads the file itself (`"cannot read the file: "`, `content_bytes` in `0.2.0-rc9w-lake-noret/bin/leanfast`) and sends the source bytes over `/run/leanfast/leanfastd.sock` (`lf_core::proto::Request` encodes `bytes`).
  3. **Both R1 C1 exploits remain live**: `lts-check:750-752,790` copies the **audited** file — submission text **plus the plaintext `OMA_AUDIT_<32-hex-hmac>` nonce** — into `/srv/lts/state/work/c/<sha256>/<B>`. Because `hf-space` runs `leanfastd` as uid 1000 (`lts`) and re-binds `--ro-bind /srv/lts/state/work/c /srv/lts/state/work/c` (`start.sh:181`), untrusted compile-time Lean code can list `/srv/lts/state/work/c/*`, exfiltrate concurrent users' proofs, and read its own audited file to recover its secret `OMA_AUDIT_*` marker — defeating `--ro-bind /dev/null "$KEY"` and breaking `lts-check:924-926`'s secrecy assumption.
  4. **Fix**: Remove `mkdir -p /srv/lts/state/work/c` (`start.sh:176`) and remove `--ro-bind /srv/lts/state/work/c /srv/lts/state/work/c` (`start.sh:181`), keeping only `--tmpfs /srv/lts/state/work`.

---

## Verification Performed
- Ran all 4 non-`--real` regression suites cleanly (`exit 0`): `hf-space/tests/guards-test.sh`, `hf-space/tests/sandbox-wrapper-test.sh`, `hf-space/tests/warmup-test.sh`, `hetzner/tests/bootstrap-prefetch-test.sh`.
- Ran `bash -n` across all 12 shell scripts in `deploy-kit/hetzner` and `deploy-kit/hf-space` (all OK).
- Verified `jq -er '.memory_soft_gb | select(type == "number" and . > 4) | floor' deploy-kit/hf-space/rootfs/etc/leanfast/0.2.0-rc9w-lake-noret/leanfast.json` fails with exit 5 (`Invalid numeric literal at line 1, column 3`), confirming **N1**.
- Verified `hf-space/rootfs/{etc,srv}` matches `hetzner/files/{etc,srv}` identically and inspected `0.2.0-rc9w-lake-noret/{bin/leanfast,libexec/leanfastd}` protocol symbols to confirm client-side file read (`content_bytes`).
