#!/usr/bin/env python3
"""fam_check.py: headers of a package with initializers on top of a large base, in several orders in one
process each (`img seq`), against stock `lean` on the same file per header.

Needs build/img (build.sh img Probe.lean ../../lean/Leanfast/Image.lean Img.lean), the synthetic library
(biglib/build.sh) and the package on it (famlib/build.sh DIR BIGLIB 400 12 4). Environment:
  BIG   the library's static root (.../big4000/proj/.lake/packages/big/.lake/build/lib/lean)
  FAM   the package's static root (.../fam/proj/.lake/packages/fam/.lake/build/lib/lean)
  IMG   the driver (default build/img); extra environment (LEANFAST_DERIVE=0, ...) passes through.
Prints, per step, where the state came from, the time, and whether the messages equal stock's; exits 1
when any differ.
"""
import os, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
BIG, FAM = os.environ["BIG"], os.environ["FAM"]
IMG = os.environ.get("IMG", f"{HERE}/build/img")
CASE = f"{HERE}/cases/fam_use.lean"
TC = os.environ.get("LEAN_SYSROOT", "/home/claude/tc/lean-4.33.1-linux")
SCEN = {
    "base first, then leaves": ["Big", "FamP.P0!", "FamP.P1!", "FamP.P2!", "FamUtil!"],
    "no base loaded": ["FamP.P0!", "FamP.P1!", "FamUtil!"],
    "umbrella first": ["Big", "FamUtil!", "FamP.P3!", "FamP.P0!"],
}
stock = {}


def stock_out(h):
    if h not in stock:
        src = f"/tmp/famcheck_{os.getpid()}_{h}.lean"
        open(src, "w").write(f"import {h}\n" + open(CASE).read())
        env = dict(os.environ, LEAN_PATH=f"{BIG}:{FAM}")
        r = subprocess.run(["nice", f"{TC}/bin/lean", src], capture_output=True, text=True, env=env)
        os.unlink(src)
        stock[h] = r.stdout + r.stderr
    return stock[h]


bad = 0
env = dict(os.environ, PATH=f"{TC}/bin:" + os.environ["PATH"])
for name, steps in SCEN.items():
    args = [IMG, "seq", "-", "off", CASE] + [f"{BIG}:{FAM}@{s}" for s in steps]
    r = subprocess.run(["nice"] + args, capture_output=True, text=True, env=env)
    print(f"== {name} (exit {r.returncode})")
    cur, outs, heads = None, {}, {}
    for line in (r.stdout + r.stderr).splitlines():
        if line.startswith("[") and "@" in line.split("]")[0]:
            cur = line.split("@", 1)[1].split("]")[0]
            heads[cur] = line.split("] ", 1)[1]
            outs[cur] = ""
        elif line.startswith("end:") or line.startswith("module cache"):
            cur = None
        elif cur and not line.startswith("    "):
            outs[cur] += line + "\n"
    for s in steps:
        h = heads.get(s, "MISSING")
        short = h.split(", heap")[0]
        mi = h.split("miss '")[1].split("'")[0] if "miss '" in h else ""
        ni = h.split("new inits ")[1].split(",")[0] if "new inits " in h else "?"
        if s.endswith("!"):
            same = outs.get(s) == stock_out(s[:-1])
            bad += not same
            print(f"  {s:10} {short}; new inits {ni}; miss '{mi}'; messages {'= stock' if same else 'DIFFER'}")
            if not same:
                print("    ours:\n" + outs.get(s, "") + "    stock:\n" + stock_out(s[:-1]))
        else:
            print(f"  {s:10} {short}; new inits {ni}")
sys.exit(1 if bad else 0)
