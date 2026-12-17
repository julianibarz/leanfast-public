---
title: lefttosolve.com Lean checker
emoji: ✅
colorFrom: indigo
colorTo: green
sdk: docker
app_port: 7860
startup_duration_timeout: 1h
pinned: false
---

# lefttosolve.com Lean checking server (Docker Space)

The checking server of lefttosolve.com in one container: **leanfast** (the Lean 4.33.1 checking server,
release `0.2.0-rc9w-lake-noret`), the **lts-api** gateway (HMAC-signed HTTP API) and the **lts-check** pipeline
(shortest-proof rule, main's lint, module builds, leanfast, statement guard, axiom audit). It checks against
formal-conjectures `9097e2f` + Mathlib and `lefttosolve2/open-math-agents` main, synced every 2 minutes.

It is the production VM of `deploy-kit/hetzner` (install.sh `base` + `toolchain` + `bootstrap` + `finish`) with
systemd replaced by `start.sh`. The scripts and the gateway binary are byte for byte those of
`julianibarz/leanfast-public@733ae43` (sha256-checked at build). The server configuration is production's.

## Deploy

1. Create a Space: SDK **Docker**, blank template. Push the files of this folder to it: `Dockerfile`, `README.md`,
   `smoke.py`, `.dockerignore`, `rootfs/`.
2. **Hardware**: *1x RTX PRO 6000* (23 vCPU, 256 GB RAM, 475 GB disk), or any CPU tier with at least 16 vCPU and
   64 GB RAM and at least 200 GB disk. The GPU is not used.
3. **Sleep time**: *Never* (Settings → Sleep time). A sleeping Space loses its queue and starts cold.
4. **Secret** `LTS_KEYS_JSON` (Settings → Variables and secrets → New secret): the API keys as one JSON object,
   `{"<key id>": "<hex secret>", ...}`. The production `keys.json` works as it is. Without this secret the Space
   runs, but no client can call it. To make a new key: `python3 -c 'import secrets; print(secrets.token_hex(32))'`.
5. Optional: the sizing variables below. For the 256 GB tier, use the values given under *Variables*.
6. The first build takes about 30 to 60 minutes. It installs the Lean toolchain and formal-conjectures, downloads
   the Mathlib cache (about 5 GB), compiles the leanfast release from source, clones open-math-agents and makes the
   first workspace snapshot. A rebuild after a change to `rootfs/opt/lts-space/start.sh` reuses the cached layers.
7. Read the first lines of the container log. The two runtime requirements are checked there (see *Runtime
   requirements*).

### Verify

```
curl https://<owner>-<space>.hf.space/v1/health
# {"ok":true,"queued":0,"running":0,"version":"0.1.1","workers":8}
```

The end-to-end check sends three files: a shadow check that should be accepted, a broken proof that Lean should
reject, and a proof already on main that the shortest-proof rule should reject. It needs a key file
`{"key_id": "lts-shadow-2", "secret": "<hex>"}`. The key must be in `LTS_KEYS_JSON` and listed in
`LTS_SHADOW_KEYS`; with any other key, the accepted case is skipped.

```
LTS_BASE=https://<owner>-<space>.hf.space LTS_KEYFILE=key.json python3 -I smoke.py
```

To switch the site over, point its checker URL at `https://<owner>-<space>.hf.space`. The routes are the same:
`/v1/batches`, `/v1/check`, `/v1/events`, and so on.

## Runtime requirements (read the log)

* **`unshare(CLONE_FS)`**: leanfast gives each check thread its request's working directory with it. If the
  runtime's seccomp profile refuses it, the log says `FATAL: this runtime refuses unshare(CLONE_FS)` and the
  container stops, because every check would be a fault. Plain Docker's default profile refuses it
  (`--security-opt seccomp=unconfined` allows it). It is not yet known whether Hugging Face's runtime allows it.
* **User namespaces for bubblewrap** (the sandbox): `sandbox: bubblewrap works` in the log. If the log says
  `bubblewrap cannot make namespaces here`, the container stops. There is no unsandboxed mode. With plain Docker the sandbox needs `--security-opt seccomp=unconfined --security-opt
  systempaths=unconfined --security-opt apparmor=unconfined`; no `--privileged` is needed.
* **No swap**: `swap: ok` in the log. The container stops if a swap device is active and its cgroup may swap
  (`memory.swap.max` is not 0): swapped pages could keep submitted text. Production ran `swapoff -a`.

## Parity gate

lts-check vouches for an accept only when main's `tools/check.sh` is one of the versions it was reviewed against.
Those versions are the sha256 lines of `/srv/lts/parity_checksh`, which comes from `rootfs/srv/lts/parity_checksh`.
On 2026-12-17, main's `check.sh` (sha256 `403ed63a…850fa8`) was **not** in that list. While that is so, every
check that would be accepted becomes a fault with the reason `parity: main's tools/check.sh changed ...`, as it
would on the VM. Rejections are not affected. Once the new `check.sh` has been reviewed, add its sha256 to
`rootfs/srv/lts/parity_checksh` and push. The file is root's in the image, so the Space must be rebuilt.

## Variables

Runtime (Space variables). The defaults are production's drop-ins.

| variable | default | meaning |
|---|---|---|
| `LTS_WORKERS` | 8 | checks at once (queue.conf) |
| `LTS_TRY_TIMEOUT_S` | 1800 | default per-try cap (queue.conf) |
| `LTS_MAX_QUEUED_ALL` | 120 | queued jobs over all keys before a 429 (queue.conf) |
| `LTS_TIMEOUT_S` | 3600 | hard cap per job |
| `LTS_MAX_QUEUED` | 20000 | open jobs per key |
| `LTS_READ_GRANTS` | `lts-1:lts-sitelane-1` | grants.conf |
| `LTS_KEY_LIMITS` | `lts-sitelane-1:40:150,lts-batchcheck-1:60:150` | rented.conf |
| `LTS_SHADOW_KEYS` | `lts-shadow-2` | shadow.conf |
| `LTS_KEY_MAX_TRY_S` | `lts-sitelane-1:1800` | trycap.conf |
| `LTS_PREBUILD_ALL` | 1 if at least 120 GB free | warm-up: builds every module of the merged libraries in the background; skipped if `df` reports less than 120 GB free on `/srv/lts/state` (also when explicitly set to 1). With 0, checks build modules on demand. Requires at least 200 GB disk in total. |
| `LTS_PREBUILD_CHUNK`, `LTS_PREBUILD_DELAY_S`, `LTS_PREBUILD_THREADS` | 200, 300, 8 | warm-up chunk size, delay after start (seconds), and Lean threads. Runs at nice 19, yields to checks and gives the queued feed priority between chunks. Takes many hours of CPU. |
| `LTS_PREBUILD_RETRY_S` | 30 | delay before retrying the same chunk after exit 98 (preempted), 96 (snapshot moved), 99 (lock wait), or 124 (timeout); at most 5 tries. Other failures and exhausted retries are logged before moving on. |
| `LTS_LF_PAUSE_GB`, `LTS_LF_RESUME_GB` | soft limit, soft limit minus 4 | prebuild pauses/resumes at these leanfastd RSS thresholds, for warm-up and the queued feed. Read at start from `memory_soft_gb` in `/etc/leanfast/0.2.0-rc9w-lake-noret/leanfast.json`; either variable can override its default. |
| `LTS_PORT` | 7860 | listen port (must match `app_port`) |

Build time. Hugging Face also passes Space variables to the build. Changing one rebuilds from that layer, which
takes a few minutes.

| variable | default | meaning |
|---|---|---|
| `LF_CONCURRENCY`, `LF_THREAD_BUDGET` | 10, 10 | leanfastd checks at once / Lean threads |
| `LF_MEMORY_SOFT_GB`, `LF_MEMORY_HARD_GB`, `LF_MEMORY_ABORT_GB` | 28, 34, 40 | leanfastd memory limits |
| `LF_MEMORY_IDLE_RESTART_GB` | 24 | leanfastd restarts itself when it is idle above this |
| `LEANFAST_SOURCE` | `build` | `build`: compile the release from the public source (Rust 1.97.0). `url`: download `LEANFAST_TGZ_URL` and check it against `LEANFAST_TGZ_SHA256`. |
| `MATHLIB_FROM_SOURCE` | 0 | 1: if the Mathlib cache cannot be downloaded, compile Mathlib instead of failing (about 7 CPU-hours: 20-30 min on 23 vCPU, 2.5 h on 4 cores) |
| `BOOTSTRAP_AT_BUILD` | 1 | 0: make the open-math-agents clone and the first snapshot at the first start, not in the image (adds about 10 minutes to every cold start) |

The defaults are production's values, sized for its 64 GB VM. For the 256 GB tier, for example:
`LF_CONCURRENCY=16 LF_THREAD_BUDGET=16 LF_MEMORY_SOFT_GB=110 LF_MEMORY_HARD_GB=140 LF_MEMORY_ABORT_GB=170
LF_MEMORY_IDLE_RESTART_GB=90 LTS_WORKERS=14`. For a 16 GB box: `3 3 6 8 9 5` and `LTS_WORKERS=2`.
leanfastd's limits are build arguments on purpose. The server refuses a configuration that its own user could
change (`--require-read-only-config`), so the configuration is root's and is written at build time.
The 256 GB example therefore gives prebuild pause/resume thresholds of 110/106 GB automatically. When cgroup v2
`memory.max` is numeric, start.sh refreshes `/run/lts-space/prebuild.meminfo` every 3 seconds with available memory
equal to `max(0, memory.max - memory.current)` and passes it as `LTS_MEMINFO` to both prebuild paths. With an unlimited
or absent cgroup limit, prebuild uses `/proc/meminfo`.

## Cold start, state

* **Container start to `/v1/health`**: about 1 to 3 minutes. The image already holds the toolchain, Mathlib,
  formal-conjectures' build, the open-math-agents clone and a workspace snapshot of main as of the build. At start,
  lts-fcsync fetches main and makes a new snapshot if `tools/`, `data/`, `statements/` or `reductions/` changed
  (minutes the first time).
* **The disk is ephemeral.** A restart or a rebuild starts again from the image. The job database
  (`/srv/lts/api/lts.db`) is lost, together with any open batches, so clients have to submit again.
* **First checks are slower.** Each statement or reduction module that a proof imports is built once (seconds),
  unless the warm-up has already built it.
* **History of open-math-agents.** The image has every commit, but only the file trees of commits from the build
  onwards. Cloning all trees of 346k commits is too slow for GitHub to serve. lts-check never needs older trees
  (an older `oma_commit` is checked by ancestry, which needs only commits). Production's `lts-prebuild all` reads
  the whole history, so the warm-up above feeds `lts-prebuild queued` instead.

## Security

The VM's model is kept as far as a single-user container allows.

* **Root-owned and read-only to the runtime user** (uid 1000, `lts`), set at image build:
  * `/srv/lts` and its configuration files (`leanfast_rel`, `parity_checksh`, `fc_rev`, `lean_path_fcmain`)
  * `/srv/lts/bin`, `/opt/leanfast`, `/etc/leanfast`, `/var/lib/leanfast/config`
  * `/mnt/oma` (toolchain, Mathlib, formal-conjectures)
  * leanfast's `store/crash`, so no submitted text is kept there

  lts-check's own checks of these ownerships pass unchanged, and `start.sh` refuses to start if they are wrong.
  leanfastd runs with `--require-read-only-config`.
* **Keys**: `LTS_KEYS_JSON` is written to `/srv/lts/api/keys.json` (mode 600). `start.sh` then re-executes itself
  without the variable, so no process (PID 1 included) keeps it in its environment. It is never printed.
  lts-check and lts-kill run with a clean environment, as `sudo -n -u lts` gave them.
* **No core dumps** (`ulimit -c 0`), as `LimitCORE=0`.

**With the sandbox** (`sandbox: bubblewrap works`):
* lint, prooflen and lake run as on the VM: no network, read-only root, audit key hidden.
* leanfastd, where a checked file's compile-time code runs, runs in its own bubblewrap sandbox:
  * no network and its own PID namespace
  * read-only root, except its state dir and its socket dir
  * `/srv/lts/api` (keys, job database) and the audit key hidden
  * an empty, read-only `store/crash`

What the VM had that this does not:
* separate users: `lf`, `ltsapi` and `lts` are one uid here, so isolation rests on the namespaces;
* per-build cgroup memory caps: leanfast's own memory limits remain, and prebuild pauses/kills builds using the
  container's available memory when cgroup v2 supplies a numeric limit.

There is no mode without the sandbox, and none with swap: start.sh refuses to serve (`rootfs/opt/lts-space/guards.sh`,
tested by `tests/guards-test.sh`).

## Files

* `Dockerfile` has these stages:
  * `lfsrc`: the public source at the pinned commit
  * `leanfast-build`, `leanfast-url`, `leanfast-local`: the three ways to get the leanfast release
  * `final`: toolchain, formal-conjectures, Mathlib, scripts, configuration, first snapshot
* `rootfs/opt/lts-space/start.sh`: the entrypoint. It replaces the systemd units, timers and drop-ins.
* `rootfs/opt/lts-space/bootstrap.sh`: the open-math-agents clone and install.sh's `bootstrap`, run as lts.
* `rootfs/opt/lts-space/as-lts`: the clean environment for lts-check and lts-kill.
* `rootfs/opt/lts-space/shims/`: `systemctl` and `systemd-run` stand-ins for the unchanged `lts-prebuild-feed`.
  Feed and warm-up share `/run/lts-space/prebuild.lock`; `tests/warmup-test.sh` tests memory, priority and retries.
* `rootfs/opt/lts-space/sandbox/bwrap`: first on PATH; every sandbox the unchanged scripts make also hides `/srv/lts/api` (keys, job database), which on the VM belonged to another user. `tests/sandbox-wrapper-test.sh [--real]`.
* `rootfs/opt/lts-space/guards.sh`: the fail-closed start checks (sandbox, swap); `tests/guards-test.sh` tests them.
* `rootfs/etc`, `rootfs/srv`, `rootfs/home`: production's configuration from deploy-kit/hetzner/files. These files
  are not in the public repository.
* `smoke.py`: the end-to-end check above.

**Logs**: the Space's container log, with each part prefixed (`[leanfastd]`, `[lts-fcsync]`,
`[lts-prebuild-feed]`, `[warm-up]`). leanfastd's own log is `/var/lib/leanfast/state/log/leanfastd.log`.
