#!/usr/bin/env bash
# Set up the lefttosolve.com checking VM (lts-check-1). Run as the VM's login user (passwordless sudo):
#   ssh lts-check-1 'bash -s' < vm-setup.sh
# Mirrors open-math-agents' CI (warm-lean-cache.yml + batch-pr.yml): /mnt/oma/elan, /mnt/oma/fc at the catalog's
# formal-conjectures commit, Mathlib cache, FormalConjecturesUtil + FormalConjecturesForMathlib + the warm modules.
# Pinned: elan v4.4.0 (sha256 checked; no curl|sh). The API binary, check script, units and keys are copied separately.
set -euo pipefail
ELAN_SHA=0e8250aa2be86c7af929ade68db617af9edc8b9ccf6eaf5ece228250d0d032e2
OMA_URL=https://github.com/lefttosolve2/open-math-agents
log(){ echo "[lts-setup $(date +%T)] $*"; }

log "packages"
sudo systemctl disable --now unattended-upgrades.service apt-daily.timer apt-daily-upgrade.timer 2>/dev/null || true
sudo apt-get update -q
sudo DEBIAN_FRONTEND=noninteractive apt-get install -yq git curl jq python3 bubblewrap build-essential zstd caddy sqlite3
# bubblewrap needs unprivileged user namespaces (as in batch-pr.yml)
echo 'kernel.apparmor_restrict_unprivileged_userns=0' | sudo tee /etc/sysctl.d/99-bwrap.conf >/dev/null
sudo sysctl -q --system || true

log "service user lts (sudo for systemd-run memory caps, no pty so cancels reach the check)"
id lts >/dev/null 2>&1 || sudo useradd -m -s /bin/bash lts
printf 'lts ALL=(ALL) NOPASSWD: ALL\nDefaults:lts !use_pty\n' | sudo tee /etc/sudoers.d/lts >/dev/null
sudo chmod 440 /etc/sudoers.d/lts
# /srv/lts: root's (bin/ and the configuration files too, harden-users.sh); lts writes only its state dir
# /srv/lts/state (snapshots, flip links, audit key, work dirs; see lts-check) and the bare repo /srv/lts/oma.git
sudo mkdir -p /mnt/oma /srv/lts/api/work /srv/lts/bin /srv/lts/oma.git
sudo install -d -o lts -g lts -m 755 /srv/lts/state
sudo install -d -o lts -g lts -m 700 /srv/lts/state/work
sudo install -d -o lts -g lts -m 755 /srv/lts/state/fcwant
# root's links at the old paths (as lts-state-migrate makes them)
for n in work fcwant fcmain omamain fcsync.lock fcmain.lock prebuild.log prebuild.skip prebuild.heavy prebuild.unit.log; do
  [ -e /srv/lts/$n ] || [ -L /srv/lts/$n ] || sudo ln -s state/$n /srv/lts/$n; done
sudo chown -R lts:lts /mnt/oma /srv/lts/api /srv/lts/oma.git
sudo chown root:root /srv/lts /srv/lts/bin; sudo chmod 755 /srv/lts /srv/lts/bin
sudo chmod 700 /srv/lts/api

log "elan v4.4.0 -> /mnt/oma/elan; open-math-agents; formal-conjectures"
sudo -u lts -H bash -s <<EOF
set -euo pipefail
export ELAN_HOME=/mnt/oma/elan PATH=/mnt/oma/elan/bin:\$PATH
tmp=\$(mktemp -d); cd "\$tmp"
if [ ! -x /mnt/oma/elan/bin/elan ]; then
  curl -fsSL -o elan.tgz https://github.com/leanprover/elan/releases/download/v4.4.0/elan-x86_64-unknown-linux-gnu.tar.gz
  echo "$ELAN_SHA  elan.tgz" | sha256sum -c -
  tar xzf elan.tgz && ./elan-init -y --default-toolchain none --no-modify-path
fi
cd ~; rm -rf "\$tmp"
# open-math-agents: blob-less clone; per-commit sparse worktrees are made by lts-check
if [ ! -e /srv/lts/oma.git/HEAD ]; then
  git clone -q --bare --filter=blob:none $OMA_URL /srv/lts/oma.git
  git -C /srv/lts/oma.git config remote.origin.fetch '+refs/heads/main:refs/heads/main'
fi
git -C /srv/lts/oma.git fetch -q origin
C=\$(git -C /srv/lts/oma.git show main:data/catalog.json | python3 -I -c 'import json,sys;print(json.load(sys.stdin)["meta"]["upstreamCommit"])')
echo "formal-conjectures commit \$C"
if [ ! -d /mnt/oma/fc/.git ]; then
  git init -q /mnt/oma/fc && git -C /mnt/oma/fc remote add origin https://github.com/google-deepmind/formal-conjectures
fi
cd /mnt/oma/fc
git fetch -q --depth 1 origin "\$C" && git checkout -q FETCH_HEAD
lake exe cache get
lake build FormalConjecturesUtil FormalConjecturesForMathlib
# the warm modules CI prebuilds (lean_warm_modules.txt), best effort
git -C /srv/lts/oma.git show main:tools/lean_warm_modules.txt | grep -v '^#' | grep . | xargs -r -n 50 lake build || echo "some warm modules failed (CI builds them best effort too)"
du -sh /mnt/oma/elan /mnt/oma/fc/.lake
EOF

log "check: bwrap works for lts"
sudo -u lts bwrap --unshare-all --die-with-parent --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib \
  --symlink usr/lib64 /lib64 --proc /proc --dev /dev --tmpfs /tmp /usr/bin/true && echo "bwrap ok"
sudo -u lts sudo -n systemd-run --quiet --scope -p MemoryMax=6G -p MemorySwapMax=0 /usr/bin/true && echo "memory cap ok"
nproc; free -g | head -2
touch ~/.lts-setup-done
log "done"
