#!/usr/bin/env python3
"""Library-search indexes and a check stopped by force, in the embedded engine (`lfembed serve`).

  LF_EMBED=embed/target/release/lfembed python3 tests/test_index_kill.py

A check of `import Lean` holds the indexes in a long `exact?` command and is killed (no cancel first).
Then a check of another header that uses `exact?` must be answered (the engine lets go of what the
stopped check held: `Engine.forget`, or the command's tasks end) and equal stock, and so must a check of
the first header.
"""
import json, os, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "../embed/exp"))
from drive import Embed, stock  # noqa: E402

failures = []


def ok(cond, what):
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    if not cond:
        failures.append(what)


HOLD = """import Lean

example : True := by
  run_tac (do
    let mut x := 0
    for i in [0:300000000] do x := x + i % 7
    if x == 0 then Lean.logInfo "zero" : Lean.Elab.Tactic.TacticM Unit)
  exact?
"""
OTHER = "example (a b : Nat) (h : a ≤ b) : a < b + 1 := by exact?\n"
AGAIN = "import Lean\n\nexample (xs ys : List Nat) : (xs ++ ys).length = xs.length + ys.length := by exact?\n"


def main():
    d = tempfile.mkdtemp(prefix="lfik-")
    paths = {}
    for n, t in (("hold", HOLD), ("other", OTHER), ("again", AGAIN)):
        os.makedirs(os.path.join(d, n))
        paths[n] = os.path.join(d, n)
        open(os.path.join(d, n, "t.lean"), "w").write(t)
    e = Embed()
    try:
        # both headers loaded, indexes built
        for i, n in ((1, "other"), (2, "again")):
            e.check(i, "t.lean", paths[n])
        e.start(10, "t.lean", paths["hold"])
        time.sleep(1.5)
        e.cmd("kill 10")
        r10 = e.result(10)
        print("killed:", json.dumps({k: r10.get(k) for k in ("fallback", "killed", "abandoned", "ms")}))
        t = time.time()
        r = e.check(11, "t.lean", paths["other"], timeout=120)
        secs = time.time() - t
        exp = stock(os.path.join(paths["other"], "t.lean"), paths["other"])
        st = r.get("stats") or {}
        ok(r.get("out") == exp["out"] and r.get("code") == exp["code"],
           f"another header's exact? after the kill equals stock ({secs:.1f} s, indexMs {st.get('indexMs')})")
        r = e.check(12, "t.lean", paths["again"], timeout=120)
        exp = stock(os.path.join(paths["again"], "t.lean"), paths["again"])
        ok(r.get("out") == exp["out"] and r.get("code") == exp["code"], "the killed check's header afterwards equals stock")
        e.cmd("healthy 2000")
        h = e.expect(lambda r: "healthy" in r, 30)
        ok(h.get("healthy") is True, "the engine answers the probe")
    finally:
        e.close()
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
