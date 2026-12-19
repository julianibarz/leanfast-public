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

str probe_version "2"; str sha "$SHA"; str bucket "$BUCKET"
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

# sandbox without user namespaces: Landlock ABI + a real FS restriction, seccomp (socket() EPERM unless AF_UNIX), uid drop
if command -v python3 >/dev/null; then
  cat > /tmp/sbx_probe.py <<'SBX'
# sbx_probe.py: can a sandbox without user namespaces work here? Prints one JSON object. Read-only, x86_64 Linux.
# landlock_abi: ABI version (444 + LANDLOCK_CREATE_RULESET_VERSION) or -errno; landlock_fs_works: a child restricted to
# reading /usr only can read /usr/bin/env but not /etc/hostname; seccomp_works: a child with NO_NEW_PRIVS + a BPF filter
# (socket() fails with EPERM unless AF_UNIX) gets EPERM for AF_INET and a socket for AF_UNIX; setuid_ok: root can drop to
# uid 65534 in a child and then cannot read a root 0400 file.
import ctypes, json, os, socket, struct, tempfile
libc = ctypes.CDLL(None, use_errno=True)
libc.syscall.restype = ctypes.c_long
out = {}
def child(fn):
    r, w = os.pipe(); pid = os.fork()
    if pid == 0:
        os.close(r)
        try: v = fn()
        except Exception as e: v = "exc:" + type(e).__name__ + ":" + str(e)[:80]
        os.write(w, json.dumps(v).encode()); os._exit(0)
    os.close(w); data = os.read(r, 4096); os.waitpid(pid, 0)
    return json.loads(data) if data else "child died"
v = libc.syscall(444, None, 0, 1)
out["landlock_abi"] = v if v >= 0 else -ctypes.get_errno()
def ll():
    READ_FILE, READ_DIR = 1 << 2, 1 << 3
    attr = struct.pack("Q", READ_FILE | READ_DIR)
    fd = libc.syscall(444, attr, len(attr), 0)
    if fd < 0: return "create errno %d" % ctypes.get_errno()
    pfd = os.open("/usr", os.O_PATH | os.O_DIRECTORY)
    rule = struct.pack("=Qi", READ_FILE | READ_DIR, pfd)
    if libc.syscall(445, fd, 1, rule, 0) < 0: return "add errno %d" % ctypes.get_errno()
    if libc.prctl(38, 1, 0, 0, 0) != 0: return "nnp errno %d" % ctypes.get_errno()
    if libc.syscall(446, fd, 0) < 0: return "restrict errno %d" % ctypes.get_errno()
    ok_in = os.path.exists("/usr/bin/env") and len(open("/usr/bin/env", "rb").read(4)) == 4
    try: open("/etc/hostname").read(); blocked = False
    except PermissionError: blocked = True
    return ok_in and blocked
out["landlock_fs_works"] = child(ll) if out["landlock_abi"] > 0 else None
def sc():
    f = [(0x20,0,0,4),(0x15,0,5,0xc000003e),(0x20,0,0,0),(0x15,0,3,41),(0x20,0,0,16),(0x15,1,0,1),(0x06,0,0,0x00050001),(0x06,0,0,0x7fff0000)]
    buf = b"".join(struct.pack("=HBBI", *x) for x in f)
    arr = ctypes.create_string_buffer(buf, len(buf))
    class Prog(ctypes.Structure): _fields_ = [("len", ctypes.c_ushort), ("filter", ctypes.c_void_p)]
    p = Prog(len(f), ctypes.addressof(arr))
    if libc.prctl(38, 1, 0, 0, 0) != 0: return "nnp errno %d" % ctypes.get_errno()
    if libc.prctl(22, 2, ctypes.byref(p), 0, 0) != 0: return "seccomp errno %d" % ctypes.get_errno()
    try: socket.socket(socket.AF_INET, socket.SOCK_STREAM); inet_blocked = False
    except PermissionError: inet_blocked = True
    socket.socket(socket.AF_UNIX, socket.SOCK_STREAM).close()
    return inet_blocked
out["seccomp_works"] = child(sc)
if os.getuid() == 0:
    d = tempfile.mkdtemp(); p = os.path.join(d, "s"); open(p, "w").write("x"); os.chmod(p, 0o400); os.chmod(d, 0o755)
    def su():
        os.setgroups([]); os.setresgid(65534, 65534, 65534); os.setresuid(65534, 65534, 65534)
        try: open(p).read(); return False
        except PermissionError: return True
    out["setuid_ok"] = child(su); os.unlink(p); os.rmdir(d)
else: out["setuid_ok"] = None
print(json.dumps(out))
SBX
  sbx=$(python3 -I /tmp/sbx_probe.py 2>/dev/null) || sbx=""
  if [ -n "$sbx" ]; then for k in landlock_abi landlock_fs_works seccomp_works setuid_ok; do
    v=$(printf %s "$sbx" | python3 -I -c "import json,sys; print(json.dumps(json.load(sys.stdin).get('$k')))"); put "$k" "$v"; done
  else put landlock_abi null; fi
fi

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
