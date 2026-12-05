#!/usr/bin/env python3
"""A check thread stopped by force holds none of the engine's shared references, so a later
`_leanfast_indexes.lean` still answers.

  python3 tests/test_index_wait_kill.py

Runs the host server (engine "embedded", `cancel_grace_s` 1). Steps:

1. `hold.lean` (`import Lean`) carries the mark of `LEANFAST_TEST_HOLD_INDEX_REFS`. After its header, in
   the window where a check may be stopped by force, it takes the index sets' reference out and puts it
   back, for ever (`Image.testHoldIndexRefs`). So it ignores its cancel.
2. It is cancelled (`leanfastd cancel ID`). After the grace period the server gives its thread up and
   stops it by force.
3. `_leanfast_indexes.lean` waits until no index set is queued or being built: it must answer.

Before the fix, the careful stop's probe (`lf_engine_probe`) read only the engine's header and state
tables, so a thread could be left stopped with another shared reference taken out. Every later read of
that reference spun for ever: here the waiting file's header pass, and the priming thread. The process
was busy spinning, so the stall detector saw no quiet process. Now the probe reads every process-wide
reference of the engine and of `Image` (`Engine.probeShared`). When the thread is stopped holding one,
the probe does not come back, and the thread is resumed and stopped again elsewhere.
"""
import json, os, subprocess, sys, tempfile, threading, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
from test_crash import Servers, client, SERVER  # noqa: E402

MARK = "lf-test-hold-index-refs-5c1e"
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def status(s):
    try:
        r = subprocess.run([SERVER, "status", "--config", s.cfg], capture_output=True, text=True, timeout=30)
        return json.loads(r.stdout)
    except (ValueError, subprocess.TimeoutExpired):
        return {}


def cpu_s(pid):
    f = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
    return (int(f[11]) + int(f[12])) / os.sysconf("SC_CLK_TCK")


def main():
    top = tempfile.mkdtemp(prefix="lfiwk-")
    files = {"hold.lean": f'import Lean\ndef mark := "{MARK}"\n', "_leanfast_indexes.lean": ""}
    for n, t in files.items():
        open(os.path.join(top, n), "w").write(t)
    os.environ["LEANFAST_TEST_HOLD_INDEX_REFS"] = MARK
    s = Servers(top)
    cfg = json.load(open(s.cfg))
    cfg.update(cancel_grace_s=1)
    json.dump(cfg, open(s.cfg, "w"))
    s.start()
    got = {}
    try:
        hold = threading.Thread(target=client, args=(top, "hold.lean", got))
        hold.start()
        hid, end = None, time.time() + 120
        while time.time() < end and hid is None:
            for c in status(s).get("checks", []):
                if c.get("file", "").endswith("hold.lean") and c.get("running_s", 0) >= 2:
                    hid = c["id"]
            time.sleep(0.2)
        check(hid is not None, f"hold.lean running ({hid})")
        if hid is not None:
            subprocess.run([SERVER, "cancel", str(hid), "--config", s.cfg], capture_output=True, timeout=30)
        hold.join(60)
        check(not hold.is_alive() and s.wait_log("given up", 10),
              f"hold.lean answered after its cancel, its thread given up ({got.get('hold.lean', ('-',))[0]})")
        # stopped by force by the scheduler's ladder or, later, by the reaper
        stopped, end = 0, time.time() + 30
        while time.time() < end and not stopped:
            stopped = (status(s).get("engine") or {}).get("killed_threads", 0)
            time.sleep(0.2)
        check(stopped >= 1, f"its thread stopped by force ({stopped})")
        t = threading.Thread(target=client, args=(top, "_leanfast_indexes.lean", got))
        t0, c0 = time.time(), cpu_s(s.p.pid)
        t.start()
        t.join(90)
        took = time.time() - t0
        # a reader spinning on a reference taken out by the stopped thread keeps a core busy
        print(f"  server CPU during the wait: {cpu_s(s.p.pid) - c0:.1f} s in {took:.1f} s")
        code = got.get("_leanfast_indexes.lean", (None,))[0]
        check(not t.is_alive() and code == 0, f"_leanfast_indexes.lean answered in {took:.1f} s (code {code})")
    finally:
        s.p.kill()
        s.p.wait()
    if failures:
        print(f"{len(failures)} failed")
        sys.exit(1)
    print("all ok")


main()
