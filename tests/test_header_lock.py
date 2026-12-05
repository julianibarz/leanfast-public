#!/usr/bin/env python3
"""Header passes of concurrent checks in the embedded engine (`lfembed serve`), timed with the statistics
`headerMs`, `lockWaitMs`, `importWaitMs`.

  LF_EMBED=embed/target/release/lfembed python3 tests/test_header_lock.py

1. Different headers: while one check imports `Lean` for the first time, a check whose header the engine
   already holds starts. It must not wait for that import (`lockWaitMs` and `headerMs` small, and it is
   answered before the import ends). Two headers that both need a full import still take turns in
   `Leanfast.Image`'s import queue: that shows as `importWaitMs`, not `lockWaitMs` (printed only).
2. The same header, not yet loaded, needed by two checks at once: one load (one check shows it, the other
   finds the header in the engine's memory after waiting for it).
3. Cancel while waiting for another check's load of the same header: the cancelled check is answered at
   once (within CANCEL_BOUND_S: the path has no timer, so only scheduling delays it); the loading check
   gives stock's output. While the load runs, the watchdog's figure (`import_lock_held`) shows it.
4. Kill a check while it loads a header: the thread is not stopped there (given up, then ended by itself;
   or the load ends first, and the check either ends or is stopped after its header pass); a later check
   of that header gives stock's output and the watchdog's figure is clear again.
Every output that is compared must equal stock's.
"""
import json, os, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "../embed/exp"))
from drive import Embed, stock  # noqa: E402

failures = []
# see step 3
CANCEL_BOUND_S = 2.0


def ok(cond, what):
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    if not cond:
        failures.append(what)


def figures(r):
    st = r.get("stats") or {}
    return {k: st.get(k) for k in ("headerSrc", "headerMs", "importMs", "lockWaitMs", "importWaitMs", "totalMs")} | \
        {"wall": round(r.get("ms", 0)), "declined": st.get("declined")}


def same_as_stock(r, path, cwd, label):
    exp = stock(path, cwd)
    ok(not r.get("fallback") and r.get("out") == exp["out"] and r.get("code") == exp["code"],
       f"{label}: output = stock")


class Timed:
    """Starts checks and records when each reply arrives (seconds since the start of the scenario)."""
    def __init__(self, e):
        self.e, self.t0, self.at = e, time.time(), {}

    def start(self, id, path, cwd):
        self.e.start(id, path, cwd)

    def result(self, id):
        r = self.e.result(id)
        self.at[id] = time.time() - self.t0
        return r


def main():
    top = tempfile.mkdtemp(prefix="lfhlock-")

    def put(name, text):
        d = os.path.join(top, name)
        os.makedirs(d, exist_ok=True)
        open(os.path.join(d, "t.lean"), "w").write(text)
        return d

    body = lambda k: f"def v{k} : Nat := {k}\ntheorem w{k} : v{k} = {k} := rfl\n#eval v{k}\n"
    e = Embed(os.path.join(top, "store"))
    try:
        warm = put("warm", body(0))
        same_as_stock(e.check(1, "t.lean", warm), "t.lean", warm, "warm-up (Init only)")

        # 1. different headers
        lean, init = put("lean", "import Lean\n" + body(1)), put("init", body(2))
        t = Timed(e)
        t.start(10, "t.lean", lean)
        time.sleep(0.15)
        t.start(11, "t.lean", init)
        r11, r10 = t.result(11), t.result(10)
        f10, f11 = figures(r10), figures(r11)
        print("1. import Lean:", json.dumps(f10), f"answered at {t.at[10]:.2f} s")
        print("1. Init only:  ", json.dumps(f11), f"answered at {t.at[11]:.2f} s")
        same_as_stock(r10, "t.lean", lean, "1. import Lean")
        same_as_stock(r11, "t.lean", init, "1. Init only")
        ok(f10["headerSrc"] not in (None, "engine") and (f10["importMs"] or 0) > 300,
           "1. the first check imported Lean (more than 300 ms)")
        ok((f11["lockWaitMs"] or 0) <= 50 and (f11["headerMs"] or 0) <= 100,
           "1. the check with a held header did not wait for the other header's import")
        ok(t.at[11] < t.at[10] and r11["ms"] < (f10["headerMs"] or 0),
           "1. it was answered before that import ended")
        ok((f10["lockWaitMs"] or 0) <= 50, "1. the importing check did not wait either")

        # 1b. two headers that both need a full import: those still take turns (Image's import queue)
        m, h = put("meta", "import Lean.Meta\n" + body(9)), put("http", "import Std.Http\n" + body(10))
        t = Timed(e)
        t.start(12, "t.lean", m)
        t.start(13, "t.lean", h)
        r12, r13 = t.result(12), t.result(13)
        print("1b.", json.dumps(figures(r12)), "\n1b.", json.dumps(figures(r13)))
        same_as_stock(r12, "t.lean", m, "1b. import Lean.Meta")
        same_as_stock(r13, "t.lean", h, "1b. import Std.Http")
        ok(figures(r12)["lockWaitMs"] == 0 and figures(r13)["lockWaitMs"] == 0,
           "1b. neither waited for the other's header pass (only, if at all, in the import queue: importWaitMs)")

        # 2. the same header, twice at once
        a, b = put("std-a", "import Std\n" + body(3)), put("std-b", "import Std\n" + body(4))
        t = Timed(e)
        t.start(20, "t.lean", a)
        t.start(21, "t.lean", b)
        r20, r21 = t.result(20), t.result(21)
        f20, f21 = figures(r20), figures(r21)
        print("2.", json.dumps(f20), "\n2.", json.dumps(f21))
        same_as_stock(r20, "t.lean", a, "2. first")
        same_as_stock(r21, "t.lean", b, "2. second")
        loaders = [f for f in (f20, f21) if f["headerSrc"] != "engine"]
        ok(len(loaders) == 1, "2. one of the two loaded the header, the other found it in the engine")
        waiter = f21 if loaders and loaders[0] is f20 else f20
        ok((waiter["lockWaitMs"] or 0) > 0 and waiter["importMs"] == 0, "2. the other waited for that load")

        # 3. cancel while waiting for the same header; the watchdog's figure during the load
        x, y = put("elab-x", "import Lean.Elab.Command\n" + body(5)), put("elab-y", "import Lean.Elab.Command\n" + body(6))
        t = Timed(e)
        t.start(30, "t.lean", x)
        time.sleep(0.05)
        t.start(31, "t.lean", y)
        time.sleep(0.1)
        held = e.stat().get("import_lock_ms")
        e.cmd("cancel 31")
        c = time.time()
        r31 = t.result(31)
        late = time.time() - c
        r30 = t.result(30)
        print("3. loading:  ", json.dumps(figures(r30)), "\n3. cancelled:", json.dumps(figures(r31)),
              f"answered {late * 1000:.0f} ms after the cancel; import_lock_ms during the load {held}")
        same_as_stock(r30, "t.lean", x, "3. the loading check")
        if figures(r30)["headerSrc"] != "engine":
            ok(held is not None and held > 0, "3. the watchdog sees the load in progress")
        # The cancel path has no timer and no polling: the token's onSet resolves a promise that the
        # waiter's IO.waitAny wakes on, and the decline goes straight back. Its latency is scheduling
        # only (up to 0.7 s seen at load 10-15 on 4 cores); 2 s leaves room for that.
        ok(r31.get("fallback") and late < CANCEL_BOUND_S,
           f"3. the cancelled check was answered as a decline {late * 1000:.0f} ms after the cancel "
           f"(bound {CANCEL_BOUND_S * 1000:.0f} ms)")
        e.idle()
        ok(e.stat().get("import_lock_ms") is None, "3. nothing held afterwards")

        # 4. kill during a load
        z = put("kill", "import Lake\n" + body(7))
        e.start(40, "t.lean", z)
        time.sleep(0.1)
        e.cmd("kill 40")
        r40 = e.result(40)
        print("4. killed during its load:",
              json.dumps({k: r40.get(k) for k in ("fallback", "killed", "abandoned", "attempts", "refusals", "kill_ms", "ms")}),
              json.dumps(figures(r40)))
        e.idle()
        deadline = time.time() + 60
        while e.stat().get("import_lock_ms") is not None and time.time() < deadline:
            time.sleep(0.2)
        st = e.stat()
        ok(st.get("import_lock_ms") is None, "4. the load ended; nothing held")
        z2 = put("kill-after", "import Lake\n" + body(8))
        r41 = e.check(41, "t.lean", z2)
        print("4. that header afterwards:", json.dumps(figures(r41)))
        same_as_stock(r41, "t.lean", z2, "4. a check of that header afterwards")
        if r40.get("killed"):
            # The stop keeps trying for half a second and the header pass refuses it; a load that
            # ends within that time leaves the check killable, and it is stopped after the pass (the
            # loaded header is then in the engine). Stopped at the first signal, with no refusal, it
            # had not begun the pass (possible when the machine is loaded).
            after = (r40.get("attempts") or 0) > 1 and figures(r41)["headerSrc"] == "engine"
            before = r40.get("attempts") == 1 and not r40.get("refusals")
            ok(after or before, "4. stopped by force, but outside the header pass ("
               + ("after it: the header was loaded" if after else "before it" if before else "inside it?") + ")")
        elif r40.get("fallback"):
            ok(r40.get("abandoned"), "4. the thread was not stopped inside the header pass (given up on)")
        else:
            same_as_stock(r40, "t.lean", z, "4. the load ended before the kill could act")
        e.cmd("healthy 2000")
        h = e.expect(lambda r: "healthy" in r, 30)
        ok(h.get("healthy") is True, "4. the engine answers the probe")
    finally:
        e.close()
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
