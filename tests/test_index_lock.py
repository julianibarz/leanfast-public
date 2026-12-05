#!/usr/bin/env python3
"""Library-search indexes under concurrent checks (`Leanfast.Image.IndexUse`), engine in serve mode.

  python3 tests/test_index_lock.py

1. Two checks of different headers at the same time, both using `exact?`: each equals stock.
2. Two checks of the same header at the same time: each equals stock.
3. Cancel while waiting for the indexes: a check of another header holds them (a proof that sleeps before `exact?`);
   a check whose `exact?` waits for them is cancelled and answered at once; the holder equals stock.
4. An isolated check (`"isolated": true`, Lean's own command loop) with `exact?` while checks of two other
   headers with `exact?` run: all equal stock; and an isolated check without such a word at that time.
Prints indexMs, indexSrc and indexReruns of every check.
"""
import os, sys, tempfile, shutil, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from lfharness import Engine, stock_text  # noqa: E402

failures = []


def ok(cond, what):
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    if not cond:
        failures.append(what)


STD = """import Std

example (m : Std.HashMap Nat Nat) (k v : Nat) : (m.insert k v).contains k = true := by exact?
example (m : Std.HashMap Nat Nat) (k v : Nat) : (m.insert k v).size ≤ m.size + 1 := by exact?
"""
STD2 = """import Std

example (m : Std.HashMap Nat Nat) (k : Nat) : (m.erase k).contains k = false := by exact?
example (xs ys : List Nat) : (xs ++ ys).length = xs.length + ys.length := by exact?
"""
INIT = """example (a b : Nat) (h : a ≤ b) : a < b + 1 := by exact?
example (m : Nat) (k v : Nat) : m + k ≤ m + k + v := by exact?
"""
LONG = """import Lean

example : True := by
  run_tac (do IO.sleep 3000 : Lean.Elab.Tactic.TacticM Unit)
  exact?
"""
WAITER = """#eval IO.sleep 500
example (a b : Nat) (h : a ≤ b) : a < b + 1 := by exact?
"""
PLAIN = """theorem p (xs : List Nat) : (xs ++ []).length = xs.length := by simp
example (a b : Nat) (h : a ≤ b) : a < b + 1 := by omega
"""


def figs(r):
    st = r.get("stats") or {}
    return {k: st.get(k) for k in ("indexMs", "indexSrc", "indexReruns", "totalMs")}


def main():
    store = tempfile.mkdtemp(prefix="lfstore-")
    work = tempfile.mkdtemp(prefix="lfwork-")
    files = {"f_plain.lean": PLAIN, "a_std.lean": STD, "b_init.lean": INIT, "c_std.lean": STD2, "d_long.lean": LONG, "e_wait.lean": WAITER}
    exp = {}
    for n, t in files.items():
        open(os.path.join(work, n), "w").write(t)
        exp[n] = stock_text(n, t.encode())
    eng = Engine(store)
    try:
        # load both headers first, so that the checks below meet at their commands
        for n in ("b_init.lean", "a_std.lean", "d_long.lean"):
            eng.check(n, work)
        shutil.rmtree(store); os.makedirs(store)

        def same(n, r):
            return r.get("out") == exp[n]["out"] and r.get("code") == exp[n]["code"] and "decline" not in r

        rs = eng.check_many([("a_std.lean", work, {}), ("b_init.lean", work, {})])
        for n, r in zip(("a_std.lean", "b_init.lean"), rs):
            ok(same(n, r), f"different headers at once: {n} equals stock {figs(r)}")
        shutil.rmtree(store); os.makedirs(store)
        rs = eng.check_many([("a_std.lean", work, {}), ("c_std.lean", work, {})])
        for n, r in zip(("a_std.lean", "c_std.lean"), rs):
            ok(same(n, r), f"same header at once: {n} equals stock {figs(r)}")
        shutil.rmtree(store); os.makedirs(store)
        t = time.time()
        rs = eng.check_many([("d_long.lean", work, {}), ("e_wait.lean", work, {"cancelAfterMs": 1500})])
        long_r, wait_r = rs
        ok(wait_r.get("code") == 130 and (wait_r.get("stats") or {}).get("indexMs", 0) >= 500,
           f"cancelled while waiting for the indexes: code {wait_r.get('code')} {figs(wait_r)}")
        ok(same("d_long.lean", long_r), f"the holder equals stock {figs(long_r)} (both {time.time() - t:.1f} s)")
        r = eng.check("e_wait.lean", work)
        ok(same("e_wait.lean", r), f"the cancelled file afterwards equals stock {figs(r)}")
        shutil.rmtree(store); os.makedirs(store)
        names = ("d_long.lean", "a_std.lean", "b_init.lean", "f_plain.lean")
        rs = eng.check_many([("d_long.lean", work, {}), ("a_std.lean", work, {}),
                             ("b_init.lean", work, {"isolated": True}), ("f_plain.lean", work, {"isolated": True})])
        for n, r in zip(names, rs):
            ok(same(n, r), f"isolated beside two headers: {n} equals stock {figs(r)}")
    finally:
        eng.close()
        shutil.rmtree(store, ignore_errors=True)
        shutil.rmtree(work, ignore_errors=True)
    print("all ok" if not failures else f"{len(failures)} failed")
    sys.exit(1 if failures else 0)


main()
