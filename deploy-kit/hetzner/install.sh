#!/usr/bin/env bash
# lefttosolve.com checking server (lts-check) on a plain Ubuntu x86-64 box, the same as lts-check-1 on 2026-12-13.
# Run as root from the unpacked bundle:   sudo bash install.sh base      users, packages, files, units (nothing started)
#   then the data (rsync from lts-check-1, see CUTOVER.md):  /mnt/oma, /srv/lts/oma.git, /srv/lts/state
#                                          sudo bash install.sh finish    leanfast install + selftest, enable + start
#                                          sudo bash install.sh toolchain (only without the rsync: elan + FC + Mathlib
#                                                                          cache from the internet; then a ~day prebuild)
#                                          sudo bash install.sh bootstrap (only without the rsync, after toolchain:
#                                                                          the first workspace + first snapshot)
#                                          sudo bash install.sh check     read-only status of everything below
# Idempotent: every step checks before it changes. Secrets (keys.json, audit.key) and lts.db are NOT in the bundle;
# they come over ssh stdin at cutover. Caddy stays stopped until /etc/lts/hostname.env names the host.
set -euo pipefail
B=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd); F=$B/files; V=0.2.0-rc9w-lake-noret; OLDV=0.2.0-rc9w-lake
OMA_ROOT=${OMA_ROOT:-/mnt/oma}
TC=${TC:-$OMA_ROOT/elan/toolchains/leanprover--lean4---v4.33.1}; CD=/var/lib/leanfast/config
LTS_ROOT=${LTS_ROOT:-/srv/lts}; LTS_STATE_DIR=${LTS_STATE_DIR:-$LTS_ROOT/state}
OMA_URL=${OMA_URL:-https://github.com/lefttosolve2/open-math-agents}
ELAN_SHA=0e8250aa2be86c7af929ade68db617af9edc8b9ccf6eaf5ece228250d0d032e2
log() { echo "[lts-install $(date -u +%T)Z] $*"; }
inst() { install -D -o "$2" -g "$3" -m "$4" "$F/$1" "/$1"; }   # path under files/, owner, group, mode

# These helpers run as lts; sourcing this file also lets the local regression test exercise them without root.
oma_clone() (
  set -euo pipefail
  repo=$1; state=$2; url=$3
  [ ! -f "$repo/HEAD" ] || return 0
  t=$(mktemp -d "$state/.omaclone.XXXXXX")
  trap 'rm -rf "$t"' EXIT
  trap 'exit 1' HUP INT TERM
  # blob-less, with every commit's trees: `lts-prebuild all` (lts-prebuild.service) reads main's whole history with
  # git log --name-only. (The Space clones with --filter=tree:0 and warms up without it.) Blobs come in one batch
  # later (oma_prefetch). main only: with all ~4000 branches a later `git fetch` stalled in negotiation (hz1, 12-18).
  log "cloning $url (blob-less)"
  timeout -k 10 "${LTS_OMA_CLONE_TIMEOUT_S:-7200}" git clone -q --bare --single-branch --branch main --filter=blob:none "$url" "$t/oma.git"
  git -C "$t/oma.git" config remote.origin.fetch '+refs/heads/main:refs/heads/main'
  GIT_NO_LAZY_FETCH=1 git -C "$t/oma.git" ls-tree refs/heads/main -- tools data statements reductions proofs >/dev/null
  # /srv/lts is root's; fill the existing directory owned by lts rather than replacing it.
  mkdir -p "$repo"
  shopt -s dotglob
  mv "$t/oma.git"/* "$repo/"
)

oma_prefetch() (
  set -euo pipefail
  repo=$1; state=$2
  [ ! -L "$state/fcmain" ] || return 0
  # git archive otherwise lazily downloads the selected blobs one at a time.
  W=$(mktemp -d "$state/.omaprefetch.XXXXXX") || { log "prefetch failed (cannot make temporary worktree)"; return 0; }
  trap 'rm -rf "$W" || log "prefetch directory cleanup failed"; git -C "$repo" worktree prune || log "prefetch worktree cleanup failed"' EXIT
  trap 'exit 1' HUP INT TERM
  log "prefetching main's tools/ data/ statements/ reductions/ blobs (one batch)"
  if git -C "$repo" worktree add -q --no-checkout --detach "$W" refs/heads/main &&
     git -C "$W" sparse-checkout set --no-cone tools data statements reductions &&
     timeout -k 10 1200 git -c core.hooksPath=/dev/null -C "$W" checkout -q --detach refs/heads/main; then :
  else log "prefetch failed (lts-fcsync fetches what is missing one by one)"; fi
)

base() {
  [ "$(uname -m)" = x86_64 ] || { log "x86-64 only (the leanfast release is x86-64)"; exit 1; }
  . /etc/os-release; log "OS: $PRETTY_NAME"; [ "$ID" = ubuntu ] || log "WARNING: tested on Ubuntu 24.04 and 26.04 only"
  g=$(getconf GNU_LIBC_VERSION | awk '{print $2}'); printf '2.39\n%s\n' "$g" | sort -VC || { log "glibc $g: lts-api needs 2.39+ (Ubuntu 24.04 or later)"; exit 1; }
  mem=$(awk '/MemTotal/{print int($2/1048576)}' /proc/meminfo); log "memory ${mem} GB, $(nproc) CPUs"
  [ "$mem" -ge 60 ] || log "WARNING: under 60 GB: lower LTS_WORKERS (queue.conf), leanfastd MemoryMax/High and the memory_* limits in /etc/leanfast/$V/leanfast.json"
  log "packages"
  export DEBIAN_FRONTEND=noninteractive
  dpkg -s git curl jq python3 bubblewrap build-essential zstd caddy sqlite3 rsync >/dev/null 2>&1 || { apt-get update -q; apt-get install -yq git curl jq python3 bubblewrap build-essential zstd caddy sqlite3 rsync; }
  log "bubblewrap: unprivileged user namespaces"; inst etc/sysctl.d/99-bwrap.conf root root 644; sysctl -q --system || true
  log "no swap (a swapped page of a checked file would outlive the check)"
  swapoff -a; if grep -qE '^[^#].*\sswap\s' /etc/fstab; then cp -n /etc/fstab /etc/fstab.pre-lts; sed -i -E 's/^([^#].*\sswap\s.*)$/# lts: no swap # \1/' /etc/fstab; fi
  systemctl mask --now swap.target >/dev/null 2>&1 || true
  log "users"
  getent group lf >/dev/null || groupadd -r lf
  id lf >/dev/null 2>&1 || useradd -r -g lf -d /var/lib/leanfast -s /usr/sbin/nologin lf
  id ltsapi >/dev/null 2>&1 || useradd -r -U -d /var/lib/ltsapi -s /usr/sbin/nologin ltsapi
  id lts >/dev/null 2>&1 || useradd -m -U -s /bin/bash lts
  usermod -aG lf lts
  id swarm >/dev/null 2>&1 || useradd -m -U -s /bin/bash swarm
  # ltsgh: lts-ghcompare's user (GitHub compare proofs: its cache, the optional token /etc/lts/github-token, ltsgh 600)
  id ltsgh >/dev/null 2>&1 || useradd -r -U -d /var/lib/ltsgh -s /usr/sbin/nologin ltsgh
  install -d -o ltsgh -g ltsgh -m 700 /var/lib/ltsgh
  [ ! -e /etc/lts/github-token ] || { chown ltsgh:ltsgh /etc/lts/github-token; chmod 600 /etc/lts/github-token; }
  install -d -o swarm -g swarm -m 700 /home/swarm/.ssh; touch /home/swarm/.ssh/authorized_keys
  grep -qxF "$(cat $B/swarm.pub)" /home/swarm/.ssh/authorized_keys || cat $B/swarm.pub >> /home/swarm/.ssh/authorized_keys
  chown swarm:swarm /home/swarm/.ssh/authorized_keys; chmod 600 /home/swarm/.ssh/authorized_keys
  install -d -m 750 -o ltsapi -g ltsapi /var/lib/ltsapi
  log "sudoers (lts: memory-capped scopes as itself only; ltsapi: lts-check/lts-kill as lts; swarm: operator)"
  U=$(id -u lts) G=$(id -g lts)
  printf 'Defaults:lts !use_pty\nDefaults:ltsapi !use_pty\nlts ALL=(root) NOPASSWD: /usr/bin/true, /usr/bin/systemd-run --quiet --scope -p MemoryMax=6G -p MemorySwapMax=0 --uid=%s --gid=%s -- *\nlts ALL=(ltsgh) NOPASSWD: /srv/lts/bin/lts-ghcompare *\nltsapi ALL=(lts) NOPASSWD: /srv/lts/bin/lts-check *, /srv/lts/bin/lts-kill *\n' $U $G > /etc/sudoers.d/lts.new
  printf 'swarm ALL=(ALL) NOPASSWD:ALL\n' > /etc/sudoers.d/90-lts-operator.new
  for s in lts 90-lts-operator; do chmod 440 /etc/sudoers.d/$s.new; visudo -cqf /etc/sudoers.d/$s.new; mv -f /etc/sudoers.d/$s.new /etc/sudoers.d/$s; done
  log "directories"
  install -d -o root -g root -m 755 /srv/lts /srv/lts/bin /mnt/oma /opt/leanfast /etc/leanfast /etc/lts
  install -d -o ltsapi -g ltsapi -m 700 /srv/lts/api /srv/lts/api/work /srv/lts/timing /srv/lts/timing/raw
  install -d -o lts -g lts -m 755 /srv/lts/state; install -d -o lts -g lts -m 700 /srv/lts/state/work /srv/lts/state/fcwant
  for l in fcmain fcmain.lock fcsync.lock fcwant omamain prebuild.heavy prebuild.log prebuild.skip prebuild.unit.log work; do
    [ -L /srv/lts/$l ] || ln -sfn state/$l /srv/lts/$l; done
  install -d -o lf -g lf -m 711 /var/lib/leanfast; install -d -o lf -g lf -m 755 /var/lib/leanfast/state /var/lib/leanfast/config \
    /var/lib/leanfast/state/store /var/lib/leanfast/state/store/commands /var/lib/leanfast/state/store/crash /var/lib/leanfast/state/log
  install -d -o lf -g lf -m 700 /var/lib/leanfast/state/run
  log "scripts and server files"
  for f in lts-api lts-check lts-kill lts-fcsync lts-omafetch lts-ghcompare lts-hourly lts-snap lts-prebuild lts-timing.py lts-state-migrate lts-state-rollback; do inst srv/lts/bin/$f root root 755; done
  for f in lean_path lean_path_fcmain parity_checksh fc_rev leanfast_rel; do inst srv/lts/$f root root 644; done
  inst usr/local/sbin/lts-prebuild-feed root root 755
  inst home/lts/.gitconfig lts lts 644
  log "leanfast releases ($V, rollback $OLDV) in /opt/leanfast, root's, read-only"
  for r in $V $OLDV; do [ -d /opt/leanfast/$r ] || tar -xzf $B/releases/$r.tgz -C /opt/leanfast; chown -R root:root /opt/leanfast/$r; chmod -R a+rX,a-w /opt/leanfast/$r
    (cd /opt/leanfast/$r && sha256sum -c --quiet SHA256SUMS) && log "  $r sums ok"; done
  log "server config /etc/leanfast (root's all the way up: leanfastd --require-read-only-config)"
  inst etc/leanfast/leanfastd-ro root root 755; inst etc/leanfast/leanfastd-run-ro root root 755
  inst etc/leanfast/$V/leanfast.json root root 644; inst etc/leanfast/$V/env root root 644; ln -sfn $TC /etc/leanfast/$V/toolchain
  log "units and drop-ins"
  for u in leanfastd.service lts-api.service lts-omafetch.service lts-hourly.service lts-hourly.timer lts-fcsync.service lts-fcsync.timer lts-prebuild.service lts-prebuild-feed.service lts-prebuild-feed.timer; do inst etc/systemd/system/$u root root 644; done
  for d in leanfastd.service.d/harden.conf leanfastd.service.d/nocore.conf lts-prebuild.service.d/helper.conf lts-prebuild.service.d/finish-on-move.conf \
           lts-api.service.d/queue.conf lts-api.service.d/grants.conf lts-api.service.d/rented.conf lts-api.service.d/shadow.conf lts-api.service.d/trycap.conf \
           caddy.service.d/restart.conf; do inst etc/systemd/system/$d root root 644; done
  log "Caddy: hostname from /etc/lts/hostname.env (refuses to start while it says CHANGE-ME)"
  inst etc/caddy/Caddyfile root root 644; install -d -o caddy -g caddy -m 755 /var/log/caddy
  [ -f /etc/lts/hostname.env ] || printf 'LTS_HOST=CHANGE-ME\n' > /etc/lts/hostname.env; chmod 644 /etc/lts/hostname.env
  printf '[Service]\nEnvironmentFile=/etc/lts/hostname.env\nExecStartPre=/bin/sh -c '"'"'! grep -q "^LTS_HOST=CHANGE-ME" /etc/lts/hostname.env'"'"'\n' > /etc/systemd/system/caddy.service.d/lts.conf
  systemctl daemon-reload
  grep -q '^LTS_HOST=CHANGE-ME' /etc/lts/hostname.env && systemctl stop caddy 2>/dev/null || true
  log "base done. Next: the data (CUTOVER.md step 2), then: sudo bash install.sh finish"
}

toolchain() {   # only when the rsync from lts-check-1 is not possible
  log "elan v4.4.0 (sha256 pinned, no curl|sh) + Lean v4.33.1 in /mnt/oma/elan; formal-conjectures + Mathlib cache in /mnt/oma/fc"
  chown -R lts:lts /mnt/oma
  install -d -o lts -g lts -m 755 "$LTS_ROOT/oma.git"   # /srv/lts is root's: lts cannot create it
  sudo -u lts -H bash -c "$(declare -f log oma_clone); oma_clone \"\$@\"" -- "$LTS_ROOT/oma.git" "$LTS_STATE_DIR" "$OMA_URL"
  sudo -u lts -H bash -s <<SH
set -euo pipefail
export ELAN_HOME=/mnt/oma/elan PATH=/mnt/oma/elan/bin:\$PATH
if [ ! -x /mnt/oma/elan/bin/elan ]; then t=\$(mktemp -d); cd \$t
  curl -fsSL -o elan.tgz https://github.com/leanprover/elan/releases/download/v4.4.0/elan-x86_64-unknown-linux-gnu.tar.gz
  echo "$ELAN_SHA  elan.tgz" | sha256sum -c -; tar xzf elan.tgz; ./elan-init -y --default-toolchain none --no-modify-path; cd /; rm -rf \$t; fi
git -C "$LTS_ROOT/oma.git" fetch -q origin
C=\$(cat "$LTS_ROOT/fc_rev")
[ -d /mnt/oma/fc/.git ] || { git init -q /mnt/oma/fc; git -C /mnt/oma/fc remote add origin https://github.com/google-deepmind/formal-conjectures; }
cd /mnt/oma/fc; git fetch -q --depth 1 origin \$C; git checkout -q FETCH_HEAD
lake exe cache get; lake build FormalConjecturesUtil FormalConjecturesForMathlib
SH
  chown -R root:root /mnt/oma; chmod -R a+rX,go-w /mnt/oma
  log "toolchain done; /srv/lts/state is empty: lts-fcsync makes the first snapshot and lts-prebuild builds it (~1 day)"
}

bootstrap() {   # after toolchain, without the copy: the first workspace (what transfer.sh used to bring)
  S=$LTS_STATE_DIR; B=$S/fcmain.base
  [ -f "$LTS_ROOT/oma.git/HEAD" ] || { log "run install.sh toolchain first (no oma.git)"; exit 1; }
  [ -x "$TC/bin/lean" ] && [ -d "$OMA_ROOT/fc/.lake/build" ] || { log "run install.sh toolchain first"; exit 1; }
  [ "$(tr -d '[:space:]' < "$LTS_ROOT/fc_rev")" = "$(git -C "$OMA_ROOT/fc" rev-parse HEAD)" ] || { log "$OMA_ROOT/fc is not at $LTS_ROOT/fc_rev"; exit 1; }
  if [ -L "$S/fcmain" ] || [ -d "$B/.lake" ]; then log "workspace exists already ($(readlink "$S/fcmain" || echo "$B"))"
  else
    log "first workspace $B: formal-conjectures at $(cat "$LTS_ROOT/fc_rev") + the merged libraries' lean_lib entries (as tools/check.sh)"
    rm -rf "$B.new"; install -d -o lts -g lts -m 755 "$B.new"
    sudo -u lts -H bash -s <<SH
set -euo pipefail
cd "$OMA_ROOT/fc"
# sources and root files (not .git, not .lake), copies: the base must be lts's (Lake writes beside them)
tar --exclude=./.git --exclude=./.lake -cf - . | tar -xf - -C "$B.new"
mkdir -p "$B.new/.lake" "$B.new/OMAStatements" "$B.new/OMAReductions"
# FC's own build (FormalConjecturesUtil, ForMathlib, warm modules) copied; the packages (Mathlib etc.) shared read-only
cp -a "$OMA_ROOT/fc/.lake/build" "$B.new/.lake/build"
ln -s "$OMA_ROOT/fc/.lake/packages" "$B.new/.lake/packages"
for e in "$OMA_ROOT/fc/.lake/"*; do n=\${e##*/}; case \$n in build|packages) ;; *) cp -a "\$e" "$B.new/.lake/";; esac; done
cd "$B.new"
python3 -I - <<'PY'
text = open("lakefile.toml", encoding="utf-8").read()
opts = "leanOptions = { autoImplicit = true, relaxedAutoImplicit = true }"
for lib in ("OMAReductions", "OMAStatements"):
    if 'name = "%s"' % lib not in text:
        text += '\n[[lean_lib]]\nname = "%s"\nglobs = ["%s.+"]\n%s\n' % (lib, lib, opts)
open("lakefile.toml", "w", encoding="utf-8").write(text)
PY
grep -c 'name = "OMA' lakefile.toml
SH
    mv -T "$B.new" "$B"
  fi
  install -d -o lts -g lts -m 755 "$S/snap"
  sudo -u lts -H bash -c "$(declare -f log oma_prefetch); oma_prefetch \"\$@\"" -- "$LTS_ROOT/oma.git" "$S"
  log "first snapshot of main (lts-fcsync; minutes: it copies the workspace and the merged sources)"
  sudo -u lts -H "$LTS_ROOT/bin/lts-fcsync"
  [ -L "$S/fcmain" ] && log "fcmain -> $(readlink "$S/fcmain")" || { log "no snapshot made"; exit 1; }
  log "bootstrap done. Modules of the merged libraries build on demand at first use (slow at first); for the full warm-up run: systemctl start lts-prebuild (hours, low priority)"
}

finish() {
  [ -x $TC/bin/lean ] || { log "no Lean at $TC: copy /mnt/oma first (CUTOVER.md) or run: install.sh toolchain"; exit 1; }
  chown root:root /mnt/oma; chmod 755 /mnt/oma
  log "leanfast install.sh as lf ($V, then $OLDV for rollback), same flags as prod"
  for r in $V $OLDV; do sudo -u lf env HOME=/var/lib/leanfast LEANFAST_LOCAL=$CD /opt/leanfast/$r/install.sh --force --toolchain $TC \
      --state /var/lib/leanfast/state --bug-dir /var/lib/leanfast/bugs --deps-fingerprint fc-9097e2f --concurrency 10 \
      --memory-idle-gb 24 --memory-soft-gb 28 --memory-hard-gb 34 --memory-abort-gb 40 | tail -1; done
  for r in $V $OLDV; do inst var/lib/leanfast/config/$r/leanfast.json root root 644; inst var/lib/leanfast/config/$r/env root root 644; chown -R root:root $CD/$r; done
  log "selftest ($V)"; sudo -u lf env HOME=/var/lib/leanfast LEANFAST_LOCAL=$CD nice -n 10 /opt/leanfast/$V/selftest.sh 2>&1 | tail -3
  [ -s /srv/lts/state/audit.key ] || log "note: no audit.key yet: lts-check makes a fresh one on the first check; cutover copies prod's"
  [ -f /srv/lts/api/keys.json ] || { printf '{}\n' > /srv/lts/api/keys.json; chown ltsapi:ltsapi /srv/lts/api/keys.json; chmod 600 /srv/lts/api/keys.json; log "empty keys.json (no client can call yet)"; }
  systemctl daemon-reload
  systemctl enable --now leanfastd lts-api lts-omafetch lts-hourly.timer lts-fcsync.timer lts-prebuild-feed.timer
  # lts-prebuild = the one-off 'all' pass (as on prod: enabled, ran once, now inactive); the copied workspace is already
  # built, so it is not started here: a full pass is hours of CPU beside the first checks. The feed timer builds new modules.
  systemctl enable lts-prebuild
  systemctl enable caddy; grep -q '^LTS_HOST=CHANGE-ME' /etc/lts/hostname.env && log "caddy enabled, not started: write LTS_HOST=<name> to /etc/lts/hostname.env, then systemctl restart caddy" || systemctl restart caddy
  sleep 20; check
}

check() {
  bad=0; c() { if eval "$2" >/dev/null 2>&1; then echo "ok   $1"; else echo "FAIL $1"; bad=1; fi; }
  c "leanfastd active"            "systemctl is-active leanfastd"
  c "lts-api active"              "systemctl is-active lts-api"
  c "timers active"               "systemctl is-active lts-fcsync.timer lts-prebuild-feed.timer"
  c "gateway health"              "curl -sf -m 5 localhost:8080/v1/health | grep -q '\"ok\":true'"
  c "leanfastd runs $V read-only-config" "pgrep -af 'leanfast/$V/libexec/leanfastd serve' | grep -q require-read-only-config"
  c "store/crash read-only mount" "grep -q ' /var/lib/leanfast/state/store/crash ' /proc/\$(pgrep -f 'libexec/leanfastd serve' | head -1)/mountinfo"
  c "config root-owned"           "[ \$(stat -c %U /etc/leanfast/$V/leanfast.json) = root ] && grep -q '\"result_cache\": false' /etc/leanfast/$V/leanfast.json"
  c "no_retention on"             "grep -q '\"no_retention\": true' /etc/leanfast/$V/leanfast.json"
  c "no swap"                     "[ -z \"\$(swapon --show)\" ]"
  c "LimitCORE=0"                 "[ \$(systemctl show leanfastd -p LimitCORE --value) = 0 ]"
  c "prebuilt workspace"          "[ -d /srv/lts/state/fcmain.base/.lake/build ] && [ -L /srv/lts/state/fcmain ]"
  c "toolchain"                   "[ -x $TC/bin/lean ]"
  c "keys.json ltsapi 600"        "[ \"\$(stat -c '%U %a' /srv/lts/api/keys.json)\" = 'ltsapi 600' ]"
  c "hostname set"                "! grep -q CHANGE-ME /etc/lts/hostname.env"
  c "caddy active"                "systemctl is-active caddy"
  return $bad
}
if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  [ "$(id -u)" = 0 ] || { echo "run as root"; exit 1; }
  case ${1:-} in base) base;; toolchain) toolchain;; bootstrap) bootstrap;; finish) finish;; check) check;; *) sed -n 2,12p "$0"; exit 2;; esac
fi
