#!/usr/bin/env python3
"""The tactic memo's budget and its files (LEANFAST_TACTIC_MEMO=1).

  python3 tests/test_tactic_memo_store.py

1. budget: with LEANFAST_TACTIC_MEMO_BYTES small, the status field `tactic_memo` shows evictions and
   bytes within the budget, and outputs still equal stock.
2. restart: an engine checks the first version of vieta10 (tests/test_tactic_memo.py) and writes its
   entries under STORE/tactics; a new engine on the same store maps them and answers the eight
   unchanged calls of the second version; output equals stock.
"""
import json, os, subprocess, sys, tempfile, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
work = tempfile.mkdtemp(prefix="lftms-")
import atexit, shutil as _sh
atexit.register(_sh.rmtree, work, True)
LOG = os.path.join(work, "tactics.jsonl")
os.environ["LEANFAST_TACTIC_MEMO"] = "1"
os.environ["LEANFAST_TACTIC_LOG"] = LOG
os.environ["LEANFAST_TACTIC_MEMO_MIN_MS"] = "0"
from lfharness import Engine, _run_stock  # noqa: E402

src = open(os.path.join(HERE, "test_tactic_memo.py")).read()
ns = {}
exec(src[src.index("# the shape of vieta_step"):src.index("CASES = {")], ns)
V10A, V10B = ns["V10A"], ns["V10B"]
fails = 0


def ok(cond, what):
    global fails
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    fails += not cond


def hits():
    return sum(1 for l in open(LOG) if json.loads(l).get("memo") == "hit") if os.path.exists(LOG) else 0


def check(eng, text, d):
    open(os.path.join(d, "v.lean"), "w").write(text)
    exp = _run_stock("v.lean", d)
    h0 = hits()
    r = eng.check("v.lean", d)
    return r.get("out") == exp["out"] and r.get("code") == exp["code"], hits() - h0


def status(eng):
    return eng._ask({"op": "status"}, 60).get("tactic_memo", {})


def main():
    # 1. budget
    os.environ["LEANFAST_TACTIC_MEMO_BYTES"] = "200000"
    d = tempfile.mkdtemp(dir=work)
    eng = Engine(tempfile.mkdtemp(prefix="lfstore-", dir=work))
    try:
        same1, _ = check(eng, V10A, d)
        same2, n = check(eng, V10B, d)
        st = status(eng)
    finally:
        eng.close()
    del os.environ["LEANFAST_TACTIC_MEMO_BYTES"]
    ok(same1 and same2, "budget: both versions equal stock")
    ok(st.get("evicted", 0) > 0 and 0 < st.get("bytes", 1 << 40) <= 200000,
       f"budget: entries evicted, bytes within the budget ({st}, answers {n})")
    # 2. restart
    store = tempfile.mkdtemp(prefix="lfstore-", dir=work)
    d = tempfile.mkdtemp(dir=work)
    eng = Engine(store)
    try:
        same1, _ = check(eng, V10A, d)
        end = time.time() + 30
        while time.time() < end and status(eng).get("pending", 1) > 0:
            time.sleep(0.1)
        st1 = status(eng)
    finally:
        eng.close()
    segs = [f for f in os.listdir(os.path.join(store, "tactics"))] if os.path.isdir(os.path.join(store, "tactics")) else []
    ok(same1 and any(f.endswith(".lftm") for f in segs) and not any(".tmp" in f for f in segs),
       f"restart: the first engine wrote a segment ({segs}, {st1})")
    eng = Engine(store)
    try:
        st2 = status(eng)
        same2, n = check(eng, V10B, d)
    finally:
        eng.close()
    ok(st2.get("segments", 0) >= 1 and st2.get("entries", 0) >= 10, f"restart: the new engine mapped them ({st2})")
    ok(same2 and n == 8, f"restart: the eight unchanged calls answered from disk (answers {n}, same {same2})")
    print("all ok" if not fails else f"{fails} failed")
    sys.exit(1 if fails else 0)


main()
