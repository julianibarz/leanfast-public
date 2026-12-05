#!/usr/bin/env python3
"""Background priming of a derived state's indexes and a check that asks for them (CLI serve mode).

  python3 tests/test_prime_deadlock.py

A check of `import Lean` + `import Foo` (Foo: a one-module library built here) loads the Lean state and
derives the header's from it; when it ends, nothing runs, so background priming takes the derived state,
recurses into its base and builds that one chunk by chunk. Then two checks start at once: one that sleeps
for 40 s (checks keep running, so priming pauses between chunks) and one of the derived header that uses
`exact?`. That one waits for the derived state's indexes, which wait for the base's: it must be answered
within 25 s and equal stock (d56d027, before 24f0771: no answer at all, since that check itself kept
the count of running checks above 0).
"""
import os, sys, subprocess, tempfile
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from lfharness import Engine, EngineGone, stock_text, LEAN  # noqa: E402


def main():
    lib = tempfile.mkdtemp(prefix="lfprime-lib-")
    open(os.path.join(lib, "Foo.lean"), "w").write("import Lean\ntheorem fooThm : True := trivial\n")
    subprocess.run([LEAN, "--root=.", "-o", "Foo.olean", "Foo.lean"], cwd=lib, check=True)
    os.environ["LEAN_PATH"] = lib
    work = tempfile.mkdtemp(prefix="lfprime-")
    files = {
        "plain.lean": "import Lean\nimport Foo\nexample : True := fooThm\n",
        "sleep.lean": "import Lean\n#eval IO.sleep 40000\n",
        "search.lean": "import Lean\nimport Foo\nexample (a b : Nat) (h : a < b) : a ≤ b := by exact?\n",
    }
    for n, t in files.items():
        open(os.path.join(work, n), "w").write(t)
    exp = stock_text("search.lean", files["search.lean"].encode())
    eng = Engine(tempfile.mkdtemp(prefix="lfstore-"))
    fails = 0
    try:
        r = eng.check("plain.lean", work)
        print("plain:", (r.get("stats") or {}).get("headerSrc"), flush=True)
        try:
            _, s = eng.check_many([("sleep.lean", work, {}), ("search.lean", work, {})], timeout=120)
        except EngineGone as g:
            print(f"FAIL no answer: {g}", flush=True)
            sys.exit(1)
        st = s.get("stats") or {}
        same = s.get("out") == exp["out"] and s.get("code") == exp["code"]
        fast = (st.get("totalMs") or 10**9) < 25000
        print(f"{'ok  ' if same and fast else 'FAIL'} search: same={same} totalMs={st.get('totalMs')} "
              f"build={st.get('indexBuildMs')} src={st.get('indexSrc')!r}", flush=True)
        fails += not (same and fast)
    finally:
        eng.close()
    print("all ok" if not fails else f"{fails} failed")
    sys.exit(1 if fails else 0)


main()
