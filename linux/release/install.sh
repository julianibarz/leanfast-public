#!/bin/bash
# Sets this release up on this machine, outside the release directory (which stays read-only):
# ${LEANFAST_LOCAL:-~/.config/leanfast}/VERSION/ gets
#   toolchain      a link to the Lean toolchain (bin/leanfastd loads libleanshared from there)
#   leanfast.json  the configuration, from etc/leanfast.json.template (the client finds it there)
#   env            the state directory, for bin/leanfastd-run
#
#   install.sh [--toolchain DIR] [--state DIR] [--bug-dir DIR] [--deps-fingerprint ID]
#              [--failover SOCKET]... [--share F] [--concurrency N] [--thread-budget N]
#              [--memory-idle-gb G] [--memory-soft-gb G] [--memory-hard-gb G] [--memory-abort-gb G]
#              [--memory-check-gb G] [--memory-solo-gb G] [--force]
#
#   --toolchain          Lean 4.33.1 (default: elan's leanprover--lean4---v4.33.1); it must be the very
#                        build the release was made against (etc/toolchain.sha256)
#   --state              socket, spool, result store and log (default ~/lefttosolve/leanfast/VERSION)
#   --bug-dir            where answers without a verdict file their bug bundles
#                        (default ~/lefttosolve/coord/leanfast/bugs; "none": off)
#   --deps-fingerprint   names the Mathlib build that checked files import (default mathlib-0df444a360);
#                        change it whenever that build changes
#   --failover           the socket of another leanfast server (the previous release), tried in order
#   --share F            the fraction of this machine the server may use (0 < F <= 1, default 1): of its
#                        CPUs and of its memory, when other load runs beside it
#   --concurrency N, --thread-budget N   checks at once and Lean threads in all (default: the online
#                        CPUs times F, at most 64)
#   --memory-idle-gb, --memory-soft-gb, --memory-hard-gb, --memory-abort-gb   the server's memory limits
#                        (default: 30, 40, 48 and 56 sixty-fourths of the machine's memory times F, as on
#                        the 64 GB gate box)
#   --memory-check-gb    the shared lane's limit per check, by what it holds (default "auto": the larger of
#                        min(0.4 of the machine's memory times F, 0.6 of the soft limit) and 0.6 of the
#                        machine's memory less the server's idle footprint: about 36 on the gate box;
#                        0: off). A check over it runs again alone, in the solo lane
#   --memory-solo-gb     the solo lane's limit (default "auto": the abort limit, else the hard one, less
#                        what the server holds idle, as measured; 0: off). Alone over it a check is the
#                        culprit: 137 "killed: memory, N GB, culprit", quarantined, with a bug bundle
#   --force              write leanfast.json again, accept another toolchain build
set -euo pipefail
REL="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"
VERSION=$(cat "$REL/VERSION")
LOCAL=${LEANFAST_LOCAL:-$HOME/.config/leanfast}/$VERSION
TC=$HOME/.elan/toolchains/leanprover--lean4---v4.33.1
STATE=$HOME/lefttosolve/leanfast/$VERSION
BUGS=$HOME/lefttosolve/coord/leanfast/bugs
DEPS=mathlib-0df444a360
FAILOVER=()
FORCE=0
SHARE=1 CONC= TB= M_IDLE= M_SOFT= M_HARD= M_ABORT= M_CHECK=auto M_SOLO=auto
usage() {
  echo "usage: $0 [--toolchain DIR] [--state DIR] [--bug-dir DIR|none] [--deps-fingerprint ID] [--failover SOCKET]..." >&2
  echo "       [--share F] [--concurrency N] [--thread-budget N] [--memory-idle-gb G] [--memory-soft-gb G]" >&2
  echo "       [--memory-hard-gb G] [--memory-abort-gb G] [--memory-check-gb G] [--memory-solo-gb G|auto] [--force]" >&2
  exit 64
}
while [ $# -gt 0 ]; do
  case "$1" in
    --toolchain) TC=${2:?}; shift 2;;
    --state) STATE=${2:?}; shift 2;;
    --bug-dir) BUGS=${2:?}; shift 2;;
    --deps-fingerprint) DEPS=${2:?}; shift 2;;
    --failover) FAILOVER+=("${2:?}"); shift 2;;
    --share) SHARE=${2:?}; shift 2;;
    --concurrency) CONC=${2:?}; shift 2;;
    --thread-budget) TB=${2:?}; shift 2;;
    --memory-idle-gb) M_IDLE=${2:?}; shift 2;;
    --memory-soft-gb) M_SOFT=${2:?}; shift 2;;
    --memory-hard-gb) M_HARD=${2:?}; shift 2;;
    --memory-abort-gb) M_ABORT=${2:?}; shift 2;;
    --memory-check-gb) M_CHECK=${2:?}; shift 2;;
    --memory-solo-gb) M_SOLO=${2:?}; shift 2;;
    --force) FORCE=1; shift;;
    *) usage;;
  esac
done
[ -f "$TC/lib/lean/libleanshared.so" ] && [ -x "$TC/bin/lean" ] || { echo "no Lean toolchain at $TC" >&2; exit 1; }
TC=$(cd "$TC" && pwd -P)
if [ "$(sha256sum "$TC/lib/lean/libleanshared.so" | cut -d' ' -f1)" != "$(cat "$REL/etc/toolchain.sha256")" ]; then
  echo "$TC/lib/lean/libleanshared.so is not the build this release was made against" >&2
  [ $FORCE = 1 ] || exit 1
  echo "(--force: going on)" >&2
fi
case "$DEPS" in *[!A-Za-z0-9._-]*|'') echo "bad --deps-fingerprint: $DEPS" >&2; exit 64;; esac

# The machine's size. Memory: MemTotal rounded up to whole 4 GiB (what the kernel keeps for itself is
# not counted against the machine: 62.8 GiB of a 64 GB box gives 64), the limits in the gate's ratios.
number() { [[ $2 =~ ^[0-9]+([.][0-9]+)?$ ]] || { echo "$1 needs a number: $2" >&2; exit 64; }; }
number --share "$SHARE"
awk -v f="$SHARE" 'BEGIN { exit !(f > 0 && f <= 1) }' || { echo "--share must be in (0, 1]: $SHARE" >&2; exit 64; }
CPUS=$(getconf _NPROCESSORS_ONLN)
MEM_KB=$(sed -n 's/^MemTotal: *\([0-9]*\) kB/\1/p' /proc/meminfo)
MEM_GB=$(( (MEM_KB + 4194303) / 4194304 * 4 ))
gb() { awk -v m="$MEM_GB" -v f="$SHARE" -v n="$1" 'BEGIN { v = int(m * f * n / 64 * 10) / 10; print (v == int(v)) ? int(v) : v }'; }
: "${CONC:=$(awk -v c="$CPUS" -v f="$SHARE" 'BEGIN { n = int(c * f); if (n < 1) n = 1; if (n > 64) n = 64; print n }')}"
: "${TB:=$CONC}"
: "${M_IDLE:=$(gb 30)}" "${M_SOFT:=$(gb 40)}" "${M_HARD:=$(gb 48)}" "${M_ABORT:=$(gb 56)}"
# the shared lane per check: "auto", the server's (`Config::check_limit`, with its measured idle footprint)
for v in "--concurrency $CONC" "--thread-budget $TB"; do
  [[ ${v#* } =~ ^[1-9][0-9]*$ ]] || { echo "${v% *} needs a whole number of at least 1: ${v#* }" >&2; exit 64; }
done
for v in "--memory-idle-gb $M_IDLE" "--memory-soft-gb $M_SOFT" "--memory-hard-gb $M_HARD" "--memory-abort-gb $M_ABORT"; do
  number "${v% *}" "${v#* }"
done
if [ "$M_CHECK" = auto ]; then CHECKJ='"auto"'; else number --memory-check-gb "$M_CHECK"; CHECKJ=$M_CHECK; fi
if [ "$M_SOLO" = auto ]; then SOLOJ='"auto"'; else number --memory-solo-gb "$M_SOLO"; SOLOJ=$M_SOLO; fi
awk -v i="$M_IDLE" -v s="$M_SOFT" -v h="$M_HARD" -v a="$M_ABORT" 'BEGIN { exit !(s > 0 && s < h && (a == 0 || h < a) && i <= s) }' ||
  { echo "the memory limits must be idle <= soft < hard < abort (abort 0: off): $M_IDLE $M_SOFT $M_HARD $M_ABORT" >&2; exit 64; }
echo "sizing: $CPUS CPUs, ${MEM_GB} GB (MemTotal ${MEM_KB} kB), share $SHARE: concurrency $CONC, thread_budget $TB," \
  "memory idle $M_IDLE / soft $M_SOFT / hard $M_HARD / abort $M_ABORT GB, per check: shared lane $M_CHECK$([ "$M_CHECK" = auto ] && echo " (the larger of min(0.4 x MEM x F, 0.6 x soft) and 0.6 x MEM x F less the idle footprint)" || echo " GB")," \
  "solo lane $M_SOLO$([ "$M_SOLO" = auto ] && echo " (abort less the idle footprint)" || echo " GB")"
mkdir -p "$LOCAL" "$STATE"
STATE=$(cd "$STATE" && pwd -P)
if [ "$BUGS" = none ]; then BUGJ=null; else mkdir -p "$BUGS"; BUGS=$(cd "$BUGS" && pwd -P); BUGJ="\"$BUGS\""; fi
FJ=""
for f in "${FAILOVER[@]+"${FAILOVER[@]}"}"; do FJ="$FJ${FJ:+, }\"$f\""; done
for p in "$STATE" "$TC" "$BUGS" "${FAILOVER[@]+"${FAILOVER[@]}"}"; do
  case "$p" in *[\"\\\|\&]*) echo "paths with \" \\ | or & are not supported: $p" >&2; exit 64;; esac
done
ln -sfn "$TC" "$LOCAL/toolchain"
CFG=$LOCAL/leanfast.json
if [ -e "$CFG" ] && [ $FORCE = 0 ]; then
  echo "keeping $CFG (--force writes it again, with the sizing above)"
else
  sed -e "s|@STATE@|$STATE|g" -e "s|@TOOLCHAIN@|$TC|g" -e "s|@DEPS_FINGERPRINT@|$DEPS|g" \
    -e "s|\"@BUG_DIR@\"|$BUGJ|" -e "s|\"@FAILOVER@\"|$FJ|" \
    -e "s|\"@CONCURRENCY@\"|$CONC|" -e "s|\"@THREAD_BUDGET@\"|$TB|" -e "s|\"@MEMORY_IDLE_GB@\"|$M_IDLE|" \
    -e "s|\"@MEMORY_SOFT_GB@\"|$M_SOFT|" -e "s|\"@MEMORY_HARD_GB@\"|$M_HARD|" -e "s|\"@MEMORY_ABORT_GB@\"|$M_ABORT|" \
    -e "s|\"@MEMORY_CHECK_GB@\"|$CHECKJ|" -e "s|\"@MEMORY_SOLO_GB@\"|$SOLOJ|" "$REL/etc/leanfast.json.template" > "$CFG.new"
  ! grep -q '"@[A-Z_]*@"' "$CFG.new" || { echo "a placeholder is left in $CFG.new" >&2; exit 1; }
  mv -f "$CFG.new" "$CFG"
  echo "wrote $CFG"
fi
printf 'LF_STATE=%q\n' "$STATE" > "$LOCAL/env"
"$REL/bin/leanfastd" version || { echo "bin/leanfastd does not start here" >&2; exit 1; }
echo "installed $VERSION for this machine in $LOCAL: toolchain $TC, state $STATE, bugs $BUGS"
echo "next: $REL/selftest.sh, then: nohup $REL/bin/leanfastd-run >/dev/null 2>&1 &"
