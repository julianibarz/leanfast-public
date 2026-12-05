#!/usr/bin/env python3
"""A given-up check's thread is not parked while it holds a lock: it parks at a later slow allocation with
nothing held (embed/src/threadmem.rs `lf_alloc_slow_hook`, lf_shim_holds: lf_locks.c's count of the
pthread, shared-mutex and static-init guard calls of the static link).

  LF_SERVER=<static leanfastd> python3 tests/test_park_held.py

fA3 (comb6 gate run): threads of cancelled checks parked at allocations, and a header pass waited 300 s
until the watchdog restarted the server. A thread parked with a lock held leaves it held for good: every
thread that wants it waits. The careful stop already refused such a thread (reason "counted lock"); the
allocation park did not look. A taken Lean reference (`IO.Ref.modify` over an allocation) is the
runtime's own deferral (lr_refs' reference window), not tested here.

`held.lean` loops in a pool task: 300 ms in `Std.Mutex.atomically` allocating list cells all the while
(slow allocations with the mutex's pthread lock held: the give-up almost always comes there), then 5000
cells outside it. It never looks at its
cancellation; at its timeout (2 s) it is cancelled, after the grace (1 s) given up. Then:
* its thread parks (status memory.parked_threads),
* parks were put off because the thread held the lock (memory.parks_deferred_held), and
* `held2.lean`, the same in a second check, parks too, and `plain.lean` gets stock's answer.
"""
import json, os, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
from test_crash import Servers, client, stock, start_with_optional  # noqa: E402

HELD = """import Std.Sync.Mutex

/-- Allocates list cells (small objects: the runtime parks on the small-object slow path only) until
`stopAt`. -/
partial def churn (stopAt : Nat) (acc : Nat) : IO Nat := do
  let a := (List.range (20000 + acc % 2)).toArray.size
  if (← IO.monoMsNow) ≥ stopAt then return acc + a else churn stopAt (acc % 7 + a)

def loop (m : Std.Mutex Nat) (s : IO.Ref (Array Nat)) : Nat → IO Nat
  | 0 => m.atomically get
  | n+1 => do
    -- 300 ms with the mutex held, allocating all the while
    m.atomically do
      let t ← IO.monoMsNow
      let a ← churn (t + 300) (← get)
      set a
    -- then a few slow allocations without it (the thread parks at one of these)
    s.set (List.range (5000 + n % 2)).toArray
    loop m s n

#eval show IO Unit from do
  let t ← IO.asTask do
    let m ← Std.Mutex.new 0
    let s ← IO.mkRef #[]
    loop m s (1000000000 + (← IO.monoMsNow) % 2)
  match ← IO.wait t with
  | .ok n => IO.println n
  | .error e => throw e
"""
PLAIN = "theorem p : 1 + 1 = 2 := rfl\n#check p\n"
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def main():
    top = tempfile.mkdtemp(prefix="lfheld-")
    for n, t in (("held.lean", HELD), ("held2.lean", HELD + "-- again\n"), ("plain.lean", PLAIN)):
        open(os.path.join(top, n), "w").write(t)
    s = Servers(top)
    cfg = json.load(open(s.cfg))
    cfg.update(timeout_s=2, cancel_grace_s=1, memory_soft_gb=0, memory_hard_gb=0, memory_abort_gb=8, memory_check_gb=0)
    json.dump(cfg, open(s.cfg, "w"))
    start_with_optional(s, cancel_grace_no_memory_s=1)
    st = lambda: json.loads(s.ctl("status"))
    try:
        for name, n in (("held.lean", 1), ("held2.lean", 2)):
            got = {}
            client(top, name, got)
            code, _, err, took = got.get(name, (None, "", "", 0))
            check(code == 124, f"{name}: answered at its timeout (code {code}, {err.strip()[:120]!r}, {took:.1f} s)")
            # a thread that holds the lock for most of its slow allocations parks at one of the others
            end = time.time() + 30
            while time.time() < end and st()["memory"].get("parked_threads", 0) < n:
                time.sleep(0.1)
            m = st()["memory"]
            check(m.get("parked_threads", 0) >= n, f"{name}: its thread parked ({m.get('parked_threads')} parked)")
        m = st()["memory"]
        check(m.get("parks_deferred_held", 0) >= 1,
              f"parks put off while a lock was held: {m.get('parks_deferred_held')}")
        want = stock(top, "plain.lean")
        got = {}
        client(top, "plain.lean", got)
        code, out, _, _ = got["plain.lean"]
        check((code, out) == want, f"plain.lean afterwards: stock's answer (code {code})")
        if failures:
            for line in s.log_text().splitlines():
                if "check " in line and any(k in line for k in ("given up", "park", "stop", "returned", "inert", "reclaim")):
                    print("     " + line[:260])
    finally:
        s.ctl("shutdown")
        s.wait_death(30)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
