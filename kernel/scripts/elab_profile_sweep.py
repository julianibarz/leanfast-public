#!/usr/bin/env python3
"""Runs every tests/elab file once with `lean --profile` and records wall time and the
cumulative profiling categories, one JSON line per file.

usage: elab_profile_sweep.py LEAN_BIN TESTS_ELAB_DIR OUT.jsonl [TIMEOUT_S]
"""
import json, os, re, subprocess, sys, time

lean, tdir, out = sys.argv[1], sys.argv[2], sys.argv[3]
limit = float(sys.argv[4]) if len(sys.argv) > 4 else 120.0
UNITS = {"s": 1.0, "ms": 1e-3, "µs": 1e-6, "us": 1e-6, "ns": 1e-9}
LINE = re.compile(r"^\t(.+?) ([0-9.]+)(s|ms|µs|us|ns)$")

def cumulative(text):
    prof, on = {}, False
    for l in text.splitlines():
        if l.startswith("cumulative profiling times:"):
            on, prof = True, {}
            continue
        if on:
            m = LINE.match(l)
            if not m:
                on = False
                continue
            prof[m.group(1)] = float(m.group(2)) * UNITS[m.group(3)]
    return prof

done = set()
if os.path.exists(out):
    with open(out) as f:
        done = {json.loads(l)["file"] for l in f}
files = sorted(f for f in os.listdir(tdir) if f.endswith(".lean"))
with open(out, "a") as o:
    for f in files:
        if f in done:
            continue
        cmd = [lean, "--root=..", "-DprintMessageEndPos=true", "-Dlinter.all=false",
               "-DElab.inServer=true", "-Dcompiler.postponeCompile=false", "--profile", f]
        t = time.monotonic()
        try:
            p = subprocess.run(cmd, cwd=tdir, capture_output=True, timeout=limit,
                               stdin=subprocess.DEVNULL)
            code, text = p.returncode, (p.stdout + p.stderr).decode("utf-8", "replace")
        except subprocess.TimeoutExpired:
            code, text = None, ""
        wall = time.monotonic() - t
        o.write(json.dumps({"file": f, "wall": round(wall, 3), "exit": code,
                            "prof": cumulative(text)}) + "\n")
        o.flush()
