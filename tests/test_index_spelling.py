#!/usr/bin/env python3
"""Two spellings of one import list share one index set (CLI serve mode).

  python3 tests/test_index_spelling.py

`import Lean` and `import Init` + `import Lean` import the same modules in the same order. The first
header's state is primed; after the wait, an `exact?` check under the second spelling finds the set built
(`indexSrc` "prebuilt", `indexBuildMs` 0) and equals stock, and the index log has one build for the two
(box r-box1c, b606296: Mathlib built twice, 58 s and 50 s, under "Mathlib" and "Init, ..., Mathlib").
"""
import json, os, sys, tempfile
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from lfharness import Engine, stock_text  # noqa: E402

fails = 0


def ok(cond, what):
    global fails
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    fails += not cond


def main():
    work = tempfile.mkdtemp(prefix="lfsp-")
    files = {
        "plain.lean": "import Lean\nexample : True := trivial\n",
        "_leanfast_indexes.lean": "",
        "search.lean": "import Init\nimport Lean\nexample (a b : Nat) (h : a < b) : a ≤ b := by exact?\n",
    }
    for n, t in files.items():
        open(os.path.join(work, n), "w").write(t)
    exp = stock_text("search.lean", files["search.lean"].encode())
    log = os.path.join(work, "ix.log")
    os.environ["LEANFAST_INDEX_LOG"] = log
    eng = Engine(tempfile.mkdtemp(prefix="lfstore-"))
    try:
        eng.check("plain.lean", work)
        eng.check("_leanfast_indexes.lean", work)
        r = eng.check("search.lean", work)
        st = r.get("stats") or {}
        ok(r.get("out") == exp["out"] and r.get("code") == exp["code"],
           "exact? under the second spelling equals stock")
        ok(st.get("indexSrc") == "prebuilt" and st.get("indexBuildMs") == 0,
           f"the first spelling's set is used (src {st.get('indexSrc')!r}, build {st.get('indexBuildMs')})")
        eng.check("_leanfast_indexes.lean", work)
        lines = [j for j in map(json.loads, open(log)) if j.get("event") == "prime"]
        lean = [j for j in lines if "Lean" in j.get("state", "") and "ms" in j]
        ok(len(lean) == 1, f"one build for the two spellings: {[(j['state'][:40], j.get('ms')) for j in lean]}")
    finally:
        eng.close()
    print("all ok" if not fails else f"{fails} failed")
    sys.exit(1 if fails else 0)


main()
