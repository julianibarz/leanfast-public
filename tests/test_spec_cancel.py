#!/usr/bin/env python3
"""A check whose `by decide` runs its kernel check beside the evaluation (`decideSpec?`, Engine.lean) leaves
no busy thread behind once it has answered, also when that kernel check runs interpreted code.

  python3 tests/test_spec_cancel.py        (LF_SERVER: leanfastd with the engine embedded)

* `gate.lean`: `decide` on `big ∧ gate = true`, where `gate` is irreducible and unfolds to
  `Lean.reduceBool spinTrue`. Stock's `decide` reduces `big` (about 2 s) and stops at `gate` (an error); the
  worker's kernel check is through `big` sooner, unfolds `gate` and runs `spinTrue` (about 40 s) in the
  interpreter, through `Lean.reduceBool`. Asserted: stock's answer, within stock's time and 5 s (the worker
  is told to stop when `decide` fails and is not waited for long), and 0.5 s after the answer no thread of
  the server uses more than a fifth of a core.
* `both.lean`: the same with a larger `big` (stock's `decide` about 10 s on it, the kernel about 6 s), cancelled
  8 s after the host's per-thread figures (`LF_THREADMEM_LOG`) count two threads for the check (the worker
  carries its tag): stock's `decide` still reduces `big`, the worker spins in `gate`. Asserted: it answers as
  cancelled; 4 s after the answer no thread is busy. Until then the cancelled elaboration itself may still
  be winding down on the check's thread (1.5-3 s here: its messages, freeing its objects); the figures at
  0.5 s and 2 s are reported. Without the fix the worker spins on, in the interpreter, until `spinTrue` ends.
* `ok.lean` (first): a `decide` that succeeds: stock's answer, no busy thread 0.5 s after.

That the worker stops in interpreted code needs the interpreter patched to read the kernel's cancel token
(lean-819816b-interp-cancel.patch, a runtime stage; in a libleancpp.a linked
with LF_STATIC_LEAN=1; `interp_cancel` looks at the server's code). With the toolchain's own interpreter
the worker runs on to the end of `spinTrue`; then the busy-thread checks after `gate.lean` are reported and not
asserted.
"""
import json, os, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from test_crash import SERVER, Servers, client, stock

GATE = """def spin : Nat → Nat → Nat
  | 0, acc => acc
  | n+1, acc => spin n ((acc * 7 + n) % 1000003)
def spinTrue : Bool := spin 200000000 0 != 12345678
@[irreducible] def gate : Bool := Lean.reduceBool spinTrue
"""
FILES = {
    "warm.lean": "theorem w : 1 < 2 := by decide\n",
    "gate.lean": GATE + "set_option maxRecDepth 100000\n"
                 "theorem t : (∀ a < 80, ∀ b < 80, (a * b) % 7 = (b * a) % 7) ∧ gate = true := by decide\n",
    "both.lean": GATE + "set_option maxRecDepth 100000\n"
                 "theorem t : (∀ a < 180, ∀ b < 180, (a * b) % 7 = (b * a) % 7) ∧ gate = true := by decide\n",
    "ok.lean": "set_option maxRecDepth 100000\n"
               "theorem big : ∀ a < 60, ∀ b < 60, (a * b) % 7 = (b * a) % 7 := by decide\n#print axioms big\n",
}
BUSY = 0.2
failures = []


def check(ok, what, assert_it=True):
    print(("ok   " if ok else ("FAIL " if assert_it else "note ")) + what, flush=True)
    if not ok and assert_it:
        failures.append(what)


def ticks(pid):
    out = {}
    for t in os.listdir(f"/proc/{pid}/task"):
        try:
            f = open(f"/proc/{pid}/task/{t}/stat").read()
            parts = f[f.rindex(")") + 2:].split()
            out[t] = int(parts[11]) + int(parts[12])
        except (OSError, ValueError):
            pass
    return out


def busiest(pid, secs):
    """The largest share of a core one thread of `pid` used over the next `secs` seconds."""
    a = ticks(pid)
    time.sleep(secs)
    b = ticks(pid)
    hz = os.sysconf("SC_CLK_TCK")
    return max([(b[k] - a[k]) / hz / secs for k in b if k in a] + [0.0])


def rounds(path):
    try:
        return [json.loads(l) for l in open(path) if l.strip()]
    except (OSError, ValueError):
        return []


def interp_cancel(server):
    """Whether the server's interpreter has the cancel fix: its `interpreter::check_system()` calls
    `lean::check_interrupted()` (lean-819816b-interp-cancel.patch), in the plain libleancpp.a of a stage as in
    the native one. A server without the native interpreter can have it too."""
    sym = "_ZN4lean2ir11interpreter12check_systemEv"
    try:
        out = subprocess.run(["objdump", "-d", "--no-show-raw-insn", f"--disassemble={sym}", server],
                             capture_output=True, text=True, timeout=120).stdout
    except (OSError, subprocess.TimeoutExpired):
        return False
    return "<_ZN4lean17check_interruptedEv>" in out


def main():
    top = tempfile.mkdtemp(prefix="lfspeccancel-")
    for n, t in FILES.items():
        open(os.path.join(top, n), "w").write(t)
    memlog = os.path.join(top, "threadmem.jsonl")
    os.environ.update(LF_THREADMEM_LOG=memlog)
    patched = interp_cancel(SERVER)
    print(f"interpreter: {'patched' if patched else 'the toolchain own (busy threads in interpreted code not asserted)'}")
    s = Servers(top)
    s.start()
    pid = s.p.pid
    got = {}
    client(top, "warm.lean", got)
    check(got["warm.lean"][0] == 0, f"warm.lean answered (code {got['warm.lean'][0]})")
    for name in ("ok.lean", "gate.lean"):
        t0 = time.time()
        want = stock(top, name)
        stock_s = time.time() - t0
        client(top, name, got)
        code, out, err, took = got[name]
        answered = time.time()
        check((code, out) == want, f"{name}: stock's answer (code {code}, stock {want[0]})")
        if name == "gate.lean":
            check(took < stock_s + 5, f"{name}: answered in {took:.1f} s, stock {stock_s:.1f} s (the worker's interpreted code runs about 40 s)")
        time.sleep(max(0.0, answered + 0.5 - time.time()))
        b = busiest(pid, 0.5)
        check(b < BUSY, f"{name}: 0.5 s after the answer no thread busy (busiest {b:.2f} of a core)",
              patched or name == "ok.lean")
    # cancelled while the stock `decide` reduces and the worker spins
    seen = len(rounds(memlog))
    t = threading.Thread(target=client, args=(top, "both.lean", got))
    t.start()
    end, most, cid = time.time() + 60, 0, None
    while time.time() < end and most < 2:
        for r in rounds(memlog)[seen:]:
            for c in r["checks"]:
                if c["threads"] > most:
                    most, cid = c["threads"], c["id"]
        time.sleep(0.05)
    check(most >= 2, f"both.lean: the worker counted for the check while it ran ({most} threads)")
    # stock's `decide` is still in `big`; the worker is through it and spins in `gate`
    time.sleep(8)
    if cid is not None:
        subprocess.run([SERVER, "cancel", str(cid), "--config", s.cfg], capture_output=True, timeout=30)
    t.join(120)
    answered = time.time()
    code, out, err, took = got.get("both.lean", (None, "", "", 0))
    check(code == 130, f"both.lean: cancelled (code {code}, {took:.1f} s)")
    time.sleep(max(0.0, answered + 0.5 - time.time()))
    b = busiest(pid, 0.5)
    print(f"     both.lean: 0.5 s after the answer the busiest thread used {b:.2f} of a core")
    time.sleep(max(0.0, answered + 2.0 - time.time()))
    b = busiest(pid, 0.5)
    print(f"     both.lean: 2 s after the answer the busiest thread used {b:.2f} of a core")
    # the check's own thread winds down for up to about 3 s here (stock's `decide` after the cancel);
    # a worker left spinning would still be busy at 4 s
    time.sleep(max(0.0, answered + 4.0 - time.time()))
    b = busiest(pid, 0.5)
    check(b < BUSY, f"both.lean: 4 s after the answer no thread busy (busiest {b:.2f} of a core)", patched)
    c = json.loads(s.ctl("status")).get("counters", {})
    check(c.get("lost_threads", 0) == 0 and c.get("killed", 0) == 0,
          f"no thread given up or stopped by force (lost {c.get('lost_threads')}, killed {c.get('killed')})")
    s.ctl("shutdown")
    s.wait_death(30)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
