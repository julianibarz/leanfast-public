#!/usr/bin/env python3
"""Per-check live bytes from lr-alloc (`lr_alloc_live_bytes`, leanfastd::LiveBytes): a check that holds
30 MB reads within the allocator's stated error.

  LF_SERVER=<static leanfastd linked with LF_LEANRT_ARCHIVE=.../kcache2-alloc-p6/libleanrt.a and
  LF_LEANCPP_ARCHIVE=.../kcache2-alloc-p6/libleancpp.a> python3 tests/test_live_bytes.py

* status memory.per_check_source is "lr_alloc";
* `hold.lean` makes a 30 MB array (one block: counted as its size rounded up to 2 MiB) and keeps it
  while it sleeps; its figure (checks[].mem_thread_bytes) is read while it sleeps: at least 30 MB and at
  most 30 MB x 1.27 + 8 MiB (the count is 1.03-1.27 x live above a few MB; the elaboration's own live
  data and pages a thread filled for another tag before it switched add a few MB);
* after it has ended, a second check's figure does not carry the first one's (its tag was released);
* a plain check gets stock's answer.
"""
import json, os, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
from test_crash import Servers, client, stock

HOLD = """def arr (n : Nat) : Array Nat := Array.replicate n 0

#eval show IO Unit from do
  let n ← IO.monoMsNow
  -- 30 MiB of slots (8 bytes each), made at run time
  let a := arr (30 * 131072 + n % 1)
  -- used before and after the sleep: made before it, kept through it
  IO.println a.size
  IO.sleep 4000
  IO.println (a.set! 1 5)[1]!
"""
SMALL = "#eval show IO Unit from do\n  IO.sleep 1500\n  IO.println \"small\"\n"
PLAIN = "theorem p : 1 + 1 = 2 := rfl\n#check p\n"
MB = 1 << 20
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def figure(st, name):
    for c in st.get("checks") or []:
        if c.get("file") == name and c.get("state") == "running":
            return c.get("mem_thread_bytes")
    return None


def watch(s, name, t):
    seen = []
    while t.is_alive():
        f = figure(json.loads(s.ctl("status")), name)
        if f is not None:
            seen.append(f)
        time.sleep(0.2)
    return seen


def main():
    top = tempfile.mkdtemp(prefix="lflive-")
    for n, text in (("hold.lean", HOLD), ("small.lean", SMALL), ("plain.lean", PLAIN)):
        open(os.path.join(top, n), "w").write(text)
    s = Servers(top)
    cfg = json.load(open(s.cfg))
    cfg.update(memory_poll_ms=100)
    json.dump(cfg, open(s.cfg, "w"))
    s.start()
    st = json.loads(s.ctl("status"))
    check(st["memory"].get("per_check_source") == "lr_alloc", f"status memory.per_check_source {st['memory'].get('per_check_source')!r}")
    got = {}
    t = threading.Thread(target=client, args=(top, "hold.lean", got))
    t.start()
    seen = watch(s, "hold.lean", t)
    code, out, err, _ = got["hold.lean"]
    check(code == 0 and str(30 * 131072) in out, f"hold.lean: answered (code {code}, {out.strip()[-40:]!r})")
    # its figure once the array is made: the largest while it sleeps
    top_fig = max(seen) if seen else 0
    lo, hi = 30 * MB, int(30 * MB * 1.27) + 8 * MB
    check(lo <= top_fig <= hi, f"hold.lean read {top_fig / MB:.1f} MB while it held 30 MB (allowed {lo / MB:.0f}-{hi / MB:.1f} MB; {len(seen)} readings, {[round(x / MB, 1) for x in seen[:12]]})")
    t = threading.Thread(target=client, args=(top, "small.lean", got))
    t.start()
    seen = watch(s, "small.lean", t)
    top_small = max(seen) if seen else 0
    check(top_small < 10 * MB, f"small.lean after it: {top_small / MB:.1f} MB (no 30 MB of the check before: its tag was released)")
    want = stock(top, "plain.lean")
    client(top, "plain.lean", got)
    code, out, _, _ = got["plain.lean"]
    check((code, out) == want, f"plain.lean: stock's answer (code {code})")
    s.ctl("shutdown")
    s.wait_death(30)
    import shutil
    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
