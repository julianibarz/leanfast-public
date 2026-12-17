# Sourced by start.sh (and tests/guards-test.sh). Fail-closed checks before the Space serves.
# LTS_GUARD_* variables point at fake /proc and cgroup files in the tests only.

# own_cgroup: this process's cgroup v2 directory (with cgroupns=host /sys/fs/cgroup is the host's root, not ours)
own_cgroup() {
  local p; p=$(awk -F: '$1 == "0" {print $3; exit}' "${LTS_GUARD_SELFCG:-/proc/self/cgroup}" 2>/dev/null)
  echo "${LTS_GUARD_CGROOT:-/sys/fs/cgroup}${p%/}"
}

# swap_guard: submitted text sits in the memory of lts-check, lake, lean and leanfastd; production ran `swapoff -a`
# and MemorySwapMax=0. Here: serve only if no swap device is active, or this container's cgroup may not swap
# (cgroup v2 memory.swap.max = 0). Anything else, or an unreadable answer, refuses.
swap_guard() {
  local swaps=${LTS_GUARD_SWAPS:-/proc/swaps} cg=${LTS_GUARD_CGROUP:-$(own_cgroup)} n max
  [ -r "$swaps" ] || { echo "cannot read $swaps"; return 1; }
  n=$(awk 'NR > 1 && NF' "$swaps" | wc -l)
  (( n == 0 )) && { echo "no swap device"; return 0; }
  if [ -r "$cg/memory.swap.max" ]; then
    max=$(cat "$cg/memory.swap.max")
    [ "$max" = 0 ] && { echo "$n swap device(s), but this cgroup's memory.swap.max is 0"; return 0; }
    echo "$n swap device(s) and memory.swap.max=$max"; return 1
  fi
  echo "$n swap device(s) and no cgroup v2 memory.swap.max to forbid swapping"; return 1
}

# sandbox_guard: the namespaces lts-check's bwrap calls and leanfastd's sandbox need. No fallback: without them
# compile-time code of a checked file could read the API keys, the audit key and other jobs.
sandbox_guard() {
  local bw=${LTS_GUARD_BWRAP:-bwrap}
  "$bw" --unshare-all --die-with-parent --new-session --ro-bind / / --tmpfs /tmp --dev /dev --proc /proc true
}
