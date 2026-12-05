#!/bin/bash
# Kernel-accept cache through the server: four files with the same two lemmas checked at once (they wait
# for one another's kernel checks), then four more (all hits). Every output and exit code must equal stock's.
#   tests/declcache_server.sh ROOT [WORKDIR]   ROOT/bin holds leanfastd and leanfast (linux/build-server.sh;
#                                              run it once per link mode: LF_STATIC_LEAN=1 and not)
#   DC=0 turns the cache off (the same files must still equal stock); DECIDE=1 turns the `decide` cache on.
set -u
R=$1; D=${2:-$(mktemp -d)}; T=${LEAN_SYSROOT:-/home/claude/tc/lean-4.33.1-linux}
mkdir -p "$D/run" "$D/f"; rm -rf "$D/store"
cat > "$D/cfg.json" <<EOT
{"socket": "$D/run/dc.sock", "socket_mode": "600", "spool": "$D/run/spool", "transport": "auto",
 "store": "$D/store", "store_cap_gb": 5, "store_floor_gb": 1, "store_max_age_days": 7, "capacity_file": null,
 "stock_lean": "$T/bin/lean", "toolchain_id": "lean-4.33.1-819816b2", "deps_fingerprint": "none",
 "engine": "embedded", "concurrency": 4, "thread_budget": 4, "warm_headers": 0,
 "memory_soft_gb": 7, "memory_hard_gb": 9, "memory_abort_gb": 10, "memory_check_gb": 2,
 "memory_victim_answer": "killed", "memory_kill_wait_s": 1, "quarantine_hours": 0, "niceness": 10,
 "audit_fraction": 0}
EOT
LEANFAST_DECL_CACHE=${DC:-1} LEANFAST_DECIDE_CACHE=${DECIDE:-0} LEAN_SYSROOT=$T nohup nice -n 10 "$R/bin/leanfastd" serve --config "$D/cfg.json" > "$D/server.log" 2>&1 &
sleep 4
for w in 1 2; do
  pids=""
  for i in 1 2 3 4; do
    n=w${w}_$i
    cat > "$D/f/$n.lean" <<EOT
def work (n : Nat) : Nat := (List.range n).foldl (· + ·) 0
theorem t_$n : work 2000 = 1999000 := by decide +kernel
theorem u_$n : work 1800 = 1619100 := by decide +kernel
theorem v_$n : work 60 = 1770 := by decide
EOT
    (LEANFAST_CONFIG=$D/cfg.json "$R/bin/leanfast" "$D/f/$n.lean" > "$D/f/$n.out" 2>&1; echo $? > "$D/f/$n.code") &
    pids="$pids $!"
  done
  wait $pids
done
bad=0
for f in "$D"/f/*.lean; do
  b=${f%.lean}; "$T/bin/lean" "$f" > "$b.stock" 2>&1; echo $? > "$b.scode"
  if ! cmp -s "$b.out" "$b.stock" || ! cmp -s "$b.code" "$b.scode"; then bad=$((bad+1)); echo "DIFF $f"; fi
done
python3 - "$D" <<'EOT'
import json, glob, sys
for p in glob.glob(sys.argv[1] + "/store/verdicts/*.jsonl"):
    for l in open(p):
        d = json.loads(l); s = d["stats"]
        print(d["file"].rsplit("/", 1)[1], "ms", round(d["ms"]), {k: s.get(k) for k in ("declHits", "declMisses", "declSavedMs", "declWaitMs", "decideHits", "decideMisses", "decideSavedMs")})
EOT
"$R/bin/leanfastd" shutdown --socket "$D/run/dc.sock" > /dev/null; sleep 2
echo "differences from stock: $bad of 8"
[ $bad = 0 ]
