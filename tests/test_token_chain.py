#!/usr/bin/env python3
"""A check whose cancel token carries a deep chain of synchronous continuations neither crashes nor stalls the
server, whether the token is set (a cancel) or only dropped (the check ends by itself).

  LF_SERVER=.../leanfastd LF_CLIENT=.../leanfast python3 tests/test_token_chain.py

Production (lts-check-1, 0.2.0-rc9t-opts1, 2026-12-06 17:32:26Z): "thread 'lf-sched' has overflowed its
stack", 3 s after a 718 s isolated check ended; the wrapper restarted the server. Lean's `IO.CancelToken`
holds a promise; `CancelToken.onSet` hangs a synchronous continuation on it, and Lean's elaborator links
every child token to its parent that way (`Core.CoreM.asTask`: `parentTk.onSet cancelToken.set`; the engine
does it per command). Setting a token, or freeing it unset (the runtime resolves a freed promise), runs those
continuations inline on the calling thread, one inside the other. The engine set the check's token from the
`CancelToken` callback, which runs on the server's scheduler thread (a timeout, a memory cut, a stall, a
`cancel` request), and the callback's own reference to the token could be the last one, dropped there too:
Lean code as deep as the chain, on a 2 MiB Rust stack never registered with Lean. Now both happen on the
engine's cancel-token thread ("lean-cancel", `Tk` in embed/src/engine.rs).

Shapes, each with a chain of `DEPTH` tokens hung on the command's own token:
* `cancel`: the check waits until the end of the chain is set; `leanfastd cancel ID` sets it.
* `drop`: the check builds the chain and ends; the chain runs when the last reference to the token goes.
For each: the server process is the same one afterwards (no crash, no restart), it answers `ping`, the
cancelled check is answered as cancelled (130) and the dropped one as stock does (0), the scheduler still
answers a plain check with stock's answer, and status shows the cancel-token thread's counts.
"""
import json, os, shutil, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from test_crash import Servers, client, check, failures, stock  # noqa: E402

DEPTH = int(os.environ.get("LF_TOKEN_DEPTH", "100000"))

CHAIN = """import Lean
open Lean

/-- `n` tokens hung on `tk`, each set by the one before it (as `Core.CoreM.asTask` links a child). -/
def hang (tk : IO.CancelToken) (n : Nat) : BaseIO IO.CancelToken := do
  let mut last := tk
  for _ in [0:n] do
    let c ← IO.CancelToken.new
    last.onSet c.set
    last := c
  return last
"""

SHAPES = {
    "cancel": CHAIN + f"""
#eval show CoreM Unit from do
  let some tk := (← read).cancelTk? | throwError "no cancel token"
  let last ← hang tk {DEPTH}
  -- until the cancel has come down the whole chain
  while !(← last.isSet) do IO.sleep 20
  throwError "cancelled"
""",
    "drop": CHAIN + f"""
#eval show CoreM Unit from do
  let some tk := (← read).cancelTk? | throwError "no cancel token"
  discard <| hang tk {DEPTH}

theorem t : 1 + 1 = 2 := rfl
""",
}
PLAIN = "theorem p : 1 + 1 = 2 := rfl\n#check p\n"


def status(s):
    return json.loads(s.ctl("status"))


def alive(s, pid):
    return s.p.pid == pid and s.p.poll() is None and s.ctl("ping").strip() == "pong"


def overflow_in_log(s):
    return [l for l in s.log_text().splitlines() if "overflowed its stack" in l or "lean-cancel" in l]


def run_cancel(s, d, pid):
    name = "cancel.lean"
    got = {}
    t = threading.Thread(target=client, args=(d, name, got))
    t.start()
    cid, start = None, time.time()
    while time.time() - start < 120 and t.is_alive() and cid is None:
        time.sleep(0.1)
        rows = [c for c in status(s).get("checks", []) if c.get("file", "").endswith(name)]
        cid = rows[0]["id"] if rows else None
    check(cid is not None, f"[{name}] the check runs")
    if cid is None:
        t.join()
        return
    time.sleep(3.0)  # the chain is built by then (a few hundred ms locally)
    subprocess.run([s.server, "cancel", str(cid), "--config", s.cfg], capture_output=True, timeout=30)
    t.join(timeout=120)
    code = got.get(name, (None,))[0]
    check(alive(s, pid), f"[{name}] the server survived the cancel (same process)")
    check(code == 130, f"[{name}] the check is answered as cancelled (code {code})")


def run_drop(s, d, pid):
    name = "drop.lean"
    got = {}
    client(d, name, got)
    time.sleep(3.0)  # the last reference may go a little after the answer
    want = stock(d, name)
    check(alive(s, pid), f"[{name}] the server survived the end of the check (same process)")
    check(got[name][:2] == want, f"[{name}] stock's answer (code {got[name][0]}, stock {want[0]})")


def main():
    top = tempfile.mkdtemp(prefix="lftokenchain-")
    try:
        d = os.path.join(top, "w")
        os.makedirs(d)
        for n, text in SHAPES.items():
            open(os.path.join(d, n + ".lean"), "w").write(text)
        open(os.path.join(d, "plain.lean"), "w").write(PLAIN)
        s = Servers(d)
        s.server = os.environ.get("LF_SERVER") or __import__("test_crash").SERVER
        cfg = json.load(open(s.cfg))
        cfg.update(timeout_s=600, cancel_grace_s=30)
        json.dump(cfg, open(s.cfg, "w"))
        s.start()
        pid = s.p.pid
        try:
            for run in (run_drop, run_cancel):
                if not alive(s, pid):
                    break
                run(s, d, pid)
            if alive(s, pid):
                got = {}
                client(d, "plain.lean", got)
                check(got["plain.lean"][:2] == stock(d, "plain.lean"), "a plain check after them gets stock's answer")
                own = (status(s).get("engine", {}).get("own") or status(s).get("engine") or {})
                ct = own.get("cancel_tokens")
                print(f"     cancel_tokens: {json.dumps(ct)}", flush=True)
                check(ct is not None and ct.get("done", 0) >= 2 and ct.get("waiting") == 0,
                      "status shows the cancel-token thread's work, nothing left waiting")
            for line in overflow_in_log(s):
                print("       " + line[:240])
            check(not any("overflowed its stack" in l for l in overflow_in_log(s)), "no stack overflow in the log")
        finally:
            if s.p.poll() is None:
                s.ctl("shutdown")
                s.wait_death(60)
    finally:
        shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
