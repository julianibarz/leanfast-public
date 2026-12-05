#!/usr/bin/env python3
"""Header states made, released and made again: is the footprint flat?

Builds COUNT versions of one statement module on top of BASE (each in an overlay directory of its own,
all under one module name, as new versions of a statement module are), then runs `img churn`: every
round asks for all COUNT headers, four at a time, calls `Image.release` down to the budget, and checks
a proof on the first header's state, made again. `img` prints the private and resident memory after
every step and exits 1 when the private memory after the last release is more than 10% + 16 MB above
that after the first, or when a proof fails.

  churn.py --base Lean --count 12 --rounds 4 --budget-mb 150
  churn.py --base Big --root .../big4000/proj/.lake/packages/big/.lake/build/lib/lean --count 40 \\
           --rounds 4 --budget-mb 400            (the base stays; budget 0 releases it too)

  churn.py ... --unmap --beside                   (statement modules unmapped; releases beside the requests)

Environment for `img` passes through: MALLOC_MMAP_THRESHOLD_=1048576 (glibc gives the marking pass's work
list back), CHURN_MAPS=1 (the mappings that hold the private memory after each release),
LEANFAST_FREEABLE=0 (states as before: nothing can be released, and the run ends with status 1).
"""
import argparse, os, subprocess, sys
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))

def source(base, k):
    rich = """
structure Pt where
  x : Nat
  y : Nat
instance : Inhabited Pt := ⟨⟨%d, 0⟩⟩
@[simp] theorem Pt.x_mk (a b : Nat) : (Pt.mk a b).x = a := rfl
""" % k if k % 3 == 0 else ""
    return f"""import {base}
namespace ChurnStmt
def good (n : Nat) : Prop := ∃ m, n = m + {k}
theorem helper : good {k + 5} := ⟨5, by omega⟩
{rich}
theorem problem (n : Nat) (h : good n) : {k} ≤ n := by
  obtain ⟨m, rfl⟩ := h
  omega
end ChurnStmt
"""

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--img", default=os.path.join(HERE, "build", "img"))
    ap.add_argument("--sysroot", default=os.environ.get("LEAN_SYSROOT", "/home/claude/tc/lean-4.33.1-linux"))
    ap.add_argument("--base", default="Lean", help="module the statement modules import")
    ap.add_argument("--root", action="append", default=[], help="search-path root of BASE (repeatable)")
    ap.add_argument("--count", type=int, default=12)
    ap.add_argument("--rounds", type=int, default=4, help="0: only build the statement modules")
    ap.add_argument("--budget-mb", type=int, default=0)
    ap.add_argument("--unmap", action="store_true")
    ap.add_argument("--beside", action="store_true", help="a release also runs beside every four headers")
    ap.add_argument("--work", help="where the statement modules are built (default build/churn-BASE)")
    ap.add_argument("--jobs", type=int, default=3)
    a = ap.parse_args()
    work = a.work or os.path.join(HERE, "build", "churn-" + a.base)
    lean = os.path.join(a.sysroot, "bin", "lean")
    roots = ":".join(a.root)

    def build(k):
        ov = os.path.join(work, f"ov{k}")
        out = os.path.join(ov, "ChurnStmt", "S.olean")
        src = os.path.join(work, f"src{k}")
        text = source(a.base, k)
        path = os.path.join(src, "ChurnStmt", "S.lean")
        if os.path.exists(out) and os.path.exists(path) and open(path).read() == text:
            return ov
        os.makedirs(os.path.dirname(path), exist_ok=True); os.makedirs(os.path.dirname(out), exist_ok=True)
        open(path, "w").write(text)
        subprocess.run(["nice", lean, "--root=.", "-o", out, "ChurnStmt/S.lean"], cwd=src, check=True,
                       env=dict(os.environ, LEAN_PATH=roots))
        return ov

    with ThreadPoolExecutor(a.jobs) as ex:
        overlays = list(ex.map(build, range(a.count)))
    if a.rounds == 0:
        return
    steps = [f"{ov}{':' + roots if roots else ''}@ChurnStmt.S" for ov in overlays]
    cmd = [a.img, "churn", str(a.rounds), str(a.budget_mb), ("1" if a.unmap else "0") + ("c" if a.beside else "")] + steps
    env = dict(os.environ, PATH=os.path.join(a.sysroot, "bin") + ":" + os.environ.get("PATH", ""))
    sys.exit(subprocess.run(cmd, env=env).returncode)

main()
