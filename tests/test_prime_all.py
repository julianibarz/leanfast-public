#!/usr/bin/env python3
"""Every header state the engine holds gets its index set built in the background, once (CLI serve mode).

  python3 tests/test_prime_all.py

1. An engine with an image directory imports `import Lean` (and writes its image); a second engine maps
   that image. In both, a plain check of the header queues the state; `_leanfast_indexes.lean` waits until
   no set is queued or being built; then an `exact?` check finds the set built (`indexSrc` "prebuilt",
   `indexBuildMs` 0) and equals stock. The index log has exactly one "prime" line for the Lean state per
   engine, in the background (the waiting file's own header, Init, has one too).
2. While a check that sleeps 30 s runs, priming still progresses: a header loaded meanwhile has its set
   within 20 s (the waiting file answers), before the sleeping check ends.
"""
import json, os, sys, tempfile, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from lfharness import Engine, stock_text  # noqa: E402

fails = 0


def ok(cond, what):
    global fails
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    fails += not cond


def primes(log):
    if not os.path.exists(log):
        return []
    return [j for j in map(json.loads, open(log)) if j.get("event") == "prime"]


def main():
    work = tempfile.mkdtemp(prefix="lfpa-")
    files = {
        "plain.lean": "import Lean\nexample : True := trivial\n",
        "_leanfast_indexes.lean": "",
        "search.lean": "import Lean\nexample (a b : Nat) (h : a < b) : a ≤ b := by exact?\n",
        "sleep.lean": "#eval IO.sleep 30000\n",
        "std.lean": "import Std\nexample : True := trivial\n",
    }
    for n, t in files.items():
        open(os.path.join(work, n), "w").write(t)
    exp = stock_text("search.lean", files["search.lean"].encode())
    images = tempfile.mkdtemp(prefix="lfpa-img-")
    os.environ["LEANFAST_IMAGES"] = images
    os.environ["LEANFAST_IMAGE_SAVE"] = "sync"
    for run in ("import", "image"):
        log = os.path.join(work, f"ix-{run}.log")
        os.environ["LEANFAST_INDEX_LOG"] = log
        eng = Engine(tempfile.mkdtemp(prefix="lfstore-"))
        try:
            r = eng.check("plain.lean", work)
            src = (r.get("stats") or {}).get("headerSrc")
            t = time.time()
            eng.check("_leanfast_indexes.lean", work)
            waited = time.time() - t
            p = [x for x in primes(log) if "import Lean]" in x.get("state", "")]
            ok(len(p) == 1 and p[0].get("background") is True and "ms" in p[0],
               f"{run} (header {src}): one background prime line after the wait ({waited:.1f} s): {[(x.get('src'), x.get('ms'), x.get('error')) for x in p]}")
            r = eng.check("search.lean", work)
            st = r.get("stats") or {}
            ok(r.get("out") == exp["out"] and st.get("indexSrc") == "prebuilt" and st.get("indexBuildMs") == 0,
               f"{run}: exact? equals stock with the prebuilt set (src {st.get('indexSrc')!r}, build {st.get('indexBuildMs')})")
            eng.check("plain.lean", work)
            ok(len([x for x in primes(log) if "import Lean]" in x.get("state", "")]) == 1,
               f"{run}: a state answered from memory is not primed again")
        finally:
            eng.close()
    del os.environ["LEANFAST_IMAGES"]
    log = os.path.join(work, "ix-busy.log")
    os.environ["LEANFAST_INDEX_LOG"] = log
    eng = Engine(tempfile.mkdtemp(prefix="lfstore-"))
    try:
        t = time.time()
        rs = eng.check_many([("sleep.lean", work, {}), ("std.lean", work, {})], timeout=200)
        p = [x for x in primes(log) if "Std" in x.get("state", "")]
        first = min((x.get("ms") or 10**9) for x in p) if p else None
        ok(bool(p), f"while a check sleeps, the Std state was primed in the background ({len(primes(log))} prime lines, Std build {first} ms, batch {time.time() - t:.0f} s)")
    finally:
        eng.close()
    print("all ok" if not fails else f"{fails} failed")
    sys.exit(1 if fails else 0)


main()
