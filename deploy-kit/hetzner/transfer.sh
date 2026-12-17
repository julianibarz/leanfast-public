#!/usr/bin/env bash
# Mac: copy lts-check-1's data straight to the new box over ssh, with a key that exists only for this copy.
#   bash transfer.sh <target-ip> [ssh-user]        (user default swarm; needs sudo there; install.sh base already run)
# 1 makes a temporary ed25519 key in lts-check-1's /root/.ssh, 2 puts its public half on the target, locked to
# lts-check-1's address (from=..., restrict), 3 rsyncs at the lowest CPU/IO priority on prod, 4 removes the key on both
# ends, whatever happened. Copied: /mnt/oma (toolchain + formal-conjectures + Mathlib build, 11 GB), /srv/lts/oma.git
# (17 GB), /srv/lts/state (prebuilt workspace 39 GB + the current snapshot, hard links kept; not audit.key, work/,
# fcwant/, old legacy dirs). NOT copied: keys.json, lts.db, audit.key (CUTOVER.md step 5, over ssh stdin).
# Rerunnable: rsync sends only what changed (run it again right before cutover to pick up new snapshots).
set -euo pipefail
T=${1:?target ip}; U=${2:-swarm}; SRC=${SRC:-lts-check-1}; TSSH=${TSSH:-ssh}   # TSSH: how the Mac reaches the target
K=/root/.ssh/lts-migrate; L=$(cd "$(dirname "$0")" && pwd)/transfer.$(date -u +%Y%m%dT%H%M%SZ).log
PROD_IP=$(ssh $SRC 'curl -s -m 5 -H "Metadata-Flavor: Google" http://metadata.google.internal/computeMetadata/v1/instance/network-interfaces/0/access-configs/0/external-ip')
echo "prod address $PROD_IP; log $L"
cleanup() { $TSSH $U@$T "sed -i '/lts-migrate-temporary/d' ~/.ssh/authorized_keys" || echo "WARNING: remove the lts-migrate-temporary line from $U@$T:~/.ssh/authorized_keys by hand"
            ssh $SRC "sudo rm -f $K $K.pub" || echo "WARNING: remove $K on $SRC by hand"; echo "temporary key removed on both ends"; }
trap cleanup EXIT
ssh $SRC "sudo test -f $K || sudo ssh-keygen -q -t ed25519 -N '' -C lts-migrate-temporary -f $K"
PUB=$(ssh $SRC "sudo cat $K.pub")
printf 'from="%s",restrict %s\n' "$PROD_IP" "$PUB" | $TSSH $U@$T 'cat >> ~/.ssh/authorized_keys'
R="sudo nice -n 19 ionice -c3 rsync -aH --delete --info=stats1,progress2 --rsync-path='sudo rsync' -e 'ssh -i $K -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=/root/.ssh/lts-migrate-known'"
run() { echo "== $1  $(date -u +%T)Z" | tee -a $L; t=$(date +%s); rc=0
        ssh $SRC "$R $2" > >(tr '\r' '\n' | grep -E 'sent .* bytes|speedup|rsync error|vanished' | tee -a $L) 2>&1 || rc=$?
        # 24 = files vanished while copying (lts-fcsync retires old snapshots): fine, the next run catches up
        [ $rc = 0 ] || [ $rc = 24 ] || { echo "rsync failed rc=$rc" | tee -a $L; exit $rc; }
        echo "   $(( $(date +%s) - t )) s (rc $rc)" | tee -a $L; }
run "/mnt/oma"        "/mnt/oma/ $U@$T:/mnt/oma/"
run "/srv/lts/oma.git" "/srv/lts/oma.git/ $U@$T:/srv/lts/oma.git/"
run "/srv/lts/state"  "--exclude=/audit.key --exclude='/work/*' --exclude='/fcwant/*' --exclude='/omamain.legacy.*' /srv/lts/state/ $U@$T:/srv/lts/state/"
ssh $SRC "sudo rm -f /root/.ssh/lts-migrate-known"
echo "done $(date -u +%T)Z" | tee -a $L
