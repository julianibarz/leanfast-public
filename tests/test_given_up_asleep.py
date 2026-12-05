#!/usr/bin/env python3
"""A given-up check whose task sleeps (not parked at an allocation) stays accounted until its reclaim.

  LF_SERVER=... LF_CLIENT=... LF_ENGINE=... python3 tests/test_given_up_asleep.py

needs a runtime with tag reclaim. rc9e test_teardown: a check given up while its task slept in
`IO.sleep` used no processor, so the server took it as inert and dropped it from the given-up checks;
neither its teardown nor its reclaim held anything, and over the soft limit with nothing running the
server left (status 75). Now such a check stays given up, its memory counted and no slot taken, while
the engine's reclaim of it is pending (the reclaim answers RUNNING until the task parks at its next
allocation):

* sleepy.lean, a task that builds some 320 MB, sleeps 12 s and then allocates, is cut at its 2 s
  timeout (code 124) and given up;
* the log says its threads are asleep or waiting, not parked, and it stays given up;
* once the task wakes and parks, its memory is reclaimed and RSS comes back;
* the server never leaves (the soft limit is set 150 MB over the base) and plain.lean gets stock's answer.
"""
import json, os, sys, tempfile, threading, time, subprocess, shutil

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
os.environ["LEANFAST_PRIME_INDEXES"] = "0"
from test_crash import Servers, client, LEAN, start_with_optional  # noqa: E402

SLEEPY = """def chunk (i : Nat) : Array Nat := Array.replicate 100000 i

#eval show IO Unit from do
  let t0 ← IO.monoMsNow
  let t ← IO.asTask do
    let mut a : Array (Array Nat) := #[]
    for i in [0:400] do a := a.push (chunk i)
    IO.sleep 12000
    -- awake: the next allocation parks it (given up)
    for i in [0:400] do a := a.push (chunk (i + t0 % 2))
    return a.size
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


def rss(pid):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith("RssAnon:"):
            return int(line.split()[1]) * 1024
    return 0


def server(d, **keys):
    s = Servers(d)
    cfg = json.load(open(s.cfg))
    cfg.update(keys)
    json.dump(cfg, open(s.cfg, "w"))
    os.environ["LF_TAG_RECLAIM"] = "1"
    start_with_optional(s, cancel_grace_no_memory_s=1)
    os.environ.pop("LF_TAG_RECLAIM", None)
    return s


def run(top):
    for n, t in (("sleepy.lean", SLEEPY), ("plain.lean", PLAIN)):
        open(os.path.join(top, n), "w").write(t)
    bdir = os.path.join(top, "base")
    os.makedirs(bdir)
    os.link(os.path.join(top, "plain.lean"), os.path.join(bdir, "plain.lean"))
    s = server(bdir)
    client(bdir, "plain.lean", {})
    base_fp = json.loads(s.ctl("status"))["memory"]["footprint_bytes"]
    s.ctl("shutdown")
    s.wait_death(30)
    soft = (base_fp + 150 * MB) / (1 << 30)
    s = server(top, timeout_s=2, cancel_grace_s=1, memory_soft_gb=soft, memory_hard_gb=soft + 4,
               memory_abort_gb=soft + 6, memory_check_gb=0, memory_poll_ms=100)
    try:
        st = lambda: json.loads(s.ctl("status"))
        got = {}
        client(top, "plain.lean", got)
        time.sleep(1.0)
        base = rss(s.p.pid)
        t = threading.Thread(target=client, args=(top, "sleepy.lean", got))
        t.start()
        peak = base
        end = time.time() + 60
        tr = {}
        while time.time() < end and s.p.poll() is None:
            peak = max(peak, rss(s.p.pid))
            tr = st()["engine"]["own"].get("tag_reclaim") or {}
            if not t.is_alive() and (tr.get("reclaims", 0) + tr.get("timed_out", 0) + tr.get("refused", 0)) >= 1:
                break
            time.sleep(0.1)
        t.join(30)
        code = got.get("sleepy.lean", (None,))[0]
        check(code == 124, f"sleepy.lean: cut at its timeout (code {code})")
        log = s.log_text()
        for l in log.splitlines():
            if any(k in l for k in ("asleep or waiting", "inert", "its memory was reclaimed", "not reclaimed", "leaving with status")):
                print("     " + l[:400])
        check("not parked at an allocation (its reclaim is pending): asleep or waiting" in log,
              "the log says its threads are asleep or waiting, and it stays given up")
        check("its memory was reclaimed" in log and tr.get("reclaims", 0) >= 1 and tr.get("timed_out", 0) == 0,
              f"its memory was reclaimed once the task woke and parked: {json.dumps(tr)}")
        time.sleep(2.0)
        after = rss(s.p.pid)
        print(f"     anonymous RSS MB: before {base / MB:.0f}, peak {peak / MB:.0f}, after {after / MB:.0f}", flush=True)
        check(peak - base >= 200 * MB and after - base <= (peak - base) / 2,
              f"memory back: {(after - base) / MB:.0f} MB over the base, peak {(peak - base) / MB:.0f} MB")
        check("leaving with status" not in s.log_text() and s.p.poll() is None, "the server never left")
        want = subprocess.run([LEAN, "plain.lean"], capture_output=True, cwd=top)
        got.pop("plain.lean", None)
        client(top, "plain.lean", got)
        c, o, _, _ = got["plain.lean"]
        check((c, o) == (want.returncode, want.stdout.decode()), f"plain.lean afterwards: stock's answer (code {c})")
    finally:
        if s.p.poll() is None:
            s.ctl("shutdown")
            s.wait_death(30)


def main():
    top = tempfile.mkdtemp(prefix="lf-asleep-")
    try:
        run(top)
    finally:
        shutil.rmtree(top, ignore_errors=True)
    print(f"{len(failures)} failure(s)" if failures else "all ok")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
