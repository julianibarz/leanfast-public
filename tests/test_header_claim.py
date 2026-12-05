#!/usr/bin/env python3
"""A check stopped by force, given up, or cancelled while its header is being loaded for it leaves no
claim on that header behind: a later check of the same header is answered within a bound and equals
stock (`Leanfast.Engine.check`, `Engine.loading`).

  LF_EMBED=embed/target-static/release/lfembed python3 tests/test_header_claim.py [ROUNDS]

The header pass (embed/src/engine.rs `check_body_inner`) loads a header where no stop can reach it; the
check after it, which can be stopped, loads it again when the header was let go in between
(`release_memory`) or was not kept (a header with messages, a static module that imports a mutable one).
Two test switches make that happen at will: LEANFAST_TEST_RELOAD_HEADER=MARK (a check whose text contains
MARK does not look its header up, as if it had been let go) and LEANFAST_TEST_LOAD_SPIN_MS=SPIN (that
load runs SPIN ms longer, the claim held). Each round:
1. `claimer.lean` (with MARK) starts; once the engine's status shows a header load in progress
   (`header_loads`), `release` lets go of every header (so the next check must load it again too);
2. the claimer is stopped: `kill` (policy park: a forced stop, or the check given up when the stop is
   refused for 500 ms) in odd rounds, `cancel` with a 300 ms grace (then the forced stop) in even ones;
3. `second.lean` (the same header) must be answered within SPIN + BOUND_S, with stock's output, and the
   engine must show no header load afterwards.
Before the fix the claim was the claimer thread's: stopped in the load, it kept it, and step 3 waited
until it was cancelled.
"""
import json, os, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "../embed/exp"))
from drive import Embed, stock  # noqa: E402

ROUNDS = int(sys.argv[1]) if len(sys.argv) > 1 else 6
SPIN_MS = 3000
BOUND_S = 30.0
MARK = "@@lf-reload-header@@"
failures = []


def ok(cond, what):
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    if not cond:
        failures.append(what)


def engine_stat(e):
    return e.stat().get("engine") or {}


def wait_until(pred, timeout, every=0.05):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        time.sleep(every)
    return None


def main():
    top = tempfile.mkdtemp(prefix="lfhclaim-")
    body = "def v : Nat := 7\ntheorem w : v = 7 := rfl\n#eval v + 35\n"

    def put(name, text):
        d = os.path.join(top, name)
        os.makedirs(d, exist_ok=True)
        open(os.path.join(d, "t.lean"), "w").write(text)
        return d

    claimer = put("claimer", f"import Lean\n-- {MARK}\n" + body)
    second = put("second", "import Lean\n" + body)
    exp_c, exp_s = stock("t.lean", claimer), stock("t.lean", second)
    e = Embed(os.path.join(top, "store"),
              env={"LEANFAST_TEST_RELOAD_HEADER": MARK, "LEANFAST_TEST_LOAD_SPIN_MS": str(SPIN_MS)})
    try:
        e.cmd("policy park -")
        r = e.check(1, "t.lean", second)
        ok(not r.get("fallback") and r.get("out") == exp_s["out"] and r.get("code") == exp_s["code"],
           "warm-up: second.lean = stock")
        r = e.check(2, "t.lean", claimer)
        ok(not r.get("fallback") and r.get("out") == exp_c["out"] and r.get("code") == exp_c["code"]
           and (r.get("stats") or {}).get("headerSrc") != "engine",
           f"undisturbed: claimer.lean = stock, its header loaded again by the check "
           f"(headerSrc {(r.get('stats') or {}).get('headerSrc')}, {r.get('ms', 0):.0f} ms)")
        worst = 0.0
        outcomes = []
        for k in range(1, ROUNDS + 1):
            how = "kill" if k % 2 else "cancel"
            e.cmd("policy park -" if how == "kill" else "policy park 300")
            cid, sid = 100 + k, 200 + k
            e.start(cid, "t.lean", claimer)
            held = wait_until(lambda: engine_stat(e).get("header_loads", 0) >= 1, 60)
            if not held:
                ok(False, f"round {k}: no header load in progress was seen")
                break
            rel0 = engine_stat(e).get("releases", 0)
            e.cmd("release")
            e.expect(lambda x: x.get("release"), 30)
            wait_until(lambda: engine_stat(e).get("releases", 0) > rel0, 30)
            e.cmd(f"{how} {cid}")
            rc = e.result(cid, 120)
            t = time.time()
            e.start(sid, "t.lean", second)
            try:
                rs = e.result(sid, SPIN_MS / 1000 + BOUND_S)
            except TimeoutError:
                rs = None
            dt = time.time() - t
            worst = max(worst, dt)
            outcome = {"how": how, "killed": rc.get("killed"), "abandoned": rc.get("abandoned"),
                       "fallback": rc.get("fallback"), "declined": (rc.get("stats") or {}).get("declined"),
                       "second_s": round(dt, 2)}
            outcomes.append(outcome)
            print(f"  round {k}: claimer {json.dumps(outcome)}", flush=True)
            if rs is None:
                ok(False, f"round {k} ({how}): second.lean not answered within {SPIN_MS / 1000 + BOUND_S:.0f} s "
                          f"(header_loads {engine_stat(e).get('header_loads')})")
                break
            ok(not rs.get("fallback") and rs.get("out") == exp_s["out"] and rs.get("code") == exp_s["code"],
               f"round {k} ({how}): second.lean = stock, answered in {dt:.2f} s")
            clear = wait_until(lambda: engine_stat(e).get("header_loads", 1) == 0, 10, 0.2)
            ok(clear, f"round {k}: no header load left in progress")
        ok(len(outcomes) == ROUNDS, f"{len(outcomes)} of {ROUNDS} rounds; worst second check {worst:.2f} s")
        kinds = {"killed": sum(1 for o in outcomes if o["killed"]),
                 "given up": sum(1 for o in outcomes if o["abandoned"]),
                 "declined (cancelled)": sum(1 for o in outcomes if o["fallback"] and not o["killed"] and not o["abandoned"])}
        print("  claimer outcomes: " + ", ".join(f"{k} {v}" for k, v in kinds.items()), flush=True)
        e.cmd("healthy 2000")
        h = e.expect(lambda r: "healthy" in r, 30)
        ok(h.get("healthy") is True, "the engine answers the probe")
    finally:
        e.close()
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
