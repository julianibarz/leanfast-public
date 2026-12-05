#!/usr/bin/env python3
"""GMP's allocations go through the runtime's park check (embed/src/threadmem.rs `install_gmp_hook`).

Big-Nat limbs come from GMP, which allocates with glibc's malloc, past the park hook on mimalloc's slow
path. A given-up check squaring a big Nat makes only a few Lean objects (no mimalloc slow path) while its
limbs double at each step: without the GMP hook it was never parked.

  LF_SERVER=<static leanfastd, LF_LEANRT_ARCHIVE=.../leanrt-p6/libleanrt.a> python3 tests/test_gmp_park.py

* exactness: a file heavy in big Nats (an #eval, `decide` over big Nats under maxHeartbeats on both
  sides of the boundary, an exact heartbeat count of an elaboration) gets stock's output with the hook
  on. Stock's own heartbeat count varies between runs here (246954 or 246958 for the same file), so the
  answer must equal one of several stock runs.
* parking: `square.lean` squares a Nat in a pool task, ignoring its cancel; at its timeout (2 s) it is
  cancelled, after its grace (1 s) given up, and its thread is parked at its next GMP allocation:
  status counts a parked thread and the footprint stays.
* with `LF_GMP_HOOK=0` (the control): nothing parks it.
"""
import json, os, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
from test_crash import Servers, client, LEAN
import subprocess

BIG = """import Lean
def big (n : Nat) : Nat := Id.run do
  let mut x := 1
  for i in [0:n] do
    x := x * (2^4000 + i)
  return x

#eval show IO Unit from do
  let x := big 300
  let y := x * x + 2^200000
  IO.println s!"{y % 1000003}"

#eval (2^200000 : Nat) % 7
#eval (Nat.log2 ((3^50000 : Nat) * (5^40000)))

set_option exponentiation.threshold 400000

theorem t3 : (2^200000 : Nat) % 7 = 4 := by decide

#eval show Lean.Elab.Command.CommandElabM Unit from do
  let h0 ← IO.getNumHeartbeats
  Lean.Elab.Command.elabCommand (← `(theorem t5 : (3^100000 : Nat) * (7^50000) % 11 = (3^100000 * 7^50000 : Nat) % 11 := by decide))
  let h1 ← IO.getNumHeartbeats
  IO.println s!"heartbeats {h1 - h0}"

set_option maxHeartbeats 226 in
theorem t6 : (3^100000 : Nat) * (7^50000) % 11 = (3^100000 * 7^50000 : Nat) % 11 := by decide

set_option maxHeartbeats 250 in
theorem t7 : (3^100000 : Nat) * (7^50000) % 11 = (3^100000 * 7^50000 : Nat) % 11 := by decide

set_option maxHeartbeats 249 in
theorem t8 : (3^100000 : Nat) * (7^50000) % 11 = (3^100000 * 7^50000 : Nat) % 11 := by decide
"""
SQUARE = """def sq : Nat → Nat → Nat
  | 0, x => x
  | n+1, x => sq n (x * x + 1)

#eval show IO Unit from do
  -- in a pool task: the check thread waits for it and is stopped by the kill ladder
  let t ← IO.asTask do
    let n ← IO.monoMsNow
    return (sq (32 + n % 1) 3) % 7
  match ← IO.wait t with
  | .ok n => IO.println n
  | .error e => throw e
"""
MB = 1 << 20
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def server(top, hook, park=True):
    s = Servers(top)
    if park:
        cfg = json.load(open(s.cfg))
        # the memory limits stay out of it; the abort limit guards the machine if nothing parks
        cfg.update(timeout_s=2, cancel_grace_s=1, memory_soft_gb=0, memory_hard_gb=0, memory_abort_gb=6, memory_check_gb=0)
        json.dump(cfg, open(s.cfg, "w"))
    if not hook:
        os.environ["LF_GMP_HOOK"] = "0"
    s.start()
    os.environ.pop("LF_GMP_HOOK", None)
    return s


def own(s):
    st = json.loads(s.ctl("status"))
    return st, (st.get("engine") or {}).get("own") or {}


def park_phase(top, hook):
    tag = "hook on" if hook else "LF_GMP_HOOK=0"
    s = server(top, hook)
    st, o = own(s)
    check(o.get("gmp_park_check") is hook, f"[{tag}] status engine.own.gmp_park_check {o.get('gmp_park_check')}")
    got = {}
    t = threading.Thread(target=client, args=(top, "square.lean", got))
    t.start()
    t.join(120)
    code, _, err, took = got.get("square.lean", (None, "", "", 0))
    check(code == 124, f"[{tag}] square.lean: killed at its timeout (code {code}, {err.strip()[:120]!r}, {took:.1f} s)")
    end = time.time() + 20
    while time.time() < end and own(s)[0]["counters"].get("lost_threads", 0) < 1:
        time.sleep(0.1)
    end = time.time() + 15
    while time.time() < end and own(s)[1].get("lean_alloc_parked_threads", 0) < 1:
        time.sleep(0.1)
    st, o = own(s)
    parked = o.get("lean_alloc_parked_threads", 0)
    time.sleep(1)
    a = own(s)[0]["memory"]["footprint_bytes"]
    time.sleep(6)
    st, o = own(s)
    b = st["memory"]["footprint_bytes"]
    if hook:
        check(parked >= 1, f"[{tag}] its thread parked at a GMP allocation (lean_alloc_parked_threads {parked})")
        check(b - a < 64 * MB, f"[{tag}] the footprint stays: {a // MB} MB, 6 s later {b // MB} MB")
    else:
        check(parked == 0, f"[{tag}] nothing parks it (lean_alloc_parked_threads {parked}; footprint {a // MB} -> {b // MB} MB)")
    s.ctl("shutdown")
    s.wait_death(60)


def main():
    top = tempfile.mkdtemp(prefix="lfgmp-")
    d = os.path.join(top, "exact")
    os.makedirs(d)
    open(os.path.join(d, "big.lean"), "w").write(BIG)
    stock_outs = set()
    for _ in range(4):
        r = subprocess.run([LEAN, "big.lean"], capture_output=True, cwd=d)
        stock_outs.add((r.returncode, r.stdout.decode()))
    s = server(d, True, park=False)
    check(own(s)[1].get("gmp_park_check") is True, "the exactness server has the GMP park check")
    for i in range(3):
        got = {}
        client(d, "big.lean", got)
        code, out, err, _ = got["big.lean"]
        check((code, out) in stock_outs, f"big.lean run {i}: one of stock's answers (code {code}; stock {sorted(c for c, _ in stock_outs)}; {len(stock_outs)} distinct stock outputs)")
        if (code, out) not in stock_outs:
            print(out, err)
    s.ctl("shutdown")
    s.wait_death(60)
    for hook in (True, False):
        p = os.path.join(top, "park-" + ("on" if hook else "off"))
        os.makedirs(p)
        open(os.path.join(p, "square.lean"), "w").write(SQUARE)
        park_phase(p, hook)
    import shutil
    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
