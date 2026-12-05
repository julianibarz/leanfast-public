#!/usr/bin/env python3
"""Header states released under the engine: what else has to go before the memory comes back.

Builds a copy of the engine (lean/ as checked out) with one more `serve` request, `imageRelease`, which
calls `Image.release` (budget in MB, identities to keep) and then the engine's `sweepHeapsNow`. Checks
COUNT files in one engine process, each importing another version of a statement module on `import Lean`
(the overlays churn.py builds), and lets go in steps, printing the private memory of the process
(Anonymous of /proc/PID/smaps_rollup) after each:

  1. `Image.release` alone: this module's references are gone, the engine still holds every state
  2. the engine's header entries (`headers`, `fronts`): the file states still hold the environments
  3. the engine's file states (`states`): now nothing holds them

Then ROUNDS rounds of: all the files again (the states are made again; every output must be what the
first check gave, and the first file's what stock gives), then engine states, header entries, `Image.release`
(--unmap: with the unused statement modules unmapped).
Exits 1 when an output differs or the memory after the last round is more than 10% + 16 MB above the
memory after the first.

  engine_release.py --count 12 --rounds 3
"""
import argparse, os, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
ANCHOR = '    if op == "collect" then sweepHeapsNow\n'
OP = '''    if op == "imageRelease" then
      let keep := (j.getObjValAs? (Array String) "keep").toOption.getD #[]
      let r ← Image.release keep ((j.getObjValAs? Nat "budgetMb").toOption.getD 0 * 1048576)
        (unmap := (j.getObjValAs? Bool "unmap").toOption.getD false) (graceMs := 0)
      sweepHeapsNow
      reply [("freed", r.freed.size), ("kept", r.kept.size), ("freedBytes", r.freedBytes), ("keptBytes", r.keptBytes), ("unmapped", r.unmapped), ("ms", r.ms)]
      return
'''
FILE = """import ChurnStmt.S
open ChurnStmt in
theorem again (n : Nat) (h : good n) : 0 ≤ n + 1 := by
  have := problem n h
  omega
theorem more%d (xs ys : List Nat) : (xs ++ ys).length = ys.length + xs.length := by simp; omega
#print axioms again
"""


def build_engine(sysroot):
    top = os.path.join(HERE, "build", "relengine")
    src = os.path.join(top, "src")
    shutil.rmtree(src, ignore_errors=True)
    shutil.copytree(os.path.join(REPO, "lean"), src, ignore=shutil.ignore_patterns("build"))
    main = os.path.join(src, "Main.lean")
    text = open(main, encoding="utf-8").read()
    assert text.count(ANCHOR) == 1, "lean/Main.lean has changed: no place for the request"
    open(main, "w", encoding="utf-8").write(text.replace(ANCHOR, ANCHOR + OP))
    subprocess.run(["nice", "bash", os.path.join(src, "build.sh")], check=True,
                   env=dict(os.environ, LF_BUILD=os.path.join(top, "out"), LEAN_SYSROOT=sysroot))
    return os.path.join(top, "out", "lfengine")


def anon_mb(pid):
    for line in open(f"/proc/{pid}/smaps_rollup"):
        if line.startswith("Anonymous:"):
            return int(line.split()[1]) / 1024


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--sysroot", default=os.environ.get("LEAN_SYSROOT", "/home/claude/tc/lean-4.33.1-linux"))
    ap.add_argument("--count", type=int, default=12)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--unmap", action="store_true", help="the rounds also unmap the unused statement modules")
    a = ap.parse_args()
    work = os.path.join(HERE, "build", "relengine", "work")
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    subprocess.run([sys.executable, os.path.join(HERE, "churn.py"), "--sysroot", a.sysroot, "--base", "Lean",
                    "--count", str(a.count), "--rounds", "0"], stdout=subprocess.DEVNULL)
    overlays = [os.path.join(HERE, "build", "churn-Lean", f"ov{k}") for k in range(a.count)]
    for k in range(a.count):
        open(os.path.join(work, f"P{k}.lean"), "w", encoding="utf-8").write(FILE % k)
    os.environ["LF_ENGINE"] = build_engine(a.sysroot)
    os.environ["LEAN"] = os.path.join(a.sysroot, "bin", "lean")
    sys.path.insert(0, os.path.join(REPO, "tests"))
    from lfharness import Engine, _run_stock
    eng = Engine(os.path.join(work, "store"))
    pid = eng.p.pid
    failures, first = [], {}

    def mem(label):
        m = anon_mb(pid)
        print(f"{label:78} private {m:7.1f} MB", flush=True)
        return m

    def check_all(label):
        srcs = {}
        for i in range(0, a.count, 4):
            ks = list(range(i, min(i + 4, a.count)))
            got = eng.check_many([(f"P{k}.lean", work, dict(leanPath=overlays[k])) for k in ks])
            for k, g in zip(ks, got):
                out = (g.get("out"), g.get("code"), g.get("decline"))
                if first.setdefault(k, out) != out or "decline" in g:
                    failures.append(f"{label}: P{k}.lean gave {out}, first {first[k]}")
                s = (g.get("stats") or {}).get("headerSrc")
                srcs[s] = srcs.get(s, 0) + 1
        return mem(f"{label}: {a.count} files checked, header states from {srcs}")

    def op(name, **extra):
        return eng._ask(dict(op=name, **extra), 300)

    op("collect")
    mem("engine started")
    check_all("first checks")
    exp = _run_stock("P0.lean", work, lean_path=overlays[0])
    if (exp["out"], exp["code"], None) != first[0]:
        failures.append(f"P0.lean differs from stock: {first[0]} / {(exp['out'], exp['code'])}")
    r = op("imageRelease", budgetMb=0)
    mem(f"1. Image.release alone ({r['freed']} states, estimated {r['freedBytes'] >> 20} MB)")
    op("dropHeaders"); op("collect")
    mem("2. and the engine's header entries")
    op("dropStates"); op("collect")
    mem("3. and the engine's file states")
    after = []
    for n in range(a.rounds):
        check_all(f"round {n}")
        op("dropStates"); op("dropHeaders")
        r = op("imageRelease", budgetMb=0, unmap=a.unmap)
        after.append(mem(f"round {n}: engine states, header entries, Image.release ({r['freed']} states, "
                         f"estimated {r['freedBytes'] >> 20} MB, {r['unmapped']} files unmapped, {r['ms']} ms)"))
    eng.close()
    if after and after[-1] > after[0] * 1.1 + 16:
        failures.append(f"memory after the rounds grows: {[round(x) for x in after]}")
    print("FAILED: " + "; ".join(failures) if failures else
          f"all ok: outputs as first checked, memory after each round (MB) {[round(x) for x in after]}")
    sys.exit(1 if failures else 0)


main()
