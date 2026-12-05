#!/usr/bin/env python3
"""Why a server that has checked something before prints lower heartbeat counts than stock `lean`.

  LF_ENGINE=lean/build/lfengine python3 tests/hb_warm.py

A measurement, not a test: it prints the heartbeats (small allocations) that single tactics and commands
use, read by an `elab` defined in the checked file, and passes no judgement.

1. Stock, the same tactic on the same goal three times in ONE file: the first use costs more than the
   later ones. The count has a part that is paid once per process.
2. The engine: in a fresh process; after another file with the same header (the header state is shared);
   after that file under another header (imported separately, nothing of the header state shared). Both
   warm-ups lower the counts by the same amount: the part paid once is process-wide, not in the header
   state.
3. Stock, 200 functions defined in the file and each called once, against one function called 200 times,
   each expression evaluated three times: the difference between first and later evaluations grows by
   about 10 heartbeats per function. That is the interpreter's process-wide symbol cache
   (`g_native_symbol_cache`, `ir_interpreter.cpp`): the first lookup of a declaration name in a process
   builds its symbol name (strings), later lookups by any interpreter of the process do not.
4. Commands that derive constants on demand (equation lemmas): the engine in a fresh process can print
   more than stock; stock itself differs from run to run there.

The other part paid once, closed terms of compiled code (`lean_obj_once`: allocated at first use, kept for
the process), shows in a program without any interpreter; see docs/native-libs.md, "Heartbeats".
"""
import os, re, shutil, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from lfharness import LEAN, Engine  # noqa: E402

PRE = '''import Lean
open Lean Elab Tactic Command

elab "hb " t:tacticSeq : tactic => do
  let h0 ← IO.getNumHeartbeats
  evalTactic t
  let h1 ← IO.getNumHeartbeats
  logInfo m!"{h1 - h0}"

elab "#hbc " c:command : command => do
  let h0 ← IO.getNumHeartbeats
  elabCommand c
  let h1 ← IO.getNumHeartbeats
  logInfo m!"{h1 - h0}"

'''
OMEGA = "example (a b c : Nat) : a + b + c = c + b + a := by hb omega\n"
SIMP = "example (xs : List Nat) : (xs ++ []).length = xs.length := by hb simp\n"
DEF = "#hbc def f%d (n : Nat) : Nat := n + 1\n"
EVAL = "#hbc #eval (List.range 100).foldl (· + ·) 0\n"
FILE = PRE + OMEGA + SIMP + DEF % 0 + EVAL
THRICE = PRE + OMEGA * 3 + SIMP * 3 + "".join(DEF % i for i in range(3)) + EVAL * 3
WARM = PRE + ("example (a b c d : Nat) : a + b + c + d = d + c + b + a := by hb omega\n"
              "example (xs : List Nat) : ([] ++ xs).length = xs.length := by hb simp\n"
              "#hbc def g (n : Nat) : Nat := n + 2\n#hbc #eval (List.range 101).foldl (· + ·) 0\n")
DEFS = "".join(f"def g{i} (n : Nat) : Nat := n + {i}\n" for i in range(200))
MANY = PRE + DEFS + ("#hbc #eval " + " + ".join(f"g{i} 1" for i in range(200)) + "\n") * 3
ONE = PRE + DEFS + ("#hbc #eval " + " + ".join("g0 1" for _ in range(200)) + "\n") * 3
REALIZE = PRE + ("example (n : Nat) : Nat.gcd 0 n = n := by hb rw [Nat.gcd.eq_def]; simp\n"
                 "example (xs : List Nat) : List.zipWith (· + ·) xs [] = [] := by hb cases xs <;> simp [List.zipWith]\n")


def nums(out):
    return [int(x) for x in re.findall(r"^(\d+)$", out, re.M) if int(x) not in (4950, 5050, 20100, 200)]


def stock(d, name):
    return nums(subprocess.run([LEAN, name], capture_output=True, text=True, cwd=d).stdout)


def engine(top, d, names):
    store = tempfile.mkdtemp(prefix="store-", dir=top)
    e = Engine(store)
    try:
        for n in names[:-1]:
            e.check(n, d)
        return nums(e.check(names[-1], d).get("out", ""))
    finally:
        e.close()


def main():
    top = tempfile.mkdtemp(prefix="lfhb-")
    try:
        d = os.path.join(top, "w")
        os.makedirs(d)
        files = {"file.lean": FILE, "thrice.lean": THRICE, "warm.lean": WARM,
                 "warm_other_header.lean": "import Lean.Elab.Tactic.Omega\n" + WARM,
                 "many.lean": MANY, "one.lean": ONE, "realize.lean": REALIZE}
        for n, t in files.items():
            open(os.path.join(d, n), "w").write(t)
        print("1. stock, three times in one file (omega x3, simp x3, def x3, #eval x3):")
        print("  ", stock(d, "thrice.lean"))
        print("2. one file (omega, simp, def, #eval):")
        print("   stock                              ", stock(d, "file.lean"))
        print("   engine, fresh process              ", engine(top, d, ["file.lean"]))
        print("   engine, after a file, same header  ", engine(top, d, ["warm.lean", "file.lean"]))
        print("   engine, after a file, other header ", engine(top, d, ["warm_other_header.lean", "file.lean"]))
        many, one = stock(d, "many.lean"), stock(d, "one.lean")
        print("3. stock, #eval three times: 200 functions", many, "one function 200 times", one)
        if len(many) == 3 and len(one) == 3:
            print("   first minus second: %d and %d; per function %.1f" % (many[0] - many[1], one[0] - one[1],
                  ((many[0] - many[1]) - (one[0] - one[1])) / 199))
        print("4. commands that derive constants on demand (rw with an equation lemma, simp with a definition):")
        for i in range(3):
            print("   stock ", stock(d, "realize.lean"), " engine, fresh process ", engine(top, d, ["realize.lean"]))
    finally:
        shutil.rmtree(top, ignore_errors=True)


if __name__ == "__main__":
    main()
