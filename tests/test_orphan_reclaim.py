#!/usr/bin/env python3
"""A check that returns after its cancel while a task of Lean's pool still works for it (an orphan):
its memory is reclaimed once the task has parked.

    LF_SERVER=... LF_CLIENT=... LF_ENGINE=... python3 tests/test_orphan_reclaim.py

needs a runtime with tag reclaim (lr_alloc_tag_reclaim). orphan.lean starts a task that keeps building a
list and is never waited for, then sleeps in short commands: at its timeout the check thread stops between
commands and returns, while the task still runs and allocates. The host marks the task's thread to park
at its next allocation (`orphans_of`); once it has parked it is inert and the tag would be released, after
which a reclaim does nothing (runtime docs/reclaim.md E5) and the list stayed until a restart (soak rc9b:
10.7 GB on lf-bench-3b). Now the engine queues a reclaim for such a check and holds the tag's release
until it answers:

* orphan.lean is answered at its timeout (code 124);
* the engine logs "returned after its cancel, but" and then "its memory was reclaimed" for it;
* status engine.own.tag_reclaim counts the orphan and a reclaim with bytes freed;
* the server's anonymous RSS falls back to less than half of what the check grew it by;
* plain.lean afterwards gets stock's answer.
"""
import json, os, sys, tempfile, threading, time, subprocess, shutil

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
from test_crash import Servers, client, LEAN, start_with_optional  # noqa: E402

ORPHAN = """def grow : Nat → List Nat → Nat
  | 0, acc => acc.length
  | n+1, acc => grow n (n :: acc)

#eval show IO Unit from do
  let _ ← IO.asTask do
    let n ← IO.monoMsNow
    IO.println (grow (150000000 + n % 2) [])
  return ()
""" + "#eval IO.sleep 200\n" * 150
PLAIN = "theorem p : 1 + 1 = 2 := rfl\n#check p\n"
MB = 1 << 20
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def rss(pid):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith("RssAnon:"):
            return int(line.split()[1]) * 1024
    return 0


def orphan(d):
    for n, t in (("orphan.lean", ORPHAN), ("plain.lean", PLAIN)):
        open(os.path.join(d, n), "w").write(t)
    s = Servers(d)
    cfg = json.load(open(s.cfg))
    cfg.update(timeout_s=2, cancel_grace_s=1, memory_soft_gb=0, memory_hard_gb=0, memory_abort_gb=8, memory_check_gb=0,
               memory_poll_ms=100)
    json.dump(cfg, open(s.cfg, "w"))
    os.environ["LF_TAG_RECLAIM"] = "1"
    start_with_optional(s, cancel_grace_no_memory_s=1)
    os.environ.pop("LF_TAG_RECLAIM", None)
    try:
        st = lambda: json.loads(s.ctl("status"))
        got = {}
        client(d, "plain.lean", got)
        time.sleep(1.0)
        base = rss(s.p.pid)
        t = threading.Thread(target=client, args=(d, "orphan.lean", got))
        t.start()
        peak = base
        end = time.time() + 90
        tr = {}
        while time.time() < end:
            peak = max(peak, rss(s.p.pid))
            tr = st()["engine"]["own"].get("tag_reclaim") or {}
            if not t.is_alive() and (tr.get("reclaims", 0) + tr.get("timed_out", 0) + tr.get("refused", 0)) >= 1:
                break
            time.sleep(0.1)
        t.join(30)
        code, out, err, took = got.get("orphan.lean", (None, "", "", 0))
        check(code == 124, f"orphan.lean: answered at its timeout (code {code}, {err.strip()[:120]!r}, {took:.1f} s)")
        log = s.log_text()
        for l in log.splitlines():
            if "returned after its cancel" in l or "its memory was reclaimed" in l or "not reclaimed" in l or "given up" in l:
                print("     " + l[:600])
        check("returned after its cancel, but" in log and "its memory is reclaimed once they have parked" in log,
              "the engine queues a reclaim for the check that returned while its task still ran")
        check("its memory was reclaimed" in log, "the reclaim ran")
        check(tr.get("orphans", 0) >= 1 and tr.get("reclaims", 0) >= 1 and tr.get("bytes_freed", 0) >= 100 * MB
              and tr.get("timed_out", 0) == 0 and tr.get("refused", 0) == 0,
              f"status tag_reclaim: {json.dumps(tr)}")
        time.sleep(2.0)
        after = rss(s.p.pid)
        print(f"     anonymous RSS MB: before {base / MB:.0f}, peak {peak / MB:.0f}, after {after / MB:.0f}", flush=True)
        check(peak - base >= 200 * MB and after - base <= (peak - base) / 2,
              f"memory back: {(after - base) / MB:.0f} MB over the base, peak {(peak - base) / MB:.0f} MB")
        want = subprocess.run([LEAN, "plain.lean"], capture_output=True, cwd=d)
        client(d, "plain.lean", got)
        c, o, _, _ = got["plain.lean"]
        check((c, o) == (want.returncode, want.stdout.decode()), f"plain.lean afterwards: stock's answer (code {c})")
    finally:
        try:
            s.ctl("shutdown")
            s.wait_death(60)
        except Exception as e:  # noqa: BLE001
            print(f"     shutdown: {e}")
            s.p.kill()


def main():
    top = tempfile.mkdtemp(prefix="lf-orphan-")
    try:
        orphan(top)
    finally:
        shutil.rmtree(top, ignore_errors=True)
    if failures:
        print(f"{len(failures)} failure(s)")
        sys.exit(1)
    print("all ok")


if __name__ == "__main__":
    main()
