# lts-check deploy kit

Installs the Lean checking server (gateway lts-api + leanfast 0.2.0-rc9w-lake-noret) on a plain x86-64 Ubuntu 24.04/26.04
machine with root and systemd. Start with `hetzner/CUTOVER.md`; the installer is `hetzner/install.sh`.

Status, 2026-12-20 (this branch = what runs on the production checking server, hz1, today):
- Gateway `lts-api`: source in `../lts-api` at leanfast commit 462ac34 (receipts v1 r2), the source of hz1's live
  gateway (its binary, sha256 de1a1b05..., was built on Ubuntu 24.04). No binary is shipped (the build embeds the
  builder's home path). Build it before `install.sh base`, on Ubuntu 24.04 (glibc 2.39) with Rust stable:
      cd lts-api && cargo build --release --locked
      install -m 755 target/release/lts-api ../deploy-kit/hetzner/files/srv/lts/bin/lts-api
- `lts-check`: F4 v3 (cbc5fff), with the header rule r2 (d3ec738) and the already-proved lint base (OMA_LINT_BASE_FILES, 2026-12-22); sha256 6c8af464.... hz1 runs this once its install is approved (until then hz1 is c807dd5f...).
- `lts-omafetch` v2 (fills a history gap by commit id instead of refetching all of main) and `parity_checksh`
  (+ check.sh 94de7ad0) are hz1's live copies.
- leanfast: the kit installs the public release 0.2.0-rc9w-lake-noret (`hetzner/releases/`). hz1 itself runs a later
  build of the same release line with memory-handling fixes (stops counted per check, held-memory drain) that is not
  published yet; `hetzner/examples/leanfast.hz1-live.json` is hz1's live leanfast configuration, for reference only
  (its memory_stops_* keys need that build).
- New here: `hetzner/preflight.sh` (read-only machine checks before `install.sh base`) and `hetzner/release-swap.sh`
  (switch leanfastd between installed releases: drain gate, backup, post-switch check, automatic rollback).
  Rollback of the state is `lts-state-rollback`; of a release switch, `release-swap.sh rollback`.
- Not included: keys, tokens, keys.json, audit.key, the receipt signing key, lts.db, any submitted Lean file, and
  hz1's per-client limit drop-ins (they name its client keys).

## Sizing

Measured on hz1 (AMD Ryzen 7 7700, 8 cores / 16 threads, 62 GB RAM, no swap, NVMe RAID1), 2026-12-19/20:
- `LTS_WORKERS=8` (gateway: files checked at once), leanfastd `"concurrency": 10` (2 spare for retries),
  memory limits soft 28 / hard 34 / abort 40 GB, `memory_machine_reserve_gb` 4.
- 5,856 results in 24 h (244/h average; 896 in the best hour with a full queue). Check time p50 9 s, p90 153 s,
  p99 1,780 s (the per-file try cap is 1,800 s); about 1.7 % of decisions are Lean timeouts.
- Per-check own memory: p50 under 0.1 GB, p90 7-9 GB; 13 % of checks went over 4 GB, 9 % over 8 GB, 7 % over 12 GB.
  A few files need 20 GB or more; leanfast runs those alone ("solo lane").
- Peak leanfastd memory (systemd MemoryPeak) 47-54 GB per server run on the 62 GB box.

Rules of thumb (from the above; only the 62 GB / 8-core row has run in production):
- Workers: one per physical core (LTS_WORKERS = cores), leanfastd concurrency = workers + 2.
- Memory: soft = 45 %, hard = 55 %, abort = 65 % of RAM, reserve 4 GB; keep the idle restart (memory_idle_restart_gb)
  below soft.
- Minimum 32 GB RAM: with less, the files that need 20 GB cannot run even alone. On a 32 GB box use about 4 workers
  (soft 14 / hard 17 / abort 20 GB): such files then time out or are stopped for memory instead of being decided.

| RAM | cores | LTS_WORKERS | concurrency | soft / hard / abort GB |
|-----|-------|-------------|-------------|------------------------|
| 32 GB | 4-8 | 4 | 6 | 14 / 17 / 20 |
| 64 GB | 8 | 8 | 10 | 28 / 34 / 40 (hz1) |
| 128 GB | 16 | 16 | 18 | 58 / 70 / 83 |

Disk: at least 150 GB free before install (hz1 on 12-18: /mnt/oma 11 GB, the open-math-agents history 54 GB, one
snapshot 22 GB; snapshots are kept per main commit and pruned). `preflight.sh` checks RAM, swap, disk and user namespaces.

Status, 2026-12-15 (kept for history):
- The old server (lts-check-1) was stopped at 16:02Z and its address 34.125.25.42 was released. `transfer.sh` and
  `cutover-secrets.sh`, and the rollback in CUTOVER.md, need that server started again by its owner (with a new address).
- WITHOUT THE OLD SERVER'S DATA THIS KIT DOES NOT YET GIVE A WORKING SERVER. `install.sh toolchain` fetches Lean,
  formal-conjectures and open-math-agents, but nothing creates the first workspace, `/srv/lts/state/fcmain.base`:
  `lts-fcsync` stops with "no workspace at ..." when it is missing. It normally comes from the copy (`transfer.sh`).
  That path has never been run; a bootstrap step is still to be written, and then a full prebuild takes about a day.
- This does not run as is in a container without root and systemd, such as a Hugging Face Space. It also uses bubblewrap
  (user namespaces), sudo, systemd memory scopes and about 80 GB of persistent disk.
- `hetzner/swarm.pub` is a placeholder. The key put there gets passwordless sudo on the machine.
- keys.json and audit.key are not here. `install.sh finish` creates an empty keys.json, so no client can call yet.
- The two smoke scripts need LTS_BASE, LTS_KEYFILE and LTS_SMOKE_DIR; the smoke inputs are not included.
