#!/usr/bin/env python3
"""16 checks at once over several headers, half of them with `exact?`/`apply?`/`rw?` (serve mode).

  python3 tests/test_index_stress.py [ROUNDS]

Every output must equal stock's, and no check may be run again for the indexes (`indexReruns` 0): the
number of passes must not depend on what the other checks do. Prints indexWaitMs, indexBuildMs,
indexReruns and indexCause per check. LEAN_PATH may add a library (for example the Big stand-in, then
its header joins the mix when BIG=1).
"""
import os, sys, tempfile, shutil
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from lfharness import Engine, stock_text  # noqa: E402

HEADERS = ["", "import Std\n", "import Lean\n", "import Lean.Elab.Command\n"] + (["import Big\n"] if os.environ.get("BIG") else [])
SEARCH = [
    "example (xs ys : List Nat) : (xs ++ ys).length = xs.length + ys.length := by exact?",
    "example (a b : Nat) (h : a < b) : a ≤ b := by apply?",
    "example (xs : List Nat) : (xs ++ []).length = xs.length := by rw?",
    "example (a b : Nat) (h : a ≤ b) : a < b + 1 := by exact?",
]
PLAIN = [
    "theorem t{k} (xs : List Nat) : (xs ++ []).length = xs.length := by simp",
    "theorem u{k} (a b : Nat) (h : a ≤ b) : a < b + {k} + 1 := by omega",
    "def f{k} : Nat → Nat | 0 => {k} | n + 1 => f{k} n + 1\ntheorem v{k} : f{k} 3 = {k} + 3 := by decide",
]


def main():
    rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 2
    store = tempfile.mkdtemp(prefix="lfstore-")
    work = tempfile.mkdtemp(prefix="lfwork-")
    files = []
    for i in range(16):
        head = HEADERS[i % len(HEADERS)]
        if i % 2 == 0:
            body = "\n".join(SEARCH[(i // 2) % len(SEARCH):] + SEARCH[:(i // 2) % len(SEARCH)][:1])
        else:
            body = "\n".join(p.format(k=i) for p in PLAIN)
        n = f"s{i:02d}.lean"
        open(os.path.join(work, n), "w").write(head + "\n" + body + "\n")
        files.append(n)
    exp = {n: stock_text(n, open(os.path.join(work, n), "rb").read()) for n in files}
    eng = Engine(store)
    bad = 0
    try:
        for h in HEADERS:   # headers loaded, indexes primed
            open(os.path.join(work, "_leanfast_warm.lean"), "w").write(h)
            eng.check("_leanfast_warm.lean", work)
        for rnd in range(rounds):
            shutil.rmtree(store); os.makedirs(store)
            rs = eng.check_many([(n, work, {}) for n in files])
            for n, r in zip(files, rs):
                st = r.get("stats") or {}
                same = r.get("out") == exp[n]["out"] and r.get("code") == exp[n]["code"] and "decline" not in r
                ok = same and st.get("indexReruns", 0) == 0
                bad += not ok
                print(f"{'ok  ' if ok else 'FAIL'} round {rnd} {n} same={same} wait={st.get('indexWaitMs')} "
                      f"build={st.get('indexBuildMs')} src={st.get('indexSrc')!r} reruns={st.get('indexReruns')} "
                      f"cause={st.get('indexCause')!r} total={st.get('totalMs')}", flush=True)
    finally:
        eng.close()
        shutil.rmtree(store, ignore_errors=True)
        shutil.rmtree(work, ignore_errors=True)
    print("all ok" if not bad else f"{bad} failed")
    sys.exit(1 if bad else 0)


main()
