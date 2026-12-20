#!/bin/bash
# release-swap.sh: switch leanfastd from one installed leanfast release to another, with a drain gate and rollback.
# Template of the scripts hz1 uses for each release switch. Set OLD and NEW to release names under /opt/leanfast
# (NEW unpacked there first and its SHA256SUMS checked); the config of NEW = the live config of OLD, unchanged.
#   OLD=<rel> NEW=<rel> bash release-swap.sh prepare    inactive: config dirs, wrappers *.new, leanfast_rel.new,
#                                                       lts-check.new (= the live lts-check); no restart
#   OLD=<rel> NEW=<rel> bash release-swap.sh selftest   the release's own selftest (runs Lean: keep it out of busy hours)
#   OLD=<rel> NEW=<rel> bash release-swap.sh switch     drain gate (<=2 running or 10 min), backup, install, restart
#                                                       leanfastd, one real check through the new client; rollback if it fails
#   OLD=<rel> NEW=<rel> bash release-swap.sh rollback   restore the backed-up files and restart leanfastd
set -euo pipefail; export LC_ALL=C; umask 022
OLD=${OLD:?release name} NEW=${NEW:?release name}
B=/root/lts-bak-release-swap
SW=(/etc/leanfast/leanfastd-ro /etc/leanfast/leanfastd-run-ro /srv/lts/leanfast_rel /srv/lts/bin/lts-check)
log() { echo "$(date -u +%FT%TZ) release-swap: $*" | tee -a /root/release-swap.log; }
rollback() {
  [ -d "$B" ] || { log "no backup at $B: nothing to roll back"; return 1; }
  for f in "${SW[@]}"; do install -o root -g root -m "$(stat -c %a "$B/${f//\//_}")" "$B/${f//\//_}" "$f"; done
  systemctl restart leanfastd; log "rolled back to $OLD (leanfastd restarted)"; }
case ${1:-} in
prepare)
  [ -x /opt/leanfast/$NEW/bin/leanfast ] || { echo "release not staged in /opt/leanfast/$NEW"; exit 1; }
  (cd /opt/leanfast/$NEW && sha256sum -c --quiet SHA256SUMS) || { echo "release sums fail"; exit 1; }
  for d in /etc/leanfast /var/lib/leanfast/config; do
    [ -e "$d/$NEW" ] && { echo "$d/$NEW exists: not overwritten"; exit 1; }
    install -d -o root -g root -m 755 "$d/$NEW.tmp"
    install -o root -g root -m 644 "$d/$OLD/leanfast.json" "$d/$NEW.tmp/leanfast.json"
    install -o root -g root -m 644 "$d/$OLD/env" "$d/$NEW.tmp/env"
    ln -s "$(readlink "$d/$OLD/toolchain")" "$d/$NEW.tmp/toolchain"
    mv "$d/$NEW.tmp" "$d/$NEW"
  done
  cmp /etc/leanfast/$NEW/leanfast.json /var/lib/leanfast/config/$NEW/leanfast.json
  sed "s/$OLD/$NEW/g" /etc/leanfast/leanfastd-ro > /etc/leanfast/leanfastd-ro.new
  sed "s/$OLD/$NEW/g" /etc/leanfast/leanfastd-run-ro > /etc/leanfast/leanfastd-run-ro.new
  chmod 755 /etc/leanfast/leanfastd-ro.new /etc/leanfast/leanfastd-run-ro.new
  printf '/opt/leanfast/%s\n' "$NEW" > /srv/lts/leanfast_rel.new; chmod 644 /srv/lts/leanfast_rel.new
  install -o root -g root -m 755 /srv/lts/bin/lts-check /srv/lts/bin/lts-check.new   # (= the live lts-check)
  log "prepared (inactive)"; ;;
selftest)  # the release's own selftest (its own server, temporary socket and store; small files), low priority, capped
  systemd-run --wait --collect --quiet --pipe --uid=lf --gid=lf -p Nice=15 -p MemoryMax=8G -p MemorySwapMax=0 \
    -E LEANFAST_LOCAL=/var/lib/leanfast/config -E HOME=/var/lib/leanfast /opt/leanfast/$NEW/selftest.sh \
    && log "selftest passed" || { log "selftest FAILED"; exit 1; } ;;
switch)
  # lts-check guard: never switch with a staged lts-check that differs from the live one
  cmp -s /srv/lts/bin/lts-check.new /srv/lts/bin/lts-check || { log "REFUSED: staged lts-check.new differs from live /srv/lts/bin/lts-check"; exit 1; }
  for f in "${SW[@]}"; do [ -f "$f.new" ] || { echo "not prepared: $f.new"; exit 1; }; done
  t0=$(date +%s) since=0
  while :; do
    h=$(curl -s -m 5 localhost:8080/v1/health || true)
    # drain gate: switch at the first reading with at most 2
    # running, or after 10 min regardless. A check running across the restart is resent by the leanfast client
    # (connection broken -> sent again for up to client_wait_s 600 s; BROKEN_LIMIT 3), not faulted.
    r=$(jq -r .running <<< "$h" 2>/dev/null); [[ $r =~ ^[0-9]+$ ]] && (( r <= 2 )) && { log "drain gate: running $r"; break; }
    (( $(date +%s) - t0 > 600 )) && { log "drain gate: 10 min up, running ${r:-?}: switching (clients resend)"; break; }
    (( $(date +%s) - t0 > 10800 )) && { log "GAVE UP: no 20 s idle in 3 h; prepared, not switched"; exit 2; }
    sleep 10
  done
  rm -rf "$B"; mkdir -p "$B"
  for f in "${SW[@]}"; do cp -p "$f" "$B/${f//\//_}"; done
  trap 'log "switch failed: rolling back"; rollback' ERR
  for f in "${SW[@]}"; do mv -f "$f.new" "$f"; done
  systemctl restart leanfastd
  for _ in $(seq 60); do [ -S /run/leanfast/leanfastd.sock ] && sudo -n -u lf env LEANFAST_LOCAL=/etc/leanfast /opt/leanfast/$NEW/bin/leanfastd ping --config /etc/leanfast/$NEW/leanfast.json >/dev/null 2>&1 && break; sleep 2; done
  sudo -n -u lf env LEANFAST_LOCAL=/etc/leanfast /opt/leanfast/$NEW/bin/leanfastd ping --config /etc/leanfast/$NEW/leanfast.json >/dev/null
  # one real check through the new client and the live server, as lts-check runs it (user lts, the live socket)
  # cwd the Lake workspace, the file under work/c, LEAN_PATH of fcmain (the server, with
  # PrivateTmp, cannot take a check directory under the client /tmp: "cannot give the check thread its own working
  # directory")
  T=/srv/lts/state/work/c/swap-post-$$; install -d -o lts -g lts -m 700 "$T"; cp /opt/leanfast/$NEW/selftest/ok.lean "$T/"
  chown lts:lts "$T/ok.lean"; O=$(mktemp -d /root/swap-post.XXXXXX)
  rc=0; (cd /srv/lts/state/fcmain && sudo -n -u lts env -i PATH=/usr/bin:/bin HOME=/home/lts LEANFAST_NO_RETENTION=1 \
    LEANFAST_LOCAL=/var/lib/leanfast/config LEANFAST_SOCKET=/run/leanfast/leanfastd.sock LEAN_PATH="$(cat /srv/lts/lean_path_fcmain)" \
    timeout 300 /opt/leanfast/$NEW/bin/lean "$T/ok.lean" > "$O/out" 2> "$O/err") || rc=$?
  [[ $rc == "$(cat /opt/leanfast/$NEW/selftest/ok.code)" ]] && cmp -s "$O/out" /opt/leanfast/$NEW/selftest/ok.expected ||
    { log "post-switch check failed: exit $rc, stderr $(head -c 300 "$O/err")"; rm -rf "$T" "$O"; false; }
  rm -rf "$O"
  rm -rf "$T"
  log "switched to $NEW (drain gate) (backup $B)"; trap - ERR ;;
rollback) rollback ;;
*) echo "usage: prepare|selftest|switch|rollback"; exit 2;;
esac
