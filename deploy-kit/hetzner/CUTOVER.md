# lts-check on Left to Solve's Hetzner box — install + cutover (2026-12-13)

Bundle (this folder):
- `install.sh` (base / finish / toolchain / check)
- `files/`: prod's units, drop-ins, scripts, config, as of 2026-12-13
- `releases/`: leanfast 0.2.0-rc9w-lake-noret + the rollback release 0.2.0-rc9w-lake
- `swarm.pub`: our operator key
- `transfer.sh`: the data copy
- `cutover-secrets.sh`: keys + history at cutover

Rehearsed end to end on 2026-12-13 on a throwaway Ubuntu 24.04 VM of ours:
- base: 40 s;
- data copy from lts-check-1: 73 GB in 26 min (~45 MB/s); the rerun took 3 min;
- finish: selftest PASS, all retention checks ok, Let's Encrypt certificate ok;
- HTTPS smoke 5/5 with a temporary key, then the marker test: 0 hits on disk, store/crash and store/objects stay empty.

Lesson from the first smoke attempt (all 5 jobs timed out after 30 min): the box was 2 h behind main, and install.sh
also started the one-off full prebuild pass (17k modules), which held the CPU while lts-fcsync caught up. install.sh
no longer starts that pass (prod ran it once, on Dec 7). The smoke at the box's current main then passed in minutes.
So at cutover: rerun transfer.sh right before, and wait for the first lts-fcsync run before sending traffic.

## What we need from Left to Solve
1. The box's **IPv4 address** and an **ssh user with sudo**. We install our key for `swarm` ourselves; if root ssh is the only login, root is fine for the first step.
2. **Machine:**
   - x86-64;
   - Ubuntu 24.04 or 26.04 (glibc ≥ 2.39: the gateway binary needs it);
   - ≥ 16 cores, **64 GB RAM** (less works with lower limits; tell us);
   - **≥ 200 GB free SSD**;
   - no swap, or OK for us to turn it off. Swap would keep pages of checked files on disk.
3. **Network:**
   - inbound tcp 22 (from our address at least), 80 and 443 from anywhere (80 for Let's Encrypt);
   - outbound HTTPS to github.com.
   - If the Hetzner Cloud Firewall is on, open those ports there.
4. **Hostname:** a DNS-only A record under lefttosolve.com pointing at the box (e.g. `check.lefttosolve.com`).
5. **At cutover:** someone who can switch LEANFAST_URL on the site within ~10 minutes of our "go".

## Steps
1. **Base** (~2 min): copy the bundle, run `sudo bash install.sh base`. It sets up:
   - packages, bubblewrap sysctl, no swap;
   - users lts / ltsapi / lf / swarm and narrow sudoers;
   - directories, scripts, both releases, `/etc/leanfast`;
   - units and drop-ins, and Caddy with `/etc/lts/hostname.env`.
   Nothing starts.
2. **Data** (from our Mac): `bash transfer.sh <ip> <user>`. This copies:
   - `/mnt/oma` (toolchain + formal-conjectures + Mathlib build);
   - `/srv/lts/oma.git`;
   - `/srv/lts/state` (39 GB prebuilt workspace + current snapshot, hard links kept).
   It goes straight from lts-check-1 at its lowest CPU/IO priority, with an ed25519 key made for this copy, accepted only
   from lts-check-1's address and removed from both ends when the script ends.
   - About 72 GB on disk, fewer bytes on the wire. Estimate: 20–30 min at 400–600 Mbit/s, about 1.5 h at 100 Mbit/s
     (GCP us-west4 → Hetzner EU is usually a few hundred Mbit/s per stream).
   - GCP egress ≈ $8.
   - Rerunnable: a second run sends only what changed.
   - Fallback without the copy: `install.sh toolchain` (internet: elan pinned by sha256, formal-conjectures, Mathlib
     cache) and then about 1 day of prebuild, during which checks build their imports on demand and are slower.
3. **Finish:** `sudo bash install.sh finish`. It runs:
   - leanfast's own install for both releases (as lf), then prod's configs, root-owned;
   - the selftest;
   - an empty keys.json;
   - enables and starts leanfastd, lts-api, the timers and prebuild. Caddy waits for the hostname.

   Then `install.sh check` lists what is ok.
4. **Hostname + smoke test** (before any client):
   - `echo LTS_HOST=<name> > /etc/lts/hostname.env; systemctl restart caddy`;
   - `curl https://<name>/v1/health`;
   - a temporary test key (`H=<user>@<ip> create-key.sh lts-smoke-hz`): our 5-case HTTPS smoke + marker test
     (5/5, marker 0 hits on disk, store/crash and store/objects unchanged).
   - The temporary key disappears at step 5, when prod's keys.json replaces the file.
5. **Cutover** (in a quiet gap, Guillaume on hand):
   - `bash transfer.sh <ip>` once more (seconds to minutes: only changes);
   - then `bash cutover-secrets.sh <ip>`. It waits for 0 running + 0 queued for 20 s on lts-check-1, **stops lts-check-1's
     gateway**, streams `keys.json`, `audit.key` and a consistent backup of `lts.db` from prod's tar into the new box's
     tar (never a file on the Mac, never on a command line), installs them with the right owners, starts lts-api there
     and checks health.
   - From here until step 6, calls to the old URL get 502.
6. **Switch:** Guillaume sets LEANFAST_URL to `https://<name>`. Batch and job ids from before keep working, because the
   history moved with lts.db. We rerun the smoke test with the real key and watch the gateway log.
7. **Old server:**
   - lts-check-1's gateway stays stopped. Never start it again: two gateways with the same keys would split the job log.
   - Its VM is stopped **Tuesday morning PT**, after a quiet Monday on the new box.
   - Deleting it waits for Julian's OK (deletion protection is on).
8. **Rollback** (any time before step 7): start lts-api on lts-check-1 again and point LEANFAST_URL back. Jobs taken by
   the new box in between stay in its lts.db, so tell us and we merge or replay them.

## Retention on the new box (`install.sh check` verifies these)
- leanfast `no_retention` + `result_cache: false`;
- config root-owned under `/etc/leanfast`, and leanfastd started with `--require-read-only-config`;
- `store/crash` is an empty read-only mount;
- `LimitCORE=0`;
- no swap;
- Caddy logs no bodies or headers;
- lts.db clears job text at the end of each job;
- work dirs are removed after each job.
