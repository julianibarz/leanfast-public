# Moving the checking server (lts-check-1) to Left to Solve's GCP project — runbook (2026-12-13)

## Agreed plan (2026-12-13)
- Left to Solve owns the GCP project and pays for it. The VM is in us-west4, the same shape as ours
  (n2d-standard-16, 200 GB pd-ssd), and boots from our image `lts-check-migrate-scrubbed-20261213`.
- We (Julian's side) keep ssh + sudo as the `swarm` user, for leanfast and parity updates.
- Left to Solve gives the server a hostname under lefttosolve.com. The record must be DNS-only, so Caddy gets its own
  Let's Encrypt certificate. They also change LEANFAST_URL on the site themselves.
- The gateway keys move as they are and are rotated later. The audit marker key and the job history (lts.db) move too.
- What the image keeps and what the scrub removes: see "What the handover scrub does" below.

## Post-boot checklist (in this order)
1. **Create the VM** from image `lts-check-migrate-scrubbed-20261213`: n2d-standard-16 (or any 16 vCPU / 64 GB x86-64),
   boot disk ≥ 200 GB pd-ssd, zone us-west4-a, a static external IP, network tag `lts-api`.
2. **Firewall:** allow tcp 80 and 443 from anywhere to tag `lts-api` (80 is needed for the ACME HTTP challenge), and
   tcp 22 for admins.
3. **Our access:** add our public key to the instance or project metadata as `swarm:<key>`. The image already has it in
   `/home/swarm/.ssh/authorized_keys`, so this is a backup in case the guest agent or OS Login replaces that file.
   `swarm` has sudo through `/etc/sudoers.d/90-lts-operator`.
4. **DNS:** an A record (DNS-only, no proxy) for the chosen name, e.g. `check.lefttosolve.com` → the VM's IP. Wait
   until `dig +short <name>` returns that IP.
5. **Hostname file:** `sudo sh -c 'echo LTS_HOST=<name> > /etc/lts/hostname.env' && sudo systemctl restart caddy`.
   Caddy does not start while that file says CHANGE-ME. That is expected before this step.
6. **Certificate:** `journalctl -u caddy -n 50` shows "certificate obtained successfully" for the name.
   `curl -sI https://<name>/v1/health` returns 200 (or 401 without a signature on other paths).
7. **Services:** `systemctl is-active caddy lts-api leanfastd` shows active three times.
   `systemctl list-timers lts-fcsync.timer lts-prebuild-feed.timer` lists both timers.
   `curl -s localhost:8080/v1/health` gives `{"ok":true,…}`.
   Within 2 minutes, `/srv/lts/state/fcmain` moves to today's main commit (lts-fcsync).
8. **Retention check:**
   - `systemctl cat leanfastd | grep -E 'harden|LimitCORE|require'` shows the drop-ins;
   - `/etc/leanfast/0.2.0-rc9w-lake-noret/leanfast.json` has `"no_retention": true` and `"result_cache": false`;
   - `swapon --show` prints nothing.
9. **Smoke test** (run from our side):
   - our `https-smoke-r6.py` with BASE set to `https://<name>` gives 5/5 as expected;
   - our `smoke-marker.py` gives marker 0 hits on disk, and `store/crash` + `store/objects` are unchanged.
10. **Switch:** Left to Solve sets LEANFAST_URL to `https://<name>`. Watch `/v1/health` and `journalctl -u lts-api` on
   the new server for traffic. Once every client has moved, Julian's side stops the old server (lts-check-1); nothing changes on the new one.

## Operating the server (for both sides)
**Pieces.**
- `caddy`: TLS on 443, proxies to the gateway.
- `lts-api`: the gateway on 127.0.0.1:8080, keys, queue, SQLite `/srv/lts/api/lts.db`.
- `leanfastd`: the Lean checking server.
- `lts-fcsync.timer`: follows open-math-agents main every 2 min.
- `lts-prebuild-feed.timer` and `lts-prebuild`: prebuild the modules that jobs import.

All start at boot.

**Start / stop / status.**
- `sudo systemctl start|stop|restart lts-api leanfastd caddy`.
- `systemctl status lts-api leanfastd caddy`.
- Queue: `curl -s localhost:8080/v1/health`.
- Before restarting leanfastd or lts-api, wait until `running` is 0: a gateway restart puts running jobs back in the
  queue, and a leanfastd restart fails the checks in flight. Our deploy scripts wait for a 20 s gap of 0 running.

**Logs.**
- `journalctl -u lts-api` and `journalctl -u caddy`.
- leanfastd: `/var/lib/leanfast/state/log/leanfastd.log`.
- Prebuild: `/srv/lts/state/prebuild.log`, `prebuild.queued.log`.
- Caddy access log, kept 7 days, no bodies or headers: `/var/log/caddy/lts-access.log`.

**Rollback (leanfast release).**
- `/srv/lts/leanfast_rel` names the release lts-check uses. `/etc/systemd/system/leanfastd.service` names the one the
  server runs.
- our `rollback-noret.sh` (run from our side) puts back 0.2.0-rc9w-lake, waiting for an idle gap.
- On the box itself: `sudo bash /tmp/switch-noret.sh rollback` (copy the script first). The script restores the unit
  from its backup and removes `harden.conf`.
- Older releases stay under `/opt/leanfast/`.
- Gateway and check scripts: the previous versions are next to each file in `/srv/lts/bin/*.pre-*`.

**Prebuild.**
- `lts-prebuild` runs at boot, at nice 19 with idle IO. It pauses while leanfastd uses more than 30 GB.
- `prebuild.skip` and `prebuild.heavy` list modules it skips or leaves for later.
- The image already holds the prebuilt workspace (`/srv/lts/state/fcmain.base`, 39 GB). A fresh box would need about a
  day to build it.

**Keys.**
- The store is `/srv/lts/api/keys.json` (owner ltsapi, mode 600). Secrets are never printed or passed on a command line.
- Create: our `create-key.sh <key_id>` (run from our side), where key_id is `lts-…`. It generates a 32-byte
  secret, sends it over ssh stdin, and restarts lts-api in an idle gap. Then it runs a smoke test: the new key is
  accepted, a wrong secret gets 401, and the old keys still work. The secret file stays on our side, mode 0600.
- Revoke: our `revoke-key.sh <key_id>`.
- The scripts ssh to the host alias `lts-check-1`, so point that alias (in `~/.ssh/config`) at the new server.
- Rotate a key: create `<id>-2`, give it to the client, wait until the client uses it (the access log shows its
  traffic; the gateway logs key ids), then revoke the old one.
- Per-key limits and grants are systemd drop-ins of lts-api: `rented.conf` (`LTS_KEY_LIMITS`), `grants.conf`
  (`LTS_READ_GRANTS`), `trycap.conf`, `shadow.conf`. Change them, then `daemon-reload` and restart lts-api at an idle gap.

**Retention guarantees.** No bytes of submitted files are kept, and none of these may be loosened:
- lts-check runs the client with `LEANFAST_NO_RETENTION=1`;
- leanfast runs with `no_retention` + `result_cache: false`;
- `store/crash` is mounted as an empty read-only directory (`harden.conf`);
- `LimitCORE=0`;
- no swap;
- Caddy logs no bodies or headers;
- lts.db clears a job's text when the job ends;
- work dirs are removed after each job.

leanfastd refuses to start if it could change its own config (`--require-read-only-config`, config root-owned under
`/etc/leanfast`). Checked code is sandboxed: bwrap for lint, systemd hardening for leanfastd.

## What the handover scrub does (`scrub-image-copy.sh`, run on a copy, never on prod)
**Keeps:**
- gateway keys (`keys.json`, the current one only);
- audit marker key;
- lts.db (job text was already cleared; jobs that were in flight are marked cancelled);
- prebuilt workspace and snapshots;
- releases, units, `/etc/leanfast`;
- users lts / ltsapi / lf;
- `swarm`, our operator account, with its public key only.

**Removes:**
- 7 old key-store copies;
- Caddy TLS/ACME keys and state;
- ssh host keys (regenerated at first boot);
- Julian's personal login account;
- guest-agent and cloud-init state of our project, and the machine-id;
- journal, Caddy access logs, syslogs;
- leanfast verdict log, result cache, given-up stack dumps, server log;
- in-flight work dirs and our `/tmp` test files;
- deploy backups in `/root`.

**Changes:** Caddy reads its hostname from `/etc/lts/hostname.env`.
