# HF Jobs as extra checkers next to hz1: plan (2026-12-19, scoping only, nothing started)

**Status (2026-12-19 20:00Z): on hold.** The cpu-basic probe found no user namespaces in HF Jobs (bwrap and `unshare -U` both fail), so lts-check's sandbox cannot run there as is.

## 1. HF Jobs facts (official docs, fetched 19:45Z)
Source: huggingface.co/docs/hub/jobs-pricing, jobs-configuration, jobs-images, jobs-manage; huggingface_hub guides/jobs.

| flavor | vCPU | RAM | disk | $/h |
|---|---|---|---|---|
| cpu-basic | 2 | 16 GB | 50 GB | 0.01 |
| cpu-upgrade | 8 | 32 GB | 50 GB | 0.03 |
| cpu-xl (used for the prebuild) | 16 | 124 GB | 1000 GB | 1.00 |
| cpu-performance | 32 | 256 GB | 1024 GB | 1.90 |

- Billing is per minute while the job is Starting or Running. Image build time is free. Credits come from the account or org (`--namespace`).
- Timeout: the default is 30 min; `--timeout` takes s/m/h/d. **The maximum is not documented.** Concurrent-job limits are not documented either.
- **Outbound HTTPS to lefttosolve.com is not documented.** The prebuild jobs pulled from HF buckets, and the recipe ran apt-get, so some outbound access works. That proves nothing about Cloudflare or lefttosolve.com, and it needs a probe job.
- Inbound: `--expose PORT` → https://JOB--PORT.hf.jobs, behind an HF token. `--ssh` is available for debugging.
- Secrets: `-s NAME=…` or `--secrets-file`, "encrypted server side". `hf jobs inspect` shows names only. Masking in logs is not documented: never echo a secret.
- Images: any public registry image, a private cr.hf.co repo, or a Docker Space. `-v hf://buckets/ORG/B:/mnt[:ro]` mounts a bucket. The job filesystem is deleted when the job ends.
- Built-in env: HF_JOB_ID, HF_JOB_TIMEOUT, HF_JOB_FLAVOR, CPU_CORES, MEMORY.

## 2. One HF checker job
Same stack as hz1, unchanged code, all on localhost inside the job:
`accept_lane.py (95181e71, idle-only) → lts-api 127.0.0.1:8080 (own keys.json, own receipt key) → sudo -u lts lts-check d3ec738 → leanfastd (mem3 now; mem5 once it is GO)`.

**Image.** Use plain `ubuntu:24.04`, plus one pinned **checker bundle** downloaded from the INPUT bucket at start and checked against its sha256. The bundle holds lts-api, the leanfast release dir (229 MB raw), lts-check, accept_lane.py, leanfast.py, and an entry script `hfcheck-run.sh`. The job needs apt packages bubblewrap, jq, sqlite3, sudo and zstd; to save start time we could prebake them into a private cr.hf.co image later. No registry is needed for v1.

**Warm state** (the prebuild inputs hz1 already makes; sizes measured 12-18):
- toolchain 755 MB (2.9 GB raw)
- fc + Mathlib 2,598 MB (7.8 GB raw)
- snapshot sources 397 MB
- snapshot .lake/build 3,772 MB (14 GB raw)

That is **7.5 GB compressed, about 25 GB on disk**. Measured: hz1 uploaded all 7.6 GB to the bucket in 124 s. **Not measured: the download and extract time inside a job.** The prebuild job logs may show it (the job owner has them), and the probe job measures it.

Problems to solve before the job is useful:
1. **Main moves fast.** hz1 made 4 new snapshots between 20:11 and 20:40 CET today. A pinned snapshot only covers claims whose new statements are already built; lts-check's to_head covers only proofs-only moves.
   - Plan: hz1 uploads a **per-snapshot delta** (the outputs of newly built modules plus the new commit), and the job polls the bucket and applies it with the same Lake `--no-build` verification hz1 uses for HF prebuild deliveries.
   - Until then the job gives back claims it cannot check (fault → given back, never a wrong verdict).
2. **The main repo.** lts-check reads main through `OMA_GIT` (oma.git is 29 GB on hz1). The job gets a small partial clone instead: blob:none, from GitHub or a git bundle from hz1. That needs outbound GitHub or a bundle per snapshot.
3. **bwrap inside the container.** lts-check runs every untrusted step in `bwrap --unshare-all`, which needs user namespaces. HF does not document whether they are on. If they are not, every check faults (fail-closed). This is gate 1 of the probe job.
4. **No systemd.** Start leanfastd with leanfastd-run directly. lts-check's systemd-run path is used only by OPTS_ENGINE=stock, which is off.

**Memory, sized to the flavor.** hz1 has 62 GB, mem3 runs concurrency 10, soft/hard/abort 28/34/40 GB, and 8 gateway workers. In a container /proc/meminfo may show the host, so the entry script sizes from HF's `MEMORY` env and the cgroup limit, whichever is lower.

| flavor | gateway workers | leanfastd concurrency | soft / hard / abort |
|---|---|---|---|
| cpu-xl (16 vCPU, 124 GB) | 8 | 10 | 60 / 72 / 84 GB |
| cpu-performance (32 vCPU, 256 GB) | 16 | 20 | 120 / 150 / 170 GB |

The CPU count limits the slots, not the RAM: hz1's 8 workers already use 16 threads.

**Time from job start to first verdict:** not measured. It is download + extract + leanfastd ready + one check. The probe job logs each part.

## 3. Receipt keys
**hz1's receipt key never leaves hz1; every other checker gets its own key.**
- **Per job (preferred).** The entry script generates an Ed25519 seed inside the job (umask 077, never logged), the same way as hz1's keygen, and prints only `key_id` and the base64 public key. The site adds `key_id → pub` to OMA_HZ1_RECEIPT_KEYS and the job's lane gets ACCEPT_LANE_RECEIPT_KEYS with its own key.
  - Cost tonight: every job start needs a site key-map edit plus a Worker deploy by the site operator before the job's receipts count. That is one round-trip per job start; 2 jobs means 2 edits.
  - With a 30-min default timeout and no documented maximum, jobs that restart often would need an edit each time. So run long jobs (`--timeout 12h`, if HF accepts it), or have the site accept key registration over the lane token (a site code change).
- **Middle option.** One key per job slot (hf-1, hf-2) generated by the site operator and stored as an HF job secret. It is registered once and survives restarts. It never touches hz1. It does live in HF's secret store.
- Each job also needs its own **site lane token**: token hash on the site, token as an HF secret.

## 4. Throughput and cost (estimates scaled by cores; NOT measured on HF)
- hz1: about 400–450 files/h at full load on 8 workers / 16 threads, a Ryzen 7 7700 at 3.8 GHz. Today's busiest hours were 347 files at 78 % busy (05Z) and 306 at 75 % (07Z), which is consistent with that.
- HF's per-vCPU speed is unknown; if it is slower than a Ryzen 7700, the numbers below drop with it.

| per job | files/h | $/h | $ per 1,000 files |
|---|---|---|---|
| cpu-xl (16 vCPU) | ~400–450 | 1.00 | ~$2.2–2.5 |
| cpu-performance (32 vCPU) | ~800–900 | 1.90 | ~$2.1–2.4 |

- To reach **1,000/h with hz1** (~425/h, which also serves lts-1 receipts), we need about 575/h more:
  - **2 × cpu-xl** (~850/h, ~1,275 total, $2/h), or
  - **1 × cpu-performance** (~850/h, $1.90/h, one key and one token to register).
- Startup minutes are billed too (Starting counts).
- My pick is 2 × cpu-xl: it matches the flavor the site operator already ran, and one failure halves capacity rather than losing all of it.

## 5. Build steps (in order; each is a gate)
1. **Probe job** on cpu-basic, about a cent, with the owner's OK. It measures:
   - curl to lefttosolve.com and github.com;
   - `bwrap --unshare-all true`;
   - `unshare -U`;
   - the cgroup memory limit vs MEMORY;
   - `nproc`.
   Then a cpu-xl probe that downloads and extracts the 7.5 GB and logs the time.
2. **Checker bundle + hfcheck-run.sh** on the Mac:
   - user lts, sudoers line for the gateway, leanfastd config sized from MEMORY;
   - receipt keygen, keys.json for the lane, start lts-api, start the lane;
   - a status line every 60 s to the job log; no secrets.
   - Codex review. Upload to INPUT with sha256.
3. **hz1 side:** an uploader for per-snapshot deltas plus a git bundle. This runs at low priority under memory caps, like lts-hf-upload-inputs.sh.
4. **Site side (the site operator):** register the job's key_id/pub and lane-token hash; claims in shadow.
5. **First shadow job**, then a parity check: the same files checked on hz1 and on the job should give the same verdicts, through the shadow key or a parity batch.
6. **Live** only after a clean shadow window, by the site's switch.

ETA: I can't give hour figures; none of the steps above has been measured. Step 1 is the first thing that produces real numbers, and it is quick to launch once approved.
