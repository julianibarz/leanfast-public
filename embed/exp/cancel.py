#!/usr/bin/env python3
"""Item 5: cancellation latency, cooperative and forced.

For each long-running case: start it, cancel after DELAY seconds, and time from the cancel call to
the return of the check. A case that does not return within WAIT seconds is "not cooperative";
it is then run again with a forced stop after a grace period.
"""
import os, sys, time
from drive import HERE, Embed

CASES = os.path.join(HERE, "cases")
DELAY, WAIT, GRACE_MS = float(os.environ.get("LF_DELAY", "2")), 15.0, 300
ALL = ["long_simp", "long_simp_thm", "long_decide", "long_kernel", "long_dag", "long_interp", "long_native", "long_sleep"]


def cancel_once(e, id, case, timeout):
    e.start(id, case + ".lean")
    time.sleep(DELAY)
    t0 = time.time()
    e.cmd("cancel %d" % id)
    call = e.expect(lambda r: r.get("cancelled") == id, 30)
    try:
        r = e.result(id, timeout)
    except TimeoutError:
        return None, call
    r["wall_after_cancel_ms"] = (time.time() - t0) * 1e3
    return r, call


def main():
    args = sys.argv[1:]
    force = "--no-force" not in args
    cases = [a for a in args if not a.startswith("--")] or ALL
    not_coop = []
    print("cooperative cancel (token set from another thread, %.0f s after start):" % DELAY)
    for case in cases:
        e = Embed(cwd=CASES)
        e.cmd("policy none -")
        lat, calls, n = [], [], 0
        for rep in range(3):
            r, call = cancel_once(e, 10 + rep, case, WAIT)
            calls.append(call["call_us"])
            if r is None:
                break
            n += 1
            lat.append(r["cancel_ms"])
            code, killed = r["code"], r["killed"]
        if n == 3:
            print("  %-14s latency ms %s  (cancel() itself %s us)  code %s" % (
                case, " ".join("%.1f" % x for x in lat), " ".join("%.0f" % x for x in calls), code))
            st = e.stat()
            print("  %-14s still healthy: %s (threads %d)" % ("", e.check(99, "pool_user.lean")["code"] == 0, st["threads"]))
        else:
            print("  %-14s NOT STOPPED within %.0f s of the cancel request" % (case, WAIT))
            not_coop.append(case)
        e.p.kill()

    for mode in (["park", "escape"] if force else []):
        print("forced stop, mode %s, %d ms after the cancel request:" % (mode, GRACE_MS))
        for case in not_coop:
            e = Embed(cwd=CASES)
            e.check(1, "pool_user.lean")
            before = e.stat()
            e.cmd("policy %s %d" % (mode, GRACE_MS))
            res = []
            hung = None
            for rep in range(3):
                try:
                    r, _ = cancel_once(e, 10 + rep, case, WAIT)
                except TimeoutError:
                    hung = rep
                    break
                if r is None:
                    res.append(None)
                    break
                res.append(r)
            if hung is not None:
                print("  %-14s PROCESS HUNG at repetition %d: cancel() itself never returned (%d earlier stops: %s)" % (
                    case, hung + 1, len(res), " ".join("%.1f" % r["cancel_ms"] for r in res)))
            elif None in res:
                print("  %-14s NOT STOPPED" % case)
            else:
                after = e.stat()
                ok = e.check(99, "pool_user.lean")
                print("  %-14s cancel-to-return ms %s; signal-to-stop ms %s; killed %s; threads %d -> %d; rss %d -> %d MB; next check ok: %s" % (
                    case, " ".join("%.1f" % r["cancel_ms"] for r in res), " ".join("%.2f" % r["kill_ms"] for r in res),
                    [r["killed"] for r in res], before["threads"], after["threads"],
                    before["rss_kb"] >> 10, after["rss_kb"] >> 10, ok["code"] == 0 and not ok["fallback"]))
            e.p.kill()


if __name__ == "__main__":
    main()
