#!/bin/bash
# lefttosolve.com checking server in one container, as uid 1000 (lts): what systemd did on the VM
# (deploy-kit/hetzner: leanfastd.service, lts-api.service + drop-ins, lts-fcsync.timer, lts-prebuild-feed.timer,
# lts-prebuild.service).
#   stage 1 (the container's first process, with the Space's environment): keys.json from the secret LTS_KEYS_JSON,
#           then exec without that variable (so no process, /proc/1/environ included, holds it any more)
#   stage 2 (--serve, under tini): sandbox probe, bootstrap/sync, leanfastd (restart loop), lts-fcsync every 120 s,
#           prebuild feed every 60 s, optional full prebuild, and the gateway in the foreground (restart loop)
# Variables (Space variables / docker -e):  see README.md. Never prints a key.
set -uo pipefail
V=0.2.0-rc9w-lake-noret
log() { echo "[lts-space $(date -u +%FT%TZ)] $*" >&2; }
die() { log "FATAL: $*"; exit 1; }

# Prebuild paths can be replaced by tests without starting the services.
prebuild_init() {
  local soft
  # (leanfast.json has // comments, so not jq: the one line "memory_soft_gb": N, as install.sh and the Dockerfile write it)
  soft=$(sed -nE 's/^[[:space:]]*"memory_soft_gb":[[:space:]]*([0-9]+)(\.[0-9]+)?,?[[:space:]]*$/\1/p' \
    "${LTS_PREBUILD_CONFIG:-/etc/leanfast/$V/leanfast.json}" | head -1)
  [[ $soft =~ ^[0-9]+$ ]] && (( soft > 4 )) || return 1
  export LTS_LF_PAUSE_GB=${LTS_LF_PAUSE_GB:-$soft} LTS_LF_RESUME_GB=${LTS_LF_RESUME_GB:-$((soft - 4))}
  export LTS_RUN=${LTS_RUN:-/run/lts-space}
  mkdir -p "$LTS_RUN" || return 1
  # With no numeric cgroup limit, keep lts-prebuild's normal /proc/meminfo source.
  if prebuild_meminfo; then export LTS_MEMINFO=$LTS_RUN/prebuild.meminfo; else unset LTS_MEMINFO; fi
}
prebuild_meminfo() {
  local cg=${LTS_PREBUILD_CGROUP:-$(own_cgroup 2>/dev/null || echo /sys/fs/cgroup)} max current available
  max=$(cat "$cg/memory.max" 2>/dev/null)
  [[ $max =~ ^[0-9]+$ ]] || return 1
  current=$(cat "$cg/memory.current" 2>/dev/null)
  [[ $current =~ ^[0-9]+$ ]] || return 1
  available=$((max > current ? (max - current) / 1024 : 0))
  printf 'MemAvailable: %s kB\n' "$available" > "$LTS_RUN/prebuild.meminfo.new" &&
    mv -f "$LTS_RUN/prebuild.meminfo.new" "$LTS_RUN/prebuild.meminfo"
}
prebuild_memory_loop() {
  while sleep "${LTS_PREBUILD_MEMORY_POLL_S:-3}"; do prebuild_meminfo; done
}
prebuild_warmup() {
  local state=${LTS_PREBUILD_STATE:-/srv/lts/state} free F n i attempt rc m d
  local shim=${LTS_PREBUILD_SHIM:-/opt/lts-space/shims/systemd-run} mods=()
  [ "${LTS_PREBUILD_ALL:-1}" = 1 ] || return 0
  free=$(df -Pk "$state" | awk 'END {print $4}') || free=
  if ! [[ $free =~ ^[0-9]+$ ]] || (( free < 120 * 1024 * 1024 )); then
    log "warm-up: less than 120 GB free on $state (or df failed); skipped"; return 0
  fi
  sleep "${LTS_PREBUILD_DELAY_S:-300}"
  F=$(cd "$state/fcmain" && pwd -P) || return 1
  n=${LTS_PREBUILD_CHUNK:-200}
  [[ $n =~ ^[1-9][0-9]*$ ]] || { log "warm-up: invalid chunk size $n"; return 1; }
  for d in OMAStatements OMAReductions; do
    for m in "$F/$d/"*.lean; do
      [ -f "$m" ] || continue
      m=${m##*/}; mods+=("$d.${m%.lean}")
    done
  done
  [ "${mods[0]+set}" = set ] || { log "warm-up: no modules in $F"; return 0; }
  log "warm-up: ${#mods[@]} modules of snapshot ${F##*/}, chunks of $n"
  for (( i = 0; i < ${#mods[@]}; i += n )); do
    for attempt in 1 2 3 4 5; do
      printf '%s\n' "${mods[@]:i:n}" | LEAN_NUM_THREADS=${LTS_PREBUILD_THREADS:-8} LTS_PREBUILD_WARMUP=1 \
        "$shim" "${LTS_PREBUILD_BIN:-/srv/lts/bin/lts-prebuild}" queued
      rc=$?
      # queued does not sweep its setup files; do so after each chunk, in its snapshot.
      find "$F/.lake/build/ir/OMAStatements" "$F/.lake/build/ir/OMAReductions" -maxdepth 1 -name '*.setup.json' -mmin +1 2>/dev/null |
        while IFS= read -r m; do
          local t=$F/.lake/build/lib/lean/${m#"$F"/.lake/build/ir/}
          t=${t%.setup.json}.trace
          [ -s "$t" ] && [ "$t" -nt "$m" ] && rm -f "$m"
        done
      case $rc in
        0) break;;
        98|96|99|124)
          if (( attempt == 5 )); then log "warm-up: chunk $i exit $rc after 5 tries; moving on"; break; fi
          log "warm-up: chunk $i exit $rc, try $attempt/5; retrying after ${LTS_PREBUILD_RETRY_S:-30} s"
          sleep "${LTS_PREBUILD_RETRY_S:-30}";;
        *) log "warm-up: chunk $i exit $rc; moving on"; break;;
      esac
    done
    (( (i / n) % 10 == 0 )) && log "warm-up: $(( i + n < ${#mods[@]} ? i + n : ${#mods[@]} )) of ${#mods[@]} modules passed"
  done
  log "warm-up: done ($state/prebuild.log)"
}
# Sourcing exposes only the prebuild functions for the portable fake-based test.
if [ "${BASH_SOURCE[0]}" != "$0" ]; then return 0; fi

if [ "${1:-}" != --serve ]; then
  # (a plain `docker run` as root: drop to lts first; the keys file must be lts's)
  if [ "$(id -u)" = 0 ]; then exec setpriv --reuid=1000 --regid=1000 --init-groups -- "$0" "$@"; fi
  [ "$(id -u)" = 1000 ] || die "must run as uid 1000 (lts), not $(id -u)"
  umask 077
  K=/srv/lts/api/keys.json
  if [ -n "${LTS_KEYS_JSON:-}" ]; then
    # (printf is a builtin: the secret is never on a command line; jq reads it on stdin)
    printf '%s' "$LTS_KEYS_JSON" | jq -e 'type == "object" and length > 0 and
        all(to_entries[]; (.key | test("^[A-Za-z0-9._-]{1,64}$")) and (.value | type == "string" and test("^\\s*([0-9a-fA-F]{2})+\\s*$")))' \
        >/dev/null 2>&1 || die 'secret LTS_KEYS_JSON is not a JSON object {"<key id>": "<hex secret>", ...} (its contents are not shown)'
    printf '%s' "$LTS_KEYS_JSON" | jq -c . > "$K.new" && chmod 600 "$K.new" && mv -f "$K.new" "$K" || die "cannot write $K"
    printf '%s' "$LTS_KEYS_JSON" | jq -e 'all(.[]; (gsub("\\s"; "") | length) >= 32)' >/dev/null 2>&1 ||
      log "WARNING: a key secret in LTS_KEYS_JSON is shorter than 16 bytes (32 hex digits)"
    log "keys.json: $(jq -r 'keys | join(", ")' "$K") (from the secret LTS_KEYS_JSON)"
  elif [ ! -s "$K" ]; then
    printf '{}\n' > "$K"; chmod 600 "$K"
    log "WARNING: no secret LTS_KEYS_JSON: empty keys.json, no client can call (only /v1/health answers)"
  fi
  unset LTS_KEYS_JSON
  exec env -u LTS_KEYS_JSON /usr/bin/tini -g -- "$0" --serve
fi

# ---------------------------------------------------------------- stage 2
export HOME=/home/lts USER=lts LOGNAME=lts LANG=C.UTF-8
cd /srv/lts || die "no /srv/lts"
umask 022
ulimit -c 0
BASEPATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

# --- the image's ownership model (lts-check's conf() refuses anything else; leanfastd --require-read-only-config too)
own() { [ "$(stat -c %u "$1" 2>/dev/null)" = "$2" ] || die "$1 must be owned by uid $2 (image built wrong?)"; }
for p in /srv/lts /srv/lts/bin /srv/lts/leanfast_rel /srv/lts/parity_checksh /srv/lts/fc_rev /srv/lts/lean_path_fcmain \
         /opt/leanfast /etc/leanfast /etc/leanfast/$V/leanfast.json /var/lib/leanfast/config /var/lib/leanfast/config/$V/leanfast.json \
         /var/lib/leanfast/state/store/crash /var/lib/leanfast/state/store/commands; do own "$p" 0; done
for p in /srv/lts/state /srv/lts/api /srv/lts/oma.git /var/lib/leanfast/state /run/leanfast; do own "$p" 1000; done
[ -w /srv/lts ] && die "/srv/lts is writable by uid 1000: refusing (the configuration files would not be trusted)"

# --- leanfast gives each check thread the working directory of its request with unshare(CLONE_FS) (no privilege
# needed, but some seccomp profiles, Docker's default among them, refuse unshare): without it every check is a fault
python3 -I -c 'import os; os.unshare(os.CLONE_FS)' 2>/tmp/unshare-probe.err ||
  die "this runtime refuses unshare(CLONE_FS) ($(tail -1 /tmp/unshare-probe.err)): leanfast cannot run checks here (Docker: --security-opt seccomp=unconfined, or a seccomp profile that allows unshare)"

# --- fail-closed guards (guards.sh): bubblewrap namespaces (no unsandboxed mode exists) and no swap
. /opt/lts-space/guards.sh
sandbox_guard 2>/tmp/bwrap-probe.err ||
  die "bubblewrap cannot make namespaces here ($(head -c 300 /tmp/bwrap-probe.err)): refusing to serve. There is no unsandboxed mode: compile-time code of a checked file could read the API keys, the audit key and other jobs"
log "sandbox: bubblewrap works (lint, prooflen, lake and leanfastd run without network, read-only, audit key hidden)"
why=$(swap_guard) || die "swap could hold submitted text ($why): refusing to serve. Run on a host without swap, or with memory.swap.max=0 for this container"
log "swap: ok ($why)"
# (bwrap by name = sandbox/bwrap: every sandbox also hides /srv/lts/api)
RUNPATH=/opt/lts-space/sandbox:$BASEPATH
export PATH=$RUNPATH

# --- the audit marker's key, made now (lts-check would make it at the first check) so leanfastd's sandbox can hide it
KEY=/srv/lts/state/audit.key
if [ ! -s "$KEY" ]; then (umask 077; head -c 32 /dev/urandom > "$KEY.$$" && ln "$KEY.$$" "$KEY" 2>/dev/null; rm -f "$KEY.$$"); fi
[ -s "$KEY" ] || die "cannot make $KEY"

# --- workspace: bootstrap if missing (the image normally has it), then a sync of main (lts-fcsync)
for i in 1 2 3 4 5; do
  /opt/lts-space/bootstrap.sh 2>&1 | sed -u 's/^/[bootstrap] /' >&2 && [ -L /srv/lts/state/fcmain ] && break
  (( i == 5 )) && die "bootstrap failed 5 times (network to github.com?)"
  log "bootstrap failed (try $i), again in $(( 15 * i )) s"; sleep $(( 15 * i ))
done

PIDS=()
trap 'log "stopping"; kill "${PIDS[@]}" 2>/dev/null; kill 0 2>/dev/null; exit 0' TERM INT
prebuild_init || die "cannot initialize prebuild memory limits"
if [ -n "${LTS_MEMINFO:-}" ]; then prebuild_memory_loop & PIDS+=($!); fi

# --- leanfastd (leanfastd.service: User=lf, ExecStart=/etc/leanfast/leanfastd-run-ro, Restart=always, RestartSec=2,
# PrivateNetwork, ProtectSystem=strict, ReadWritePaths=/var/lib/leanfast, InaccessiblePaths=/srv/lts/api,
# TemporaryFileSystem=store/crash:ro, LimitCORE=0, LimitNOFILE=65536)
LFENV=(env -i PATH=$BASEPATH HOME=/var/lib/leanfast LANG=C.UTF-8 LEANFAST_LOCAL=/var/lib/leanfast/config)
leanfastd_loop() {
  local rc C=/var/lib/leanfast/state/store/crash CM=/var/lib/leanfast/state/store/commands
  ulimit -n 65536 2>/dev/null || ulimit -n "$(ulimit -Hn)" 2>/dev/null || true
  while :; do
    # no retention: store/crash stays root's empty dir (lts cannot write it; were it swapped, the image is restarted)
    # (store/commands too: production mounts it read-only; both become read-only mount points below, which cannot be
    # renamed away from inside the sandbox)
    local d bad=0; for d in "$C" "$CM"; do
      if [ -L "$d" ] || [ ! -d "$d" ] || [ "$(stat -c %u "$d")" != 0 ] || [ -n "$(ls -A "$d" 2>/dev/null)" ]; then
        log "leanfastd: $d is not root's empty directory: not starting (restart the Space)"; bad=1; fi; done
    (( bad )) && { sleep 60; continue; }
    # (the previous leanfastd-run has ended: its lock would name a pid that, in a new PID namespace, can be alive again)
    # the work tree is hidden whole: the leanfast client (lts-check, outside) reads the file and sends its bytes over the
    # socket; on the VM user lf cannot read /srv/lts/state/work (lts 700) either. No job's files, nor nonces, inside.
    rm -f /run/leanfast/leanfastd.sock; rm -rf /var/lib/leanfast/state/run/leanfastd-run.lock
    bwrap --unshare-all --die-with-parent --new-session --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp \
        --bind /var/lib/leanfast/state /var/lib/leanfast/state --ro-bind /opt/lts-space/empty "$C" --ro-bind /opt/lts-space/empty "$CM" \
        --bind /run/leanfast /run/leanfast --tmpfs /srv/lts/api \
        --tmpfs /srv/lts/state/work --ro-bind /dev/null "$KEY" --tmpfs /home --tmpfs /run/lts-space \
        -- "${LFENV[@]}" /etc/leanfast/leanfastd-run-ro
    rc=$?; log "leanfastd-run ended (exit $rc); again in 2 s"; sleep 2
  done
}
leanfastd_loop 2>&1 | sed -u 's/^/[leanfastd] /' >&2 &
PIDS+=($!)

# --- lts-fcsync.timer (every 2 min; TimeoutStartSec=600)
( while sleep 120; do timeout 600 /srv/lts/bin/lts-fcsync; done ) 2>&1 | sed -u 's/^/[lts-fcsync] /' >&2 &
PIDS+=($!)

# --- lts-prebuild-feed.timer (every 60 s): the unchanged feed script with shims for its systemctl/systemd-run (the queued
# prebuild runs right there, nice 19, idle IO, its module list on stdin)
( sleep 60; while :; do PATH=/opt/lts-space/shims:$RUNPATH LTS_RUN=/run/lts-space /usr/local/sbin/lts-prebuild-feed; sleep 60; done ) \
  2>&1 | sed -u 's/^/[lts-prebuild-feed] /' >&2 &
PIDS+=($!)

# --- warm-up in place of lts-prebuild.service (`lts-prebuild all`): every module of the merged libraries of the current
# snapshot (statements first), fed in chunks to `lts-prebuild queued` (nice 19, idle IO; it yields its build lock
# to any check that needs a module build). (`all` reads main's whole history with git log, whose trees the clone does
# not have: see bootstrap.sh.) LTS_PREBUILD_ALL=0: modules are built on demand by the checks that import them.
( PATH=$RUNPATH; prebuild_warmup ) 2>&1 | sed -u 's/^/[warm-up] /' >&2 &
PIDS+=($!)

# --- the gateway (lts-api.service + drop-ins queue.conf, grants.conf, rented.conf, shadow.conf, trycap.conf), as on
# the VM but listening on the Space's port; lts-check and lts-kill directly (same user) with the clean environment that
# `sudo -n -u lts` gave them
export LTS_LISTEN=0.0.0.0:${LTS_PORT:-7860} LTS_DATA=/srv/lts/api LTS_KEYS=/srv/lts/api/keys.json
export LTS_CHECK="/opt/lts-space/as-lts /srv/lts/bin/lts-check" LTS_KILL="/opt/lts-space/as-lts /srv/lts/bin/lts-kill"
export LTS_WORKERS=${LTS_WORKERS:-8} LTS_TIMEOUT_S=${LTS_TIMEOUT_S:-3600} LTS_MAX_QUEUED=${LTS_MAX_QUEUED:-20000}
export LTS_TRY_TIMEOUT_S=${LTS_TRY_TIMEOUT_S:-1800} LTS_MAX_QUEUED_ALL=${LTS_MAX_QUEUED_ALL:-120}
export LTS_READ_GRANTS=${LTS_READ_GRANTS-lts-1:lts-sitelane-1}
export LTS_KEY_LIMITS=${LTS_KEY_LIMITS-lts-sitelane-1:40:150,lts-batchcheck-1:60:150}
export LTS_SHADOW_KEYS=${LTS_SHADOW_KEYS-lts-shadow-2}
export LTS_KEY_MAX_TRY_S=${LTS_KEY_MAX_TRY_S-lts-sitelane-1:1800}
export LTS_AS_LTS_PATH=$RUNPATH
log "gateway on $LTS_LISTEN: workers $LTS_WORKERS, try timeout $LTS_TRY_TIMEOUT_S s, queue $LTS_MAX_QUEUED_ALL"
umask 077
ulimit -n 65536 2>/dev/null || ulimit -n "$(ulimit -Hn)" 2>/dev/null || true
while :; do
  /srv/lts/bin/lts-api & GW=$!; PIDS+=($GW)
  wait $GW; rc=$?
  log "lts-api ended (exit $rc); again in 2 s"; sleep 2
done
