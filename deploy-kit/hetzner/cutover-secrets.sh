#!/usr/bin/env bash
# Mac, at cutover: move the gateway's state from lts-check-1 to the new box and leave lts-check-1's gateway stopped.
#   TSSH="ssh -i KEY" bash cutover-secrets.sh <target-ip> [ssh-user]      (then CUTOVER.md steps 6-8)
# Waits for 0 running + 0 queued for 20 s on lts-check-1 (up to 45 min), stops lts-api there (clients get 502 until
# LEANFAST_URL moves), then streams keys.json, audit.key and a consistent copy of lts.db from prod's sudo tar straight
# into the target's sudo tar: the bytes pass through this Mac's pipe only, never a file here, never a command line.
# On the target: lts-api is stopped, the files go in place (ltsapi 600 / lts 600), lts-api starts, health is checked.
set -euo pipefail
T=${1:?target ip}; U=${2:-swarm}; SRC=${SRC:-lts-check-1}; TSSH=${TSSH:-ssh}
h() { ssh $SRC 'curl -s -m 5 localhost:8080/v1/health' | python3 -c 'import json,sys;d=json.load(sys.stdin);print(d["running"],d["queued"])'; }
t0=$(date +%s); since=0
while :; do r=$(h || echo "x x"); if [ "$r" = "0 0" ]; then (( since )) || since=$(date +%s); (( $(date +%s) - since >= 20 )) && break; else since=0; fi
  (( $(date +%s) - t0 > 2700 )) && { echo "no 20 s quiet gap in 45 min; nothing changed"; exit 2; }; sleep 5; done
echo "quiet at $(date -u +%T)Z: stopping lts-api on $SRC"
ssh $SRC 'sudo systemctl stop lts-api && sudo rm -rf /tmp/lts-cut && sudo install -d -m 700 /tmp/lts-cut && sudo sqlite3 /srv/lts/api/lts.db ".backup /tmp/lts-cut/lts.db" && sudo cp -a /srv/lts/api/keys.json /tmp/lts-cut/keys.json && sudo cp -a /srv/lts/state/audit.key /tmp/lts-cut/audit.key'
$TSSH $U@$T 'sudo systemctl stop lts-api'
ssh $SRC 'sudo tar -C /tmp/lts-cut -cf - keys.json audit.key lts.db' | $TSSH $U@$T 'set -e; sudo rm -rf /tmp/lts-in; sudo install -d -m 700 /tmp/lts-in; sudo tar -C /tmp/lts-in -xf -
  sudo install -o ltsapi -g ltsapi -m 600 /tmp/lts-in/keys.json /srv/lts/api/keys.json
  sudo install -o lts -g lts -m 600 /tmp/lts-in/audit.key /srv/lts/state/audit.key
  sudo rm -f /srv/lts/api/lts.db-wal /srv/lts/api/lts.db-shm; sudo install -o ltsapi -g ltsapi -m 644 /tmp/lts-in/lts.db /srv/lts/api/lts.db
  sudo rm -rf /tmp/lts-in; sudo systemctl start lts-api; sleep 3; curl -s -m 5 localhost:8080/v1/health; echo'
ssh $SRC 'sudo rm -rf /tmp/lts-cut'
echo "moved at $(date -u +%T)Z. lts-check-1's lts-api stays STOPPED (do not start it again: two gateways with the same keys and history would split the job log)."
