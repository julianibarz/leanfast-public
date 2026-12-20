#!/usr/bin/env bash
# preflight.sh: read-only checks of a machine BEFORE install.sh base. Changes nothing. Exit 0 = every hard check passed.
#   sudo bash preflight.sh
# Hard checks: x86-64, Ubuntu 24.04 or 26.04, systemd, >= 32 GB RAM, no active swap, >= 150 GB free on /, unprivileged
# user namespaces usable (bubblewrap sandboxes), cgroup v2. Then prints the sizing this kit suggests (README "Sizing").
set -uo pipefail; fail=0
ok() { echo "ok    $*"; }; bad() { echo "FAIL  $*"; fail=1; }; note() { echo "note  $*"; }
[[ $(uname -m) == x86_64 ]] && ok "x86-64" || bad "architecture $(uname -m): the leanfast releases are x86-64 Linux only"
. /etc/os-release 2>/dev/null; [[ ${ID:-} == ubuntu && ${VERSION_ID:-} =~ ^(24\.04|26\.04)$ ]] && ok "Ubuntu $VERSION_ID" || bad "OS ${PRETTY_NAME:-unknown}: Ubuntu 24.04/26.04 expected"
[[ $(ps -p 1 -o comm= 2>/dev/null) == systemd ]] && ok "systemd is PID 1" || bad "systemd is not PID 1 (containers without systemd are not supported)"
mem_gb=$(awk '/MemTotal/ {printf "%d", $2/1048576}' /proc/meminfo); cores=$(nproc)
(( mem_gb >= 30 )) && ok "memory ${mem_gb} GB" || bad "memory ${mem_gb} GB: at least 32 GB"
[[ -z $(swapon --noheadings 2>/dev/null) ]] && ok "no active swap" || bad "swap is on: the memory limits assume no swap (swapoff -a, remove it from fstab)"
free_gb=$(df -BG --output=avail / | tail -1 | tr -dc 0-9); (( free_gb >= 150 )) && ok "free on / ${free_gb} GB" || bad "free on / ${free_gb} GB: at least 150 GB (on hz1 12-18: /mnt/oma 11 GB, OMA history 54 GB, one snapshot 22 GB)"
[[ -f /sys/fs/cgroup/cgroup.controllers ]] && ok "cgroup v2" || bad "cgroup v2 not mounted"
uc=$(sysctl -n kernel.apparmor_restrict_unprivileged_userns 2>/dev/null || echo 0)
mx=$(sysctl -n user.max_user_namespaces 2>/dev/null || echo 0)
(( mx > 0 )) && ok "user namespaces allowed (max $mx)" || bad "user.max_user_namespaces = 0: bubblewrap cannot sandbox checks"
(( uc == 0 )) && ok "AppArmor does not restrict unprivileged user namespaces" || note "kernel.apparmor_restrict_unprivileged_userns=1: install.sh base installs files/etc/sysctl.d/99-bwrap.conf for this"
note "cores $cores, memory ${mem_gb} GB: see README.md, Sizing, for LTS_WORKERS, leanfastd concurrency and memory limits"
(( fail == 0 )) && echo "preflight passed" || echo "preflight FAILED"; exit $fail
