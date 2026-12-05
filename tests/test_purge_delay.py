#!/usr/bin/env python3
"""mimalloc's purge delay at 1000 ms (embed/src/threadmem.rs `set_purge_delay`).

  LF_SERVER=<static leanfastd, LF_LEANRT_ARCHIVE=.../leanrt-p6/libleanrt.a> python3 tests/test_purge_delay.py

* status engine.own.mi_purge_delay_ms is 1000 by default and what LF_MI_PURGE_DELAY_MS says otherwise;
* `churn.lean` makes and drops a 16 MB array every 150 ms for about 3 s; what its threads touched
  (checks[].touched_bytes, the largest reading) is printed for both delays, not asserted: on this
  pattern, and on three others measured with stock (MIMALLOC_SHOW_STATS: 2 purges at 10 ms, 0 at
  1000 ms; minor faults equal within 1%), mimalloc purges too little for the delay to matter;
* `rtchurn.lean` is the runtime thread's purge-churn program (runtime-design/purge-churn/Churn.lean:
  4000 slots of lists of big-Nat cells and 64 arrays of up to 3.2 MB replaced at random, a flat live
  set): what it touched with 1000 ms is at most 80% of what it touched with 10 ms (measured: 565 MB
  against 845 MB);
* its answer, and a big-Nat file's (with an exact heartbeat count of an elaboration and `decide` on both
  sides of a maxHeartbeats boundary), are stock's with either delay.
"""
import json, os, sys, tempfile, threading, time, subprocess

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
from test_crash import Servers, client, LEAN

CHURN = """def step (n : Nat) : Nat := (Array.replicate (2097152 + n % 2) n).size

#eval show IO Unit from do
  let t0 ← IO.monoMsNow
  let mut acc := 0
  let mut i := 0
  while (← IO.monoMsNow) - t0 < 3000 do
    acc := acc + step i % 7
    i := i + 1
    -- the freed 16 MB block sits unused for longer than mimalloc's default delay (10 ms, x10 for
    -- arena memory) before the next one: purged and faulted in again with the default
    IO.sleep 150
  IO.println (if i > 10 then "churned" else "too few")
"""
BIG = """import Lean
set_option exponentiation.threshold 400000
#eval show Lean.Elab.Command.CommandElabM Unit from do
  let h0 ← IO.getNumHeartbeats
  Lean.Elab.Command.elabCommand (← `(theorem t5 : (3^1000 : Nat) * (7^500) % 11 = (3^1000 * 7^500 : Nat) % 11 := by decide))
  let h1 ← IO.getNumHeartbeats
  IO.println s!"heartbeats {h1 - h0}"

#eval (Array.range 100000).foldl (· + ·) 0
"""
RTCHURN = '/-! Flat live set, correlated lifetimes: `slots` slots each hold a list or an array that is\nreplaced at random. Blocks allocated together die together, so pages empty out, sit, and are\nretaken later. Args: slots steps maxlen bigEvery. -/\ndef mkList (len step : Nat) : List Nat := Id.run do\n  let mut l : List Nat := []\n  for i in [0:len] do\n    l := (step + i * 1000000000000000000000) :: l   -- boxed big Nat: two objects per cell\n  return l\n\ndef main (args : List String) : IO Unit := do\n  let get (i : Nat) (d : Nat) := (args[i]?.bind String.toNat?).getD d\n  let slots := get 0 4000\n  let steps := get 1 200000\n  let maxlen := get 2 2000\n  let bigEvery := get 3 50\n  let mut ls : Array (List Nat) := Array.replicate slots []\n  let mut as : Array (Array Nat) := Array.replicate 64 #[]\n  let mut seed := 12345\n  let mut acc := 0\n  for step in [0:steps] do\n    seed := (seed * 1103515245 + 12345) % 2147483648\n    let idx := seed % slots\n    let len := (seed / slots) % maxlen\n    acc := acc + (ls[idx]!.headD 0) % 7\n    ls := ls.set! idx (mkList len step)\n    if step % bigEvery == 0 then\n      let j := (seed / 7) % 64\n      let n := 1000 + (seed / 13) % 400000\n      acc := acc + as[j]!.size\n      as := as.set! j (Array.replicate n step)\n  IO.println acc\n\n#eval main ["4000", "20000", "2000", "50"]\n'
MB = 1 << 20
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def run(top, delay):
    s = Servers(top)
    cfg = json.load(open(s.cfg))
    cfg.update(memory_poll_ms=100)
    json.dump(cfg, open(s.cfg, "w"))
    if delay is not None:
        os.environ["LF_MI_PURGE_DELAY_MS"] = str(delay)
    s.start()
    os.environ.pop("LF_MI_PURGE_DELAY_MS", None)
    st = json.loads(s.ctl("status"))
    got = {}
    client(top, "big.lean", got)  # the header first
    touched = {}
    for name in ("churn.lean", "rtchurn.lean"):
        t = threading.Thread(target=client, args=(top, name, got))
        t.start()
        seen = []
        while t.is_alive():
            for c in json.loads(s.ctl("status")).get("checks") or []:
                if c.get("file") == name and c.get("touched_bytes") is not None:
                    seen.append(c["touched_bytes"])
            time.sleep(0.1)
        touched[name] = max(seen) if seen else None
    s.ctl("shutdown")
    s.wait_death(60)
    return (st.get("engine") or {}).get("own", {}).get("mi_purge_delay_ms"), touched, got


def main():
    top = tempfile.mkdtemp(prefix="lfpurge-")
    want = {}
    files = ("churn.lean", "big.lean", "rtchurn.lean")
    for n, text in zip(files, (CHURN, BIG, RTCHURN)):
        open(os.path.join(top, n), "w").write(text)
    for n in files:
        outs = set()
        for _ in range(2 if n == "rtchurn.lean" else 6):
            r = subprocess.run([LEAN, n], capture_output=True, cwd=top)
            outs.add((r.returncode, r.stdout.decode()))
        want[n] = outs
    results = {}
    for delay in (None, 10):
        d = os.path.join(top, f"d{delay}")
        os.makedirs(d)
        for n in files:
            open(os.path.join(d, n), "w").write(open(os.path.join(top, n)).read())
        shown, touched, got = run(d, delay)
        if shown is None and delay is None:
            # lr-alloc replaces mimalloc: no purge delay to set (its own: tests/test_give_back.py)
            print("skip: the server's runtime has no mimalloc options (engine.own.mi_purge_delay_ms is null)")
            sys.exit(0)
        tag = "default" if delay is None else f"LF_MI_PURGE_DELAY_MS={delay}"
        check(shown == (1000 if delay is None else delay), f"[{tag}] status engine.own.mi_purge_delay_ms {shown}")
        for n in files:
            code, out, err, _ = got[n]
            check((code, out) in want[n], f"[{tag}] {n}: one of stock's answers (code {code}, {out.strip()[:60]!r}; {len(want[n])} distinct stock outputs)")
            if (code, out) not in want[n]:
                print("server:", out, "\nstock:", [o for _, o in want[n]])
        results[delay] = touched
        for n, v in touched.items():
            print(f"     [{tag}] {n} touched at most {(v or 0) / MB:.0f} MB", flush=True)
    a, b = results[None]["churn.lean"], results[10]["churn.lean"]
    print(f"     churn.lean touched: {(a or 0) / MB:.0f} MB with 1000 ms, {(b or 0) / MB:.0f} MB with 10 ms (not asserted)", flush=True)
    a, b = results[None]["rtchurn.lean"], results[10]["rtchurn.lean"]
    check(a is not None and b is not None and a <= 0.8 * b,
          f"rtchurn.lean touched {(a or 0) / MB:.0f} MB with 1000 ms, at most 80% of {(b or 0) / MB:.0f} MB with 10 ms")
    import shutil
    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
