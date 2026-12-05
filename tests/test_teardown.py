#!/usr/bin/env python3
"""A given-up check that tears down what it built neither holds admission nor makes the server leave.

  LF_SERVER=<static leanfastd> python3 tests/test_teardown.py

rc8 T250 soak: an interrupted kernel `decide` frees 8-14 GB of caches node by node for tens of seconds,
outside Lean's code: the stop is refused, the check is given up, and what it holds kept admission held
(up to 1416 s) and set off restarts ("given-up checks hold 61 GB"). Now (sched.rs `tearing_down`): a
given-up check whose threads still work, given up less than TEARDOWN_WAIT ago, with the footprint not
growing, is tearing down. What it holds is not counted at the soft limit (the hard and abort limits count
it), nor for the held-memory restart, nor its slot.

`hog.lean` stands in for such a teardown: a pool task builds some 320 MB, holds it past its timeout and
then from just after its timeout, with a `Std.Mutex` held (the careful stop refuses a thread with a counted lock, the
allocation park puts it off), lets one chunk go every 40 ms for about 16 s, busy all the while. The soft
limit is set 150 MB over the footprint of a server that has run `warm.lean`. Then:
* status shows it tearing down (memory.tearing_down_checks), its slot not occupied;
* `plain.lean`, sent while it tears down, is admitted at once and gets stock's answer;
* the server neither drains nor restarts (memory_held_restart_s is 3 s here);
* when the task ends, no check is tearing down.
"""
import json, os, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
# a stable base footprint: no index set is built in the background after `warm.lean`
os.environ["LEANFAST_PRIME_INDEXES"] = "0"
from test_crash import Servers, client, stock, start_with_optional  # noqa: E402

HOG = """import Std.Sync.Mutex

def chunk (i : Nat) : Array Nat := Array.replicate 100000 i

def spinUntil (t : Nat) : IO Unit := do
  while (← IO.monoMsNow) < t do pure ()

#eval show IO Unit from do
  let t0 ← IO.monoMsNow
  let t ← IO.asTask do
    let m ← Std.Mutex.new (#[] : Array (Array Nat))
    for i in [0:400] do m.atomically (modify (·.push (chunk i)))
    -- held past the timeout (4 s); the teardown is under way at the give-up (1 s after it)
    IO.sleep (4500 - ((← IO.monoMsNow) - t0)).toUInt32
    -- the teardown: with the lock held, busy, one chunk let go every 40 ms
    m.atomically do
      for _ in [0:400] do
        modify (·.pop)
        spinUntil ((← IO.monoMsNow) + 40)
    return (t0 % 2)
  match ← IO.wait t with
  | .ok n => IO.println n
  | .error e => throw e
"""
WARM = "import Std.Sync.Mutex\n#check (1 : Nat)\n"
PLAIN = "theorem p : 1 + 1 = 2 := rfl\n#check p\n"
MB = 1 << 20
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def server(top, **keys):
    s = Servers(top)
    cfg = json.load(open(s.cfg))
    cfg.update(keys)
    json.dump(cfg, open(s.cfg, "w"))
    start_with_optional(s, cancel_grace_no_memory_s=1)
    return s


def main():
    top = tempfile.mkdtemp(prefix="lfteardown-")
    for n, t in (("hog.lean", HOG), ("warm.lean", WARM), ("plain.lean", PLAIN)):
        open(os.path.join(top, n), "w").write(t)
    # the footprint of a server that has run the hog's header and a plain check
    bdir = os.path.join(top, "base")
    os.makedirs(bdir)
    for n in ("warm.lean", "plain.lean"):
        os.link(os.path.join(top, n), os.path.join(bdir, n))
    s = server(bdir)
    for n in ("warm.lean", "plain.lean"):
        client(bdir, n, {})
    base = json.loads(s.ctl("status"))["memory"]["footprint_bytes"]
    s.ctl("shutdown")
    s.wait_death(30)
    soft = (base + 150 * MB) / (1 << 30)
    s = server(top, timeout_s=4, cancel_grace_s=1, memory_soft_gb=soft, memory_hard_gb=soft + 4,
               memory_abort_gb=soft + 6, memory_release_wait_s=120, memory_held_restart_s=3,
               memory_check_gb=0)
    st = lambda: json.loads(s.ctl("status"))
    try:
        client(top, "warm.lean", {})
        got = {}
        t = threading.Thread(target=client, args=(top, "hog.lean", got))
        t.start()
        t.join(60)
        code = got.get("hog.lean", (None,))[0]
        check(code == 124, f"hog.lean: cut at its timeout (code {code})")
        end = time.time() + 15
        m = st()["memory"]
        while time.time() < end and not m.get("tearing_down_checks"):
            time.sleep(0.2)
            m = st()["memory"]
        check(m.get("tearing_down_checks") == 1,
              f"status: 1 check tearing down ({m.get('tearing_down_checks')}, {m.get('tearing_down_bytes', 0) // MB} MB "
              f"of {m.get('given_up_held_bytes', 0) // MB} MB given-up; footprint {m['footprint_bytes'] // MB} MB, "
              f"soft limit {int(soft * 1024)} MB)")
        hold = st().get("admission")
        want = stock(top, "plain.lean")
        t0 = time.time()
        got = {}
        client(top, "plain.lean", got)
        took = time.time() - t0
        code, out, _, _ = got["plain.lean"]
        check((code, out) == want and took < 8,
              f"plain.lean during the teardown: stock's answer in {took:.1f} s (code {code}; hold before it: {hold})")
        # the teardown runs to some 16 s after the give-up
        end = time.time() + 45
        while time.time() < end and st()["memory"].get("tearing_down_checks"):
            time.sleep(0.5)
        m = st()["memory"]
        check(not m.get("tearing_down_checks"), f"no check tearing down once its task has ended ({m.get('tearing_down_checks')})")
        log = s.log_text()
        # a drain and every memory exit say "leaving with status"
        check("leaving with status" not in log and s.p.poll() is None, "the server neither drained nor left")
        check("tearing down what it built" in log, "the log says the check was tearing down")
        if failures:
            for line in log.splitlines():
                if any(k in line for k in ("footprint", "tearing", "given up", "drain", "restart", "admission")):
                    print("     " + line[:260])
    finally:
        s.ctl("shutdown")
        s.wait_death(30)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
