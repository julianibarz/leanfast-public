#!/usr/bin/env python3
"""Given-up checks whose threads are all parked (inert) do not count toward the watchdog's limit of
given-up threads (`watchdog_abandoned_threads`, 3): the server keeps its warm state.

  LF_SERVER=<leanfastd linked with LF_STATIC_LEAN=1 LF_LEANRT_ARCHIVE=.../leanrt-p6/libleanrt.a> \\
    python3 tests/test_inert.py

The soak's "did not stop when cancelled" pattern: a tactic block (`run_tac`) whose loop allocates and
never looks at the cancel runs in a pool task; the check thread waits for that task in a futex. At the
timeout (6 s) each check is cancelled, after the grace (2 s) given up; the engine's stop is refused
(the check thread is in libc, waiting), so the engine counts it given up. The pool thread parks at
its next slow allocation (`lf_alloc_slow_hook`), and from then on every thread of the check waits in a
futex: once they use no processor over 1 s, the engine's reaper calls the check inert and no longer
counts it.

* four such checks at once, more than the limit of 3: no restart; a few seconds after the grace the
  server uses no processor (nothing of them runs), every check the engine gave up on is inert, and their
  pool threads are parked (also those of a check whose check thread returned after its cancel);
* the log has, per given-up check, where its threads were (state and function) and the stop's refusals
  by reason;
* the server answers a plain check afterwards as stock does.
The bound: a cancelled check that allocates is parked within cancel_grace_s + 0.5 s (the stop) and counts
as inert 1 s after that; one that never allocates stays counted, and the watchdog restarts the server
as the last resort.
"""
import json, os, shutil, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from test_crash import Servers, client, stock

TAC = """import Lean
open Lean Elab Tactic
def grow : Nat → List Nat → Nat
  | 0, acc => acc.length
  | n+1, acc => grow n (n :: acc)
theorem t{k} : True := by
  run_tac do
    let n := grow 400000000 []
    if n == 3 then throwError "no"
  trivial
"""
PLAIN = "theorem p : 1 + 1 = 2 := rfl\n#check p\n"
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def main():
    top = tempfile.mkdtemp(prefix="lfinert-")
    names = [f"tac{k}.lean" for k in range(1, 5)]
    for k, n in enumerate(names, 1):
        open(os.path.join(top, n), "w").write(TAC.replace("{k}", str(k)))
    open(os.path.join(top, "plain.lean"), "w").write(PLAIN)
    s = Servers(top)
    cfg = json.load(open(s.cfg))
    cfg.update(concurrency=4, timeout_s=6, cancel_grace_s=2, memory_soft_gb=0, memory_hard_gb=0,
               memory_abort_gb=14, memory_check_gb=0, watchdog_abandoned_threads=3)
    json.dump(cfg, open(s.cfg, "w"))
    s.start()
    st = lambda: json.loads(s.ctl("status"))
    got = {}
    ts = [threading.Thread(target=client, args=(top, n, got)) for n in names]
    for t in ts:
        t.start()
    for t in ts:
        t.join(120)
    for n in names:
        code, _, err, took = got.get(n, (None, "", "", 0))
        check(code == 124, f"{n}: killed at its timeout (code {code}, {err.strip()[:100]!r}, {took:.1f} s)")
    # Each check ends one of three ways: its check thread returns after the cancel (the frontend stops
    # waiting for the task) and its pool threads still at work are marked to park ("orphan_marks"); it is
    # given up, refused by the stop, and goes inert once its threads are parked; or the stop catches its
    # check thread in Lean code. Either way, within cancel_grace_s + 0.5 s + 1 s of the cancel (plus a
    # poll) nothing of it runs any more.
    def cpu_s():
        f = open(f"/proc/{s.p.pid}/stat").read().rsplit(")", 1)[1].split()
        return (int(f[11]) + int(f[12])) / os.sysconf("SC_CLK_TCK")
    # Lean's own frontend work for the files (not tagged for any check) may run on a while after the
    # cancels: the quiet moment is waited for, at most 30 s.
    t0 = time.time()
    while True:
        a = cpu_s()
        time.sleep(3)
        used = cpu_s() - a
        if used < 0.5 or time.time() - t0 > 30:
            break
    quiet_after = time.time() - t0
    eng = st().get("engine") or {}
    eng = eng.get("own", eng)
    c = st()["counters"]
    if os.environ.get("LF_INERT_TRACE"):
        print(json.dumps(st())[:3000])
    seen = {k: eng.get(k) for k in ('threads_stopped', 'threads_given_up', 'threads_inert', 'threads_stopped_later', 'threads_ended_later', 'lean_alloc_parked_threads', 'stop_refusals_by_reason')}
    seen["orphan_marks"] = c.get("orphan_marks")
    check(used < 0.5, f"nothing of the four runs any more ({quiet_after:.0f} s after the answers: {used:.2f} s of processor in 3 s; {seen})")
    check(eng.get("threads_given_up", 0) == eng.get("threads_inert", 0) + eng.get("threads_stopped_later", 0) + eng.get("threads_ended_later", 0),
          "every check given up by the engine is inert, or was stopped or ended since")
    check(eng.get("lean_alloc_parked_threads", 0) >= 4, f"their pool threads parked ({eng.get('lean_alloc_parked_threads')})")
    time.sleep(8)
    alive = s.p.poll() is None and s.ctl("ping").strip() == "pong"
    log = s.log_text()
    check(alive and s.n == 1 and "exiting with status" not in log, "no watchdog restart")
    given = log.count(" given up; its threads: ")
    check(given == 0 or "engine: check " in log, "a stop's signals and refusals by reason are in the log")
    check(eng.get("threads_given_up", 0) == 0 or "inert, not counted" in log, "the log says when a check went inert")
    check("thread(s) of given-up checks parked at an allocation" in log, "the log says when threads park")
    want = stock(top, "plain.lean")
    client(top, "plain.lean", got)
    code, out, _, _ = got["plain.lean"]
    check((code, out) == want, f"plain.lean afterwards: stock's answer (code {code})")
    s.ctl("shutdown")
    s.wait_death(30)
    if failures:
        print(log[-4000:])
    else:
        shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
