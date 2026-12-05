#!/usr/bin/env python3
"""libsearch.py [HEADER...]: what `exact?`, `apply?` and `rw?` cost per check through the engine.

For every header (default `import Lean`; for `import Big` set LEAN_PATH to the stand-in's library), two
fresh `lfengine serve` processes:
  cold  LEANFAST_PRIME_INDEXES=0: the first check builds the indexes when its first such command needs them;
  warm  default (=1), after the server's warm-up check of the header alone (`_leanfast_warm.lean`, which
        waits for the indexes).
Each runs check 1 (one command per tactic) and check 2 (other goals). Prints per check the tactics' command
times (`stats.top`), `indexMs`, `indexSrc`, `indexReruns`, and whether the output equals stock's.
"""
import os, sys, tempfile, time
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../tests"))
from lfharness import Engine, run_one

ONE = ["example (xs ys : List Nat) : (xs ++ ys).length = xs.length + ys.length := by exact?",
       "example (a b : Nat) (h : a < b) : a ≤ b := by apply?",
       "example (xs : List Nat) : (xs ++ []).length = xs.length := by rw?"]
TWO = ["example (a b : Nat) (h : a ≤ b) : a < b + 1 := by exact?",
       "example (xs : List Nat) (h : xs ≠ []) : 0 < xs.length := by apply?",
       "example (a b : Nat) : a + b = b + a := by rw?"]


def main():
    headers = sys.argv[1:] or ["import Lean"]
    bad = 0
    for head in headers:
        for mode in ("cold", "warm"):
            d = tempfile.mkdtemp(prefix="lfls-")
            os.environ["LEANFAST_PRIME_INDEXES"] = "0" if mode == "cold" else "1"
            eng = Engine(os.path.join(d, "store"))
            try:
                if mode == "warm":
                    fn = os.path.join(d, "_leanfast_warm.lean")
                    open(fn, "w").write(head + "\n")
                    t = time.time()
                    eng.check(fn, d)
                    print(f"{head:14} warm-up check {time.time() - t:.2f} s")
                else:
                    # the header loaded already, so that check 1 shows the index alone
                    fn = os.path.join(d, "h.lean")
                    open(fn, "w").write(head + "\n")
                    eng.check(fn, d)
                for i, bodies in ((1, ONE), (2, TWO)):
                    fn = os.path.join(d, f"c{i}.lean")
                    open(fn, "w").write(head + "\n\n" + "\n".join(bodies) + "\n")
                    rec, exp, got = run_one(eng, fn, cwd=d)
                    st = (got or {}).get("stats") or {}
                    ms = sum(t["ms"] for t in st.get("top", []) if t["text"].startswith("example"))
                    bad += rec["outcome"] != "same"
                    print(f"{head:14} {mode} check {i}: {rec['outcome']:5} tactics {ms} ms, check {rec['fast_secs']:.2f} s, "
                          f"indexMs {st.get('indexMs')}, indexSrc {st.get('indexSrc')!r}, reruns {st.get('indexReruns')}, "
                          f"stock {rec['stock_secs']:.2f} s", flush=True)
            finally:
                eng.close()
    sys.exit(1 if bad else 0)


main()
