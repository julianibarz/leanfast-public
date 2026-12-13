#!/usr/bin/env bash
# Split users on lts-check-1 (red-team HIGH 2) and narrow sudo. Run with sudo on the VM, from the dir holding the new
# lts-api, lts-check, lts-kill, lts-api.service (and lts-fcsync, lts-snap, lts-prebuild, lts-state-migrate, lts-state-rollback,
# lts-prebuild-feed with its units and the prebuild drop-in lts-prebuild.service.d/helper.conf).
# /srv/lts, bin/ and the configuration files are root's alone (lts must not swap what ltsapi runs, nor choose the
# engine, release, reviewed check.sh or Lean's search path: lts-check refuses a configuration file that is not); all
# lts writes is under lts's /srv/lts/state (lts-state-migrate moves it there from older layouts).
set -euo pipefail
id ltsapi >/dev/null 2>&1 || useradd -r -m -d /var/lib/ltsapi -s /usr/sbin/nologin ltsapi
LU=$(id -u lts); LG=$(id -g lts)
cat > /etc/sudoers.d/lts <<SUD
Defaults:lts !use_pty
Defaults:ltsapi !use_pty
# checks: batch_check.sh probes sudo and caps each check's memory in a systemd scope run as lts itself
lts ALL=(root) NOPASSWD: /usr/bin/true, /usr/bin/systemd-run --quiet --scope -p MemoryMax=6G -p MemorySwapMax=0 --uid=$LU --gid=$LG -- *
# the gateway may only start and stop checks, as lts
ltsapi ALL=(lts) NOPASSWD: /srv/lts/bin/lts-check *, /srv/lts/bin/lts-kill *
SUD
chmod 440 /etc/sudoers.d/lts; visudo -cf /etc/sudoers.d/lts
# MemoryMax is pinned (CHECK_MEM=6G in lts-check): a wildcard there would let a caller end the options early with --.

# quiesce: no check, sync or prebuild while things move (lts-api's stop ends its running checks)
systemctl stop lts-api || true
systemctl stop lts-fcsync.timer lts-fcsync lts-prebuild-feed.timer lts-prebuild-feed lts-prebuild-queued lts-prebuild 2>/dev/null || true
mkdir -p /srv/lts/bin
install -o root -g root -m 0755 lts-api lts-check lts-kill /srv/lts/bin/
for f in lts-fcsync lts-snap lts-prebuild lts-state-migrate lts-state-rollback; do [ -f "$f" ] && install -o root -g root -m 0755 "$f" /srv/lts/bin/; done
/srv/lts/bin/lts-state-migrate
# the prebuild's units (as on lts-check-1: the drop-in, the feed and its timer) and the feed itself (root's)
[ -f lts-prebuild-feed ] && install -o root -g root -m 0755 lts-prebuild-feed /usr/local/sbin/
[ -f lts-prebuild.service.d/helper.conf ] && install -D -m 0644 lts-prebuild.service.d/helper.conf /etc/systemd/system/lts-prebuild.service.d/helper.conf
for u in lts-prebuild-feed.service lts-prebuild-feed.timer; do [ -f $u ] && install -m 0644 $u /etc/systemd/system/; done
chown -R ltsapi:ltsapi /srv/lts/api && chmod 700 /srv/lts/api && chmod 600 /srv/lts/api/keys.json
rm -rf /srv/lts/api/work
install -m 0644 lts-api.service /etc/systemd/system/lts-api.service
systemctl daemon-reload && systemctl enable --now lts-api
sleep 1; systemctl is-active lts-api
# checks: ltsapi cannot read lts's files and vice versa
sudo -u lts test -r /srv/lts/api/keys.json && echo "FAIL: lts can read keys" || echo "ok: lts cannot read keys"
sudo -u lts sudo -n true && echo "ok: lts sudo true"
sudo -u lts sudo -n /bin/bash -c id 2>/dev/null && echo "FAIL: lts has a root shell" || echo "ok: lts has no root shell"
sudo -u ltsapi sudo -n -u lts /usr/bin/id 2>/dev/null && echo "FAIL: ltsapi runs anything as lts" || echo "ok: ltsapi limited"
for f in /srv/lts /srv/lts/bin/lts-check /srv/lts/leanfast_rel /srv/lts/opts_engine /srv/lts/parity_checksh /srv/lts/lean_path_fcmain; do
  [ -e "$f" ] || continue
  sudo -u lts test -w "$f" && echo "FAIL: lts can write $f" || echo "ok: lts cannot write $f"
done
sudo -u lts touch /srv/lts/x 2>/dev/null && { rm -f /srv/lts/x; echo "FAIL: lts can create files in /srv/lts"; } || echo "ok: lts cannot create files in /srv/lts"
sudo -u lts test -w /srv/lts/state/work && echo "ok: lts writes its state dir"
systemctl start lts-fcsync.timer 2>/dev/null || true
systemctl is-enabled -q lts-prebuild 2>/dev/null && systemctl start lts-prebuild || true
systemctl is-enabled -q lts-prebuild-feed.timer 2>/dev/null && systemctl start lts-prebuild-feed.timer || true
# Toolchain and formal-conjectures: read-only for the check user once setup has built them (red-team: persistence).
if ls /home/*/.lts-setup-done >/dev/null 2>&1; then
  chown -R root:root /mnt/oma && chmod -R go-w /mnt/oma && echo "ok: /mnt/oma is root-owned"
  sudo -u lts touch /mnt/oma/fc/x 2>/dev/null && echo "FAIL: lts can write /mnt/oma" || echo "ok: lts cannot write /mnt/oma"
else
  echo "NOTE: setup not done yet; run: chown -R root:root /mnt/oma && chmod -R go-w /mnt/oma   after it finishes"
fi
