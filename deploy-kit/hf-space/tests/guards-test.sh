#!/bin/bash
# bash tests/guards-test.sh : the fail-closed start guards (guards.sh) on fake /proc/swaps, cgroup and bwrap.
set -u; H=$(cd "$(dirname "$0")/.." && pwd); . "$H/rootfs/opt/lts-space/guards.sh"
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT; fail=0
ok() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1 (want $2, got $3)"; fail=1; fi; }
hdr='Filename				Type		Size		Used		Priority'
sw() { printf '%s\n' "$hdr" "$@" > "$T/swaps"; }
mkdir -p "$T/cg" "$T/cg1"; export LTS_GUARD_SWAPS=$T/swaps
sw;                                                    LTS_GUARD_CGROUP=$T/cg1 swap_guard >/dev/null; ok "no swap device: serve" 0 $?
sw '/swapfile file 8388604 0 -2'; echo 0 > "$T/cg/memory.swap.max"
LTS_GUARD_CGROUP=$T/cg swap_guard >/dev/null;  ok "swap + memory.swap.max=0: serve" 0 $?
echo max > "$T/cg/memory.swap.max"; LTS_GUARD_CGROUP=$T/cg swap_guard >/dev/null; ok "swap + memory.swap.max=max: refuse" 1 $?
echo 1048576 > "$T/cg/memory.swap.max"; LTS_GUARD_CGROUP=$T/cg swap_guard >/dev/null; ok "swap + memory.swap.max>0: refuse" 1 $?
LTS_GUARD_CGROUP=$T/cg1 swap_guard >/dev/null;  ok "swap + no cgroup v2 file: refuse" 1 $?
LTS_GUARD_SWAPS=$T/missing swap_guard >/dev/null; ok "unreadable /proc/swaps: refuse" 1 $?
printf '#!/bin/sh\nexit 1\n' > "$T/nobw"; printf '#!/bin/sh\nexit 0\n' > "$T/bw"; chmod +x "$T/nobw" "$T/bw"
LTS_GUARD_BWRAP=$T/nobw sandbox_guard;  ok "bwrap fails: refuse" 1 $?
LTS_GUARD_BWRAP=$T/bw sandbox_guard;    ok "bwrap works: serve" 0 $?
printf '0::/\n' > "$T/selfcg"; ok "own cgroup, private cgroupns" "$T/root" "$(LTS_GUARD_SELFCG=$T/selfcg LTS_GUARD_CGROOT=$T/root own_cgroup)"
printf '0::/system.slice/docker-1.scope\n' > "$T/selfcg"; ok "own cgroup, cgroupns=host" "$T/root/system.slice/docker-1.scope" "$(LTS_GUARD_SELFCG=$T/selfcg LTS_GUARD_CGROOT=$T/root own_cgroup)"
mkdir -p "$T/root/system.slice/docker-1.scope"; echo 0 > "$T/root/system.slice/docker-1.scope/memory.swap.max"; sw '/swapfile file 8388604 0 -2'
LTS_GUARD_SELFCG=$T/selfcg LTS_GUARD_CGROOT=$T/root swap_guard >/dev/null; ok "swap guard reads the container's own cgroup" 0 $?
S=$H/rootfs/opt/lts-space/start.sh
grep -qE 'ALLOW_NO_SANDBOX|nosandbox|KEEP_KEYS|rm -f "\$LTS_KEYS"' "$S"; ok "start.sh has no unsandboxed mode" 1 $?
[ ! -e "$H/rootfs/opt/lts-space/nosandbox" ]; ok "no nosandbox shim in the image" 0 $?
grep -q 'sandbox_guard 2>/tmp/bwrap-probe.err ||' "$S" && grep -q 'why=$(swap_guard) || die' "$S"; ok "start.sh dies on either guard" 0 $?
exit $fail
