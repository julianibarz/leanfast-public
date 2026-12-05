#!/usr/bin/env python3
"""For linux/make-release.sh: the per-file manifest of a laid-out release (manifest.json), or with --top
the swarm's release.json that points at a published one."""
import argparse, datetime, hashlib, json, os, re, subprocess, sys

ap = argparse.ArgumentParser()
ap.add_argument("dir")
ap.add_argument("--top", action="store_true")
for k in ("version", "commit", "dirty", "link", "toolchain", "toolchain-id", "githash", "proto", "native",
          "lean", "speedup", "verdicts", "notes", "runtime-archive", "runtime-patched", "runtime-dir", "reuse",
          "leancpp"):
    ap.add_argument("--" + k)
a = ap.parse_args()


def sha256(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""): h.update(b)
    return h.hexdigest()


def glibc_min(p):
    """The newest GLIBC_x.y version the binary asks the C library for."""
    out = subprocess.run(["objdump", "-T", p], capture_output=True, text=True).stdout
    vs = {tuple(int(x) for x in v.split(".")) for v in re.findall(r"\bGLIBC_([0-9]+(?:\.[0-9]+)+)\b", out)}
    return "%s" % ".".join(map(str, max(vs))) if vs else None


def needed(p):
    out = subprocess.run(["readelf", "-d", p], capture_output=True, text=True).stdout
    return re.findall(r"\(NEEDED\).*\[(.*)\]", out), (re.findall(r"\(RUNPATH\).*\[(.*)\]", out) or [None])[0]


# What the engine is built with besides the toolchain, and the switches of the runtime that the release
# leaves off (its scripts and configuration set none of them).
FEATURES = {
    "native_libs": "off: LEANFAST_NATIVE_LIBS is not set (docs/native-libs.md); it needs a patched libleancpp too",
    "kernel_cache": "off: LEANFAST_DECL_CACHE and LEANFAST_DECIDE_PAR are not set",
}
_renv = os.path.join(a.dir, "etc/release.env")
if not a.top and os.path.exists(_renv) and "LEANFAST_DECL_CACHE=1" in open(_renv).read():
    FEATURES["kernel_cache"] = ("on: etc/release.env sets LEANFAST_DECL_CACHE=1 and LEANFAST_DECIDE_PAR=1 "
                                "(docs/decide-par.md); set them to 0 in the machine's env to turn it off")

if a.top:
    m = json.load(open(os.path.join(a.dir, "manifest.json")))
    entry = os.path.realpath(os.path.join(a.dir, "bin/lean"))
    verdicts = None
    if a.verdicts:
        n, bad = a.verdicts.split(":")
        verdicts = {"n": int(n), "mismatches": int(bad)}
    rt = m.get("static_runtime") or {}
    print(json.dumps({
        "version": m["version"],
        "path": os.path.abspath(a.dir),
        "sha256": sha256(entry),
        "lean_toolchain": a.lean,
        "speedup_vs_stock": float(a.speedup) if a.speedup else None,
        "verdicts": verdicts,
        "notes": a.notes or None,
        # what a swarm needs to switch to this release, and to tell it from another (INSTALL.md, "Switching")
        "git_commit": m.get("git_commit"),
        "link_mode": m.get("link_mode"),
        "runtime": {"name": rt.get("dir"), "sha256": rt.get("sha256"), "build": rt.get("build"),
                    "features": rt.get("features")} if rt else None,
        "leancpp": m.get("leancpp"),
        "features": m.get("features"),
        "toolchain_id": m.get("toolchain_id"),
        "entry": "bin/lean",
        "install": "install.sh",
        "selftest": "selftest.sh",
        "run": "bin/leanfastd-run",
        "status": "bin/leanfastd status",
        "bug_dir_default": "~/lefttosolve/coord/leanfast/bugs",
        "bugs": "bin/leanfastd bugs",
    }, indent=2))
    sys.exit(0)

for k in ("version", "commit", "dirty", "link", "toolchain", "toolchain_id", "githash", "proto", "native"):
    if getattr(a, k) is None: sys.exit(f"--{k.replace('_', '-')} is required")

files = []
for root, dirs, names in os.walk(a.dir):
    dirs.sort()
    for n in sorted(names):
        p = os.path.join(root, n); rel = os.path.relpath(p, a.dir)
        if rel == "manifest.json": continue
        if os.path.islink(p):
            files.append({"path": rel, "symlink": os.readlink(p)})
        else:
            st = os.stat(p)
            files.append({"path": rel, "size": st.st_size, "sha256": sha256(p), "mode": "%o" % (st.st_mode & 0o777)})

proto = open(a.proto).read()
magic = dict(re.findall(r'pub const (REQUEST_MAGIC|RESPONSE_MAGIC): \[u8; 4\] = \*b"(.{4})";', proto))
kinds = sorted({int(k) for k in re.findall(r"^\s*(\d+) => Request::", proto, re.M)})
rustc = subprocess.run(["rustc", "-vV"], capture_output=True, text=True).stdout
triple = re.search(r"^host: (\S+)", rustc, re.M).group(1)
binaries = {}
for b in ("libexec/leanfastd", "bin/leanfast"):
    libs, runpath = needed(os.path.join(a.dir, b))
    binaries[b] = {"glibc_min": glibc_min(os.path.join(a.dir, b)), "needed": libs, "runpath": runpath}
template = open(os.path.join(a.dir, "etc/leanfast.json.template")).read()
keys = re.findall(r'^\s*"([a-z_]+)":', template, re.M)
lean_version = subprocess.run([os.path.join(a.toolchain, "bin/lean"), "--version"], capture_output=True, text=True).stdout.strip()

release = {
    "name": "leanfast",
    "version": a.version,
    "git_commit": a.commit,
    "git_tracked_changes": int(a.dirty),
    "build_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "target": triple,
    "cpu": "native (build machine)" if a.native != "0" else "x86-64 (any)",
    "link_mode": a.link,
    "static_runtime": None if a.link != "static" or not a.runtime_archive else {
        "archive": os.path.basename(a.runtime_archive), "sha256": sha256(a.runtime_archive),
        "size": os.path.getsize(a.runtime_archive),
        "patched": bool(a.runtime_patched),
        "dir": os.path.basename(a.runtime_dir) if a.runtime_dir else None,
        "checked_against_sha256sums": bool(a.runtime_dir),
        "build": next((open(os.path.join(a.runtime_dir, f)).readline().strip() for f in ("BUILD.txt", "README.txt")
                       if a.runtime_dir and os.path.exists(os.path.join(a.runtime_dir, f))), None),
        "features": (open(os.path.join(a.runtime_dir, "features")).read().split()
                     if a.runtime_dir and os.path.exists(os.path.join(a.runtime_dir, "features")) else None)},
    "leancpp": ({"archive": os.path.basename(a.leancpp), "sha256": sha256(a.leancpp)} if a.leancpp
                else {"archive": "stock: the toolchain's libleancpp.a" if a.link == "static" else "stock: in libleanshared.so"}),
    "features": FEATURES,
    "toolchain": {
        "lean_version": lean_version,
        "githash": a.githash,
        "libleanshared_sha256": open(os.path.join(a.dir, "etc/toolchain.sha256")).read().strip(),
        "found_at": "~/.config/leanfast/VERSION/toolchain, a link made by install.sh (bin/leanfastd sets LD_LIBRARY_PATH from it)",
    },
    "toolchain_id": a.toolchain_id,
    "deps_fingerprint": {"template": "@DEPS_FINGERPRINT@", "install_default": "mathlib-0df444a360",
                          "note": "per machine: names the Mathlib build; install.sh --deps-fingerprint"},
    "glibc_min": max((b["glibc_min"] for b in binaries.values() if b["glibc_min"]),
                     key=lambda v: tuple(map(int, v.split(".")))),
    "binaries": binaries,
    "protocol": {"request_magic": magic.get("REQUEST_MAGIC"), "response_magic": magic.get("RESPONSE_MAGIC"),
                 "request_kinds": kinds},
    "client": {"drop_in": "bin/lean", "entry_point_sha256": "of bin/lean, a link to bin/leanfast",
               "accepts": "lean FILE, with at most -j N, -jN, --threads N, --threads=N anywhere (no effect on the answer) and "
                          "-M N, -MN, --memory N, --memory=N anywhere (accepted and ignored: the server's limits apply)",
               "unreadable_file": "answered as stock: its message on stderr, exit 1, no bug bundle",
               "not_numeric_value": "-M/--memory/-j/--threads with a value that is not a number: stock's error, exit 1",
               "refused_with_64": {"-o FILE": "not supported (3 of 4549 recorded calls)",
                                   "-j, -M, --threads, --memory last, without a value": "stock prints its usage; not served",
                                   "anything else (--json, -D..., --version, several files)": "not supported"},
               "signals": "SIGTERM, SIGINT, SIGHUP, SIGQUIT end it at once (status 128+signal); the server cancels its check",
               "failover": "failover_sockets: on 70 or no answer within failover_wait_s, the next leanfast server; a file that crashed "
                           "or stalled the first server goes to the first failover server once, as a suspect (LEANFAST_SUSPECT=1: "
                           "alone and isolated), never further; never stock",
               "exit_codes": {"0/1": "the verdict, as stock Lean", "64": "other command line, not served",
                              "70": "internal error: this file could not be checked",
                              "75": "no verdict: no server answered within client_wait_s",
                              "124": "killed: timeout", "130": "killed: cancelled",
                              "134": "crash: the file crashed the server (SIGABRT)",
                              "137": "killed: memory, machine capacity or quarantine; the culprit of the memory limits: "
                                     "\"killed: memory, N GB, culprit\""},
               "stock_fallback": False},
    "config": {"template": "etc/leanfast.json.template", "installed": "~/.config/leanfast/VERSION/leanfast.json",
               "keys_required": ["socket", "store", "stock_lean", "toolchain_id", "deps_fingerprint", "engine"],
               "keys_per_machine": ["socket", "spool", "store", "stock_lean", "deps_fingerprint", "capacity_file",
                                    "bug_dir", "failover_sockets",
                                    "concurrency", "thread_budget", "memory_soft_gb", "memory_hard_gb", "memory_abort_gb",
                                    "memory_check_gb", "memory_solo_gb", "memory_idle_restart_gb"],
               "keys_in_template": keys,
               "unknown_keys": "the server refuses them; the client skips them"},
    "install": {
        "command": "install.sh [--toolchain DIR] [--state DIR] [--bug-dir DIR] [--deps-fingerprint ID] [--failover SOCKET]... "
                   "[--share F] [--concurrency N] [--thread-budget N] [--memory-idle-gb G] [--memory-soft-gb G] "
                   "[--memory-hard-gb G] [--memory-abort-gb G] [--memory-check-gb G] [--memory-solo-gb G|auto] [--force]",
        "sizing": {
            "machine": "CPUS = online CPUs; MEM = MemTotal rounded up to whole 4 GiB; F = --share (default 1)",
            "concurrency": "CPUS * F, at least 1, at most 64 (--concurrency)",
            "thread_budget": "= concurrency (--thread-budget)",
            "memory_idle_restart_gb": "MEM * F * 30/64 (--memory-idle-gb)",
            "memory_soft_gb": "MEM * F * 40/64 (--memory-soft-gb)",
            "memory_hard_gb": "MEM * F * 48/64 (--memory-hard-gb)",
            "memory_abort_gb": "MEM * F * 56/64 (--memory-abort-gb)",
            "memory_check_gb": "\"auto\": the shared lane per check, max(min(MEM * 0.4, memory_soft_gb * 0.6), min(memory_soft_gb, MEM * 0.6 - the idle footprint)), measured (--memory-check-gb)",
            "memory_solo_gb": "\"auto\": the abort limit (else the hard one) less the idle footprint, measured (--memory-solo-gb)",
            "gate": "16 vCPU, 64 GB, F = 1: concurrency 16, thread_budget 16, 30 / 40 / 48 / 56 GB, shared lane auto (about 36 GB), solo lane auto",
            "printed": "install.sh prints the values it chose; leanfast.json holds them",
        },
    },
    "bug_bundles": {
        "dir": "bug_dir: install.sh --bug-dir, default ~/lefttosolve/coord/leanfast/bugs (one place for every release)",
        "list": "bin/leanfastd bugs: JSON, each with id, time, origin, kind, file, exit_code, reason, seen_again, bytes",
        "filed_for": "every answer without a verdict but an asked cancel (130) and a capacity stop: 70, 75, 124, 134, 137; "
                     "a check whose thread was given up; each check in flight when the watchdog ended the server before",
        "kinds": {"runaway file": ["timeout", "memory-culprit", "given-up"],
                  "ours": ["crash", "stall", "internal-error", "watchdog", "memory-victim", "no-answer", "quarantine"]},
        "per_file": "one bundle per file per server life; later reasons are seen-* notes in it",
    },
    "selftest": "selftest.sh",
    "files": files,
}
if a.reuse:
    old = json.load(open(os.path.join(a.reuse, "manifest.json")))
    for k in ("link_mode", "static_runtime", "cpu", "leancpp"):
        release[k] = old.get(k)
    release["binaries_from"] = {
        "note": "bin/leanfast and libexec/leanfastd are byte for byte those of this release, packaged again",
        "git_commit": old.get("git_commit"), "build_date": old.get("build_date"),
        "sha256": {b: sha256(os.path.join(a.dir, b)) for b in ("bin/leanfast", "libexec/leanfastd")},
    }
print(json.dumps(release, indent=2))
