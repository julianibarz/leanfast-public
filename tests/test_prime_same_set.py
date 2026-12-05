#!/usr/bin/env python3
"""A derived state whose import list adds no module shares its base's index set; building it must not
wait for itself (CLI serve mode).

  python3 tests/test_prime_same_set.py

`a.lean` (`import Lean`) loads the Lean state. `b.lean` (`import Lean` + `import Lean.Elab`, a module
Lean already has) is derived from it with no new module, so both states have one `setKey`. `b.lean`
uses `exact?` before the Lean set exists, so its build takes the set's promise first and then turns to
the base for the base's set. That set has the same key: the build waited for its own promise, with
every thread asleep. That is the VM's priming deadlock (e00036/Structure.lean). Two ways to get there,
each in a fresh engine:

1. LEANFAST_PRIME_INDEXES=0: no background priming; `b.lean`'s `exact?` asks first.
2. Priming on, but the priming thread busy with Init's set, made slow (`i.lean` first,
   LEANFAST_TEST_SLOW_INDEX_MS): the Lean state is still queued when `b.lean` asks.

In both, `b.lean` must be answered (within 120 s) and equal stock.
"""
import os, sys, tempfile, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

fails = 0


def ok(cond, what):
    global fails
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    fails += not cond


FILES = {"i.lean": "example : True := trivial\n", "a.lean": "import Lean\nexample : True := trivial\n",
         "b.lean": "import Lean\nimport Lean.Elab\nexample (a b : Nat) (h : a < b) : a ≤ b := by exact?\n"}


def run(tag, env, first):
    saved = {k: os.environ.get(k) for k in env}
    os.environ.update(env)
    from lfharness import Engine, EngineGone, stock_text  # noqa: E402
    work = tempfile.mkdtemp(prefix="lfps-")
    for n, t in FILES.items():
        open(os.path.join(work, n), "w").write(t)
    exp = stock_text("b.lean", FILES["b.lean"].encode())
    eng = Engine(tempfile.mkdtemp(prefix="lfstore-"))
    try:
        for f in first:
            eng.check(f, work)
        t = time.time()
        try:
            r = eng.check("b.lean", work, timeout=120)
            st = r.get("stats") or {}
            ok(r.get("out") == exp["out"] and r.get("code") == exp["code"] and st.get("headerSrc") == "derived",
               f"{tag}: b.lean answered in {time.time() - t:.1f} s, equal to stock "
               f"(header {st.get('headerSrc')}, indexes {st.get('indexSrc')})")
        except EngineGone as ex:
            ok(False, f"{tag}: b.lean not answered in {time.time() - t:.0f} s ({ex.kind})")
    finally:
        eng.close()
        for k, v in saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v


def main():
    run("no priming", {"LEANFAST_PRIME_INDEXES": "0"}, ["a.lean"])
    run("priming busy", {"LEANFAST_TEST_SLOW_INDEX_MS": "15000"}, ["i.lean", "a.lean"])
    print("all ok" if not fails else f"{fails} failed")
    sys.exit(1 if fails else 0)


main()
