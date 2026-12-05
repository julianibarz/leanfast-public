#!/usr/bin/env python3
"""A check thread that could not be stopped when asked is stopped later (the reaper), through `lfembed serve`.

1. An `#eval` that sleeps three seconds and then loops: `kill` after one second finds the thread inside
   libc every time and gives up (the check is answered "abandoned"). Once the loop has started the reaper
   stops the thread: it counts as stopped, no longer as given up, and the process uses no more CPU.
2. An `#eval` that only sleeps: given up the same way; it ends by itself and is counted as ended.
A small check afterwards gives its normal output.
"""
import os, shutil, sys, tempfile, time
from drive import Embed, stock

SPIN = "def spin (n acc : Nat) : Nat :=\n  match n with\n  | 0 => acc\n  | n + 1 => spin n (acc ^^^ n)\n\n"
failures = []


def ok(cond, what):
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    if not cond: failures.append(what)


def main():
    top = tempfile.mkdtemp(prefix="lfreap-")

    def put(name, text):
        d = os.path.join(top, name)
        os.makedirs(d, exist_ok=True)
        open(os.path.join(d, "t.lean"), "w").write(text)
        return d

    e = Embed(store=os.path.join(top, "store"), cwd="/")
    e.cmd("policy park -")
    tiny = put("tiny", "#eval 1 + 1\n")
    e.check(1, "t.lean", tiny)

    d = put("sleep_spin", SPIN + "#eval show IO Nat from do\n  IO.sleep 3000\n  pure (spin 4000000000 0)\n")
    t0 = time.time()
    e.start(2, "t.lean", d)
    time.sleep(1.0)
    e.cmd("kill 2")
    r = e.result(2, 60)
    st = e.stat()
    ok(r["abandoned"] and not r["killed"] and st["abandoned"] == 1,
       f"asleep in libc when asked: abandoned={r['abandoned']} after {r['attempts']} tries ({r['refusals']} refused); "
       f"given up and still there: {st['abandoned']}")
    time.sleep(max(0, 4.5 - (time.time() - t0)))
    st = e.stat()
    eng = st["engine"]
    time.sleep(1.0)
    cpu = e.stat()["utime_ms"] - st["utime_ms"]
    ok(st["abandoned"] == 0 and st["killed"] == 1 and eng["threads_stopped_later"] == 1 and cpu < 300,
       f"once it computed: stopped later={eng['threads_stopped_later']}, still given up={st['abandoned']}, "
       f"stopped in all={st['killed']}; CPU in the next second {cpu:.0f} ms")

    d = put("sleep", "#eval show IO Nat from do\n  IO.sleep 3000\n  pure 1\n")
    t0 = time.time()
    e.start(3, "t.lean", d)
    time.sleep(1.0)
    e.cmd("kill 3")
    r = e.result(3, 60)
    time.sleep(max(0, 4.5 - (time.time() - t0)))
    st = e.stat()
    ok(r["abandoned"] and st["engine"]["threads_ended_later"] == 1 and st["abandoned"] == 0,
       f"a check that only slept: abandoned={r['abandoned']}, ended later={st['engine']['threads_ended_later']}, "
       f"still given up={st['abandoned']}")

    r = e.check(4, "t.lean", tiny)
    exp = stock("t.lean", tiny)
    ok(not r["fallback"] and r["out"] == exp["out"] and r["code"] == exp["code"], f"a check afterwards: {r['out']!r}")
    e.close()
    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
