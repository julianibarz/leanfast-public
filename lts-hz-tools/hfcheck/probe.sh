#!/bin/bash
# probe.sh: HF Jobs probe for running Left to Solve checkers on HF (step 1 of hfcheck/PLAN.md). Read-only: it changes
# nothing outside the job's own filesystem, sends nothing anywhere but HEAD requests and HF downloads, prints ONE JSON
# object on stdout (progress on stderr), and never prints a secret (the HF token is read from $HF_TOKEN by python only).
#   PROBE_DOWNLOAD=0  network, sandbox, CPU and memory checks only (cpu-basic: 50 GB disk is too small for the inputs)
#   PROBE_DOWNLOAD=1  also time download + sha256 + extract of the prebuild inputs for main snapshot SHA from
#                     bucket Left-To-Solve/hz1-prebuild-in, path inputs/$SHA/ (7,600,238,055 bytes, 6 files);
#                     if the bucket is mounted read-only at /in (hf jobs run -v hf://buckets/...:/in:ro) it also times a
#                     copy from the mount.
set -uo pipefail
SHA=${PROBE_SHA:-420662172898a7b55d9279749c86ac2a14bfa924}
BUCKET=${PROBE_BUCKET:-Left-To-Solve/hz1-prebuild-in}
DL=${PROBE_DOWNLOAD:-0}
W=${PROBE_WORK:-/work}
[[ $SHA =~ ^[0-9a-f]{40}$ && $BUCKET =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ && $DL =~ ^[01]$ ]] || { echo '{"error":"bad PROBE_* value"}'; exit 2; }
declare -A J; ORDER=()
put() { J[$1]=$2; ORDER+=("$1"); }                     # value already JSON (number, true/false, null or quoted)
str() { local s=${2//\\/\\\\}; s=${s//\"/\\\"}; s=$(printf %s "$s" | tr -d '\000-\037' | cut -c1-300); put "$1" "\"$s\""; }
now() { date +%s.%N; }
dt() { awk -v a="$1" -v b="$2" 'BEGIN{printf "%.1f", b-a}'; }
log() { echo "[probe $(date -u +%TZ)] $*" >&2; }
emit() { local out="{" sep="" k; for k in "${ORDER[@]}"; do out+="$sep\"$k\":${J[$k]}"; sep=","; done; echo "$out}"; }
trap emit EXIT

str probe_version "1"; str sha "$SHA"; str bucket "$BUCKET"
str hf_job_id "${HF_JOB_ID:-}"; str hf_flavor "${HF_JOB_FLAVOR:-}"; str hf_env_cpu_cores "${CPU_CORES:-}"; str hf_env_memory "${MEMORY:-}"
put nproc "$(nproc 2>/dev/null || echo null)"
str cpu_model "$(grep -m1 'model name' /proc/cpuinfo 2>/dev/null | cut -d: -f2- | sed 's/^ *//')"
put meminfo_total_kb "$(awk '/^MemTotal/{print $2}' /proc/meminfo 2>/dev/null || echo null)"
if [ -r /sys/fs/cgroup/memory.max ]; then str cgroup_memory_max "$(cat /sys/fs/cgroup/memory.max)"; str cgroup_version "v2"
elif [ -r /sys/fs/cgroup/memory/memory.limit_in_bytes ]; then str cgroup_memory_max "$(cat /sys/fs/cgroup/memory/memory.limit_in_bytes)"; str cgroup_version "v1"
else put cgroup_memory_max null; fi
[ -r /sys/fs/cgroup/cpu.max ] && str cgroup_cpu_max "$(cat /sys/fs/cgroup/cpu.max)"
str kernel "$(uname -r)"; str os "$(. /etc/os-release 2>/dev/null; echo "${PRETTY_NAME:-?}")"
put disk_free_gb_work "$(mkdir -p "$W" && df -BG --output=avail "$W" | tail -1 | tr -dc 0-9 || echo null)"
str user_ns_max "$(cat /proc/sys/user/max_user_namespaces 2>/dev/null || echo '?')"
str apparmor_userns "$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null || echo '?')"
str uid "$(id -u)"

log "apt: curl, bubblewrap, zstd, python3"
t0=$(now); export DEBIAN_FRONTEND=noninteractive
if apt-get update -qq >/dev/null 2>&1 && apt-get install -y -qq --no-install-recommends ca-certificates curl bubblewrap zstd python3 python3-venv util-linux >/dev/null 2>&1
then put apt_ok true; else put apt_ok false; fi; put apt_s "$(dt "$t0" "$(now)")"

# outbound HTTPS (HEAD only)
for u in https://lefttosolve.com/ https://github.com/ https://huggingface.co/; do
  k=$(echo "$u" | sed 's#https://##; s#/.*##; s#[^a-z0-9]#_#g')
  if command -v curl >/dev/null; then
    r=$(curl -sI -o /dev/null -m 20 -w '%{http_code} %{time_total}' "$u" 2>/dev/null) || r="000 0"
    put "https_${k}_code" "${r%% *}"; put "https_${k}_s" "${r##* }"
  else put "https_${k}_code" null; fi
done

# sandbox: what lts-check needs (bwrap --unshare-all as root and as an unprivileged user) and plain user namespaces
id lts >/dev/null 2>&1 || useradd -m lts >/dev/null 2>&1
if command -v bwrap >/dev/null; then
  if bwrap --unshare-all --die-with-parent --new-session --ro-bind / / --tmpfs /tmp --dev /dev --proc /proc true 2>/tmp/bw.err; then put bwrap_root true; else put bwrap_root false; str bwrap_root_err "$(head -c 200 /tmp/bw.err)"; fi
  if su lts -s /bin/sh -c 'bwrap --unshare-all --die-with-parent --new-session --ro-bind / / --tmpfs /tmp --dev /dev --proc /proc true' 2>/tmp/bw2.err; then put bwrap_user true; else put bwrap_user false; str bwrap_user_err "$(head -c 200 /tmp/bw2.err)"; fi
else put bwrap_root null; put bwrap_user null; fi
if unshare -U true 2>/dev/null; then put unshare_U_root true; else put unshare_U_root false; fi
if su lts -s /bin/sh -c 'unshare -U true' 2>/dev/null; then put unshare_U_user true; else put unshare_U_user false; fi

if [ "$DL" = 1 ]; then
  mkdir -p "$W/in" "$W/root"
  log "download $BUCKET:inputs/$SHA/"
  t0=$(now)
  if python3 -m venv /opt/probe-hf >/dev/null 2>&1 && /opt/probe-hf/bin/pip install -q --only-binary=:all: 'huggingface_hub==2.8.0' >/dev/null 2>&1; then
    put pip_s "$(dt "$t0" "$(now)")"; t0=$(now)
    if /opt/probe-hf/bin/python -I - "$BUCKET" "$SHA" "$W/in" <<'PY' >&2
import os, sys
from huggingface_hub import HfApi
loc, sha, out = sys.argv[1:4]
api = HfApi(token=os.environ.get("HF_TOKEN") or None)
pre = f"inputs/{sha}/"
names = [e.path for e in api.list_bucket_tree(loc, prefix=pre, recursive=True)]
names = [n for n in names if "/" not in n[len(pre):]]
if not names: raise SystemExit("no files under " + pre)
api.download_bucket_files(loc, [(n, os.path.join(out, n[len(pre):])) for n in names], raise_on_missing_files=True)
print("downloaded", len(names), "files")
PY
    then put download_ok true; else put download_ok false; fi
    put download_s "$(dt "$t0" "$(now)")"
    put download_bytes "$(du -sb "$W/in" | cut -f1)"
  else put download_ok false; str download_err "venv/pip failed"; fi
  if [ -d /in ]; then
    log "copy from the mounted bucket /in"
    t0=$(now); mkdir -p "$W/mnt"
    if cp -r "/in/inputs/$SHA/." "$W/mnt/" 2>/dev/null; then put mount_copy_ok true; else put mount_copy_ok false; fi
    put mount_copy_s "$(dt "$t0" "$(now)")"; put mount_copy_bytes "$(du -sb "$W/mnt" | cut -f1)"
    [ "${J[download_ok]:-false}" = true ] || { rm -rf "$W/in"; mv "$W/mnt" "$W/in"; }
  fi
  if [ -f "$W/in/inputs.sha256" ]; then
    t0=$(now); if (cd "$W/in" && sha256sum -c --quiet inputs.sha256) >/dev/null 2>&1; then put sha256_ok true; else put sha256_ok false; fi
    put sha256_s "$(dt "$t0" "$(now)")"
    log "extract"
    t0=$(now); ok=true
    for t in "$W"/in/*.tar.zst; do zstd -dc -T0 "$t" | tar -x -C "$W/root" || ok=false; done
    put extract_ok "$ok"; put extract_s "$(dt "$t0" "$(now)")"; put extracted_bytes "$(du -sb "$W/root" | cut -f1)"
    put disk_free_gb_after "$(df -BG --output=avail "$W" | tail -1 | tr -dc 0-9)"
  else put sha256_ok null; fi
fi
log done
