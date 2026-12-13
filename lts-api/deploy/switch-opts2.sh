#!/usr/bin/env bash
# leanfast 0.2.0-rc9t-opts1 -> 0.2.0-rc9t-opts2 (opts1 + 256 MiB stacks for the server's own threads).
# Run on the target with the release dir at $SRC. Same limits and config as opts1 (only version paths differ).
# Rollback: sudo bash switch-opts2.sh rollback
set -euo pipefail
OLD=0.2.0-rc9t-opts1 V=0.2.0-rc9t-opts2 SRC=${SRC:-/tmp/$V}
CD=/var/lib/leanfast/config U=/etc/systemd/system/leanfastd.service
cd /tmp
if [ "${1:-}" = rollback ]; then
  sudo sed -i "s|/opt/leanfast/$V/|/opt/leanfast/$OLD/|; s|($V)|($OLD)|" $U
  echo /opt/leanfast/$OLD | sudo tee /srv/lts/leanfast_rel >/dev/null
  sudo systemctl daemon-reload && sudo systemctl restart leanfastd; systemctl is-active leanfastd; exit 0
fi
if [ ! -d /opt/leanfast/$V ]; then
  (cd "$SRC" && sha256sum -c --quiet SHA256SUMS)
  sudo cp -a "$SRC" /opt/leanfast/$V && sudo chown -R root:root /opt/leanfast/$V && sudo chmod -R a-w /opt/leanfast/$V
fi
# install.sh writes env and the toolchain link; leanfast.json is then opts1's own (retention, socket and limit edits)
sudo -u lf env HOME=/var/lib/leanfast LEANFAST_LOCAL=$CD /opt/leanfast/$V/install.sh --force \
  --toolchain /mnt/oma/elan/toolchains/leanprover--lean4---v4.33.1 --state /var/lib/leanfast/state --bug-dir /var/lib/leanfast/bugs \
  --deps-fingerprint fc-9097e2f --concurrency 10 --memory-idle-gb 24 --memory-soft-gb 30 --memory-hard-gb 38 --memory-abort-gb 44 | tail -1
sudo sed "s|$OLD|$V|g" $CD/$OLD/leanfast.json | sudo -u lf tee $CD/$V/leanfast.json >/dev/null
echo "== config: must not differ from $OLD"; sudo diff -r -x '*.pre-*' $CD/$OLD $CD/$V && echo same
sudo cp -p $U $U.pre-opts2
sudo sed -i "s|/opt/leanfast/$OLD/|/opt/leanfast/$V/|; s|($OLD)|($V)|" $U
grep -n "ExecStart\|Description" $U
echo /opt/leanfast/$V | sudo tee /srv/lts/leanfast_rel >/dev/null
sudo systemctl daemon-reload && sudo systemctl restart leanfastd
for i in $(seq 1 90); do [ -S /run/leanfast/leanfastd.sock ] && break; sleep 1; done
systemctl is-active leanfastd
P=$(pgrep -f "/opt/leanfast/$V/libexec/leanfastd serve" | head -1); echo "pid $P"
for t in /proc/$P/task/*; do c=$(cat $t/comm); case $c in lf-sched|lf-writer|lf-accept|lf-watchdog) echo "$c tid ${t##*/}";; esac; done
