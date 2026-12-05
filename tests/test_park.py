#!/usr/bin/env python3
"""A given-up check's threads are parked at their next slow allocation (`lf_alloc_slow_hook`, runtime
series patch 5), so a check that ignores its cancellation in an allocation loop stops growing the process.

  LF_SERVER=<leanfastd linked with LF_STATIC_LEAN=1 LF_LEANRT_ARCHIVE=.../leanrt-p5/libleanrt.a> \\
    python3 tests/test_park.py

* `grow.lean` allocates without bound in a pool task (a list it keeps), which never looks at the cancel
  request; its check thread waits for the task (and is stopped by the kill ladder, which does not reach
  the task's thread). At its timeout (2 s) it is cancelled, after the grace
  (1 s) given up, and the task's thread is parked at its next slow allocation.
* From then on the footprint stays (less than 64 MB more over 4 s), status counts the parked thread, and
  the server goes on answering: `plain.lean` gets stock's answer.
A server whose runtime has no hook does not park: the check reports that and fails.
"""
import json, os, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
from test_crash import Servers, client, stock, start_with_optional

GROW = """def grow : Nat → List Nat → Nat
  | 0, acc => acc.length
  | n+1, acc => grow n (n :: acc)

#eval show IO Unit from do
  -- the loop runs in the task: its length is known only there (a strict `pure (grow …)` would run
  -- on the check thread, which the kill ladder stops by itself)
  let t ← IO.asTask do
    let n ← IO.monoMsNow
    return grow (150000000 + n % 2) []
  match ← IO.wait t with
  | .ok n => IO.println n
  | .error e => throw e
"""
PLAIN = "theorem p : 1 + 1 = 2 := rfl\n#check p\n"
MB = 1 << 20
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def main():
    top = tempfile.mkdtemp(prefix="lfpark-")
    for n, t in (("grow.lean", GROW), ("plain.lean", PLAIN)):
        open(os.path.join(top, n), "w").write(t)
    s = Servers(top)
    cfg = json.load(open(s.cfg))
    # the memory limits stay out of it; the abort limit guards the machine if nothing parks
    cfg.update(timeout_s=2, cancel_grace_s=1, memory_soft_gb=0, memory_hard_gb=0, memory_abort_gb=8, memory_check_gb=0)
    json.dump(cfg, open(s.cfg, "w"))
    # a server that gives a check cut at its timeout a longer grace when memory is not urgent
    # (`cancel_grace_no_memory_s`, 30 s): the same 1 s here, or the task runs to its end first
    start_with_optional(s, cancel_grace_no_memory_s=1)
    st = lambda: json.loads(s.ctl("status"))
    got = {}
    t = threading.Thread(target=client, args=(top, "grow.lean", got))
    t.start()
    while t.is_alive():
        if os.environ.get("LF_PARK_TRACE"):
            m = st()["memory"]
            print(f"  footprint {m['footprint_bytes'] // MB} MB, given up {m.get('given_up')}, parked {m.get('parked_threads')}", flush=True)
        time.sleep(0.5)
    t.join(120)
    code, out, err, took = got.get("grow.lean", (None, "", "", 0))
    check(code == 124 and "timeout" in err, f"grow.lean: killed at its timeout (code {code}, {err.strip()[:200]!r}, {took:.1f} s)")
    end = time.time() + 20
    # cumulative: the given-up thread is forgotten when its engine call returns
    while time.time() < end and st()["counters"].get("lost_threads", 0) < 1:
        time.sleep(0.1)
    check(st()["counters"].get("lost_threads", 0) >= 1, "its thread was given up")
    end = time.time() + 10
    while time.time() < end and st()["memory"].get("parked_threads", 0) < 1:
        time.sleep(0.1)
    m = st()["memory"]
    if os.environ.get("LF_PARK_TRACE"):
        for _ in range(10):
            m = st()["memory"]
            print(f"  footprint {m['footprint_bytes'] // MB} MB, parked {m.get('parked_threads')}", flush=True)
            time.sleep(0.3)
    m = st()["memory"]
    check(m.get("parked_threads", 0) >= 1, f"status counts a parked thread ({m.get('parked_threads')})")
    # what was in flight when the thread parked (the check thread's unwinding, pages already handed
    # out) lands within about 1 s: measured 20-65 MB, flat after it
    time.sleep(1)
    a = st()["memory"]["footprint_bytes"]
    time.sleep(4)
    b = st()["memory"]["footprint_bytes"]
    check(b - a < 64 * MB, f"the footprint stays: {a // MB} MB, 4 s later {b // MB} MB")
    want = stock(top, "plain.lean")
    client(top, "plain.lean", got)
    code, out, _, _ = got["plain.lean"]
    check((code, out) == want, f"plain.lean afterwards: stock's answer (code {code})")
    s.ctl("shutdown")
    s.wait_death(30)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
