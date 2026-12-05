#!/usr/bin/env python3
"""A check thread stopped by force at random moments, while it runs host, shim and runtime code that
takes locks, never leaves the process stuck: the status call and a second check are served within 1 s
while it is held stopped, 1,000 times.

  LF_EMBED=embed/target-static/release/lfembed python3 tests/test_stop_window_host.py [ROUNDS]

Drives `lfembed serve` (a static build, LF_STATIC_LEAN=1, so that the executable has section lean_text
and the lock-counting wrappers of embed/shim/lf_locks.c; a dynamic build runs too, with less covered)
with LEANFAST_TEST_STOP_HOLD=ROUNDS (default 1000): the careful stop holds the thread stopped ROUNDS
times, each until the test releases it, then lets it run on (embed/src/engine.rs `stop`).

`hammer.lean` runs, command after command, what a check thread does that takes a lock outside Lean's
own code or calls into the host: a kernel error (a C++ exception: libunwind's caches, the loader lock;
the kernel-accept cache's C hook, lean/declhook.c), `evalConst` (the IR interpreter's native-symbol
cache, a libc++ shared_mutex), a task spawned and waited for (the task manager, the host's per-thread
accounting through the runtime's observer, embed/src/threadmem.rs), and, between commands, the engine's
calls of `lf_host_footprint` and `lf_host_stdout_leaked`; and an `IO.Mutex` held by interpreted code
(a positive control: the stop must be refused there, as a lock held, reason 5 in a static build). Each round, while the thread is held:
- `stat` (the engine's status: its shared references, the task manager) answers within 1 s;
- `second.lean` (the same kinds of work: import, kernel error, evalConst, a task) is checked within 1 s
  with its expected output.
At the end the refusals by reason (lf_shim_stop_unsafe) are printed, and the hammer is stopped for good.
The hammer spends little of its time outside lean_text or under a lock, so most rounds stop it in Lean's
code; the per-path windows themselves are what embed/runtime/test/stop_window.c covers at random
instants. This test covers the composition: whatever the held thread had taken, the process serves.
"""
import json, os, queue, subprocess, sys, tempfile, threading, time
HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
EMBED = os.environ.get("LF_EMBED", os.path.join(ROOT, "embed/target/release/lfembed"))
ROUNDS = int(sys.argv[1]) if len(sys.argv) > 1 else 1000
LIMIT_S = 1.0

HEAD = """import Lean
import Std.Sync.Mutex
open Lean Elab Command
set_option Elab.async false
set_option maxHeartbeats 0
def answer : Nat := 42
def bump (m : Std.Mutex Nat) (n : Nat) : IO Nat := do
  for _ in [0:n] do
    m.atomically (modify fun x => (x * 31 + 7) % 1000003)
  m.atomically get
"""
BLOCK = """run_cmd do
  for i in [0:20] do
    try liftCoreM <| addDecl (.axiomDecl {{ name := .num `lfBad ({k} * 100 + i), levelParams := [], type := .const ``Nat.zero [], isUnsafe := false }}) catch _ => pure ()
    let v := unsafe (Environment.evalConst Nat (← getEnv) (← getOptions) ``answer)
    if v.toOption != some 42 then throwError "evalConst"
    let t ← IO.asTask (pure (i + 1))
    let _ ← IO.wait t
  let m ← Std.Mutex.new 1
  let _ ← bump m 200
"""
# positive control: the thread spends ~95 % of its time with an IO.Mutex held, in interpreted Lean code
HOLDER = HEAD + """def spin (n : Nat) : IO Nat := do
  let mut a := 0
  for i in [0:n] do
    a := (a + i) % 1000003
  return a
run_cmd do
  let m ← Std.Mutex.new 0
  for _ in [0:100000] do
    let _ ← m.atomically (do let v ← spin 3000000; set v; return v)
    let _ ← spin 150000
"""
SECOND = HEAD + BLOCK.format(k=0) + '#eval IO.println "second ok"\n'
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def serve(top, env):
    p = subprocess.Popen([EMBED, "serve", "-"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=open(os.path.join(top, "lfembed2.log"), "w"), env=env, cwd=top, text=True, bufsize=1)
    q = queue.Queue()

    def read():
        for line in p.stdout:
            if line.startswith("\x1eLF "):
                try:
                    q.put(json.loads(line[4:]))
                except ValueError:
                    pass
    threading.Thread(target=read, daemon=True).start()

    def send(cmd):
        p.stdin.write(cmd + "\n")
        p.stdin.flush()

    def wait_for(pred, timeout):
        end = time.time() + timeout
        while time.time() < end:
            try:
                r = q.get(timeout=max(0.0, end - time.time()))
            except queue.Empty:
                break
            if pred(r):
                return r
        return None
    return p, send, wait_for


def holder(top):
    """Positive control: a thread that holds an IO.Mutex almost all the time is refused (a counted lock
    in a static build, else the runtime's defer count) instead of stopped with the mutex taken."""
    open(os.path.join(top, "holder.lean"), "w").write(HOLDER)
    env = dict(os.environ, LEAN_STACK_SIZE_KB="8192")
    env.pop("LEANFAST_TEST_STOP_HOLD", None)
    p, send, wait_for = serve(top, env)
    try:
        wait_for(lambda r: r.get("ready"), 120)
        send("policy park -")
        send(f"check 1 holder.lean {top}")
        time.sleep(8)   # its header, then its loop
        send("kill 1")
        h = wait_for(lambda x: x.get("id") == 1, 120)
        send("refusals")
        rf = wait_for(lambda x: "refusals" in x, 10)
        r = rf["refusals"] if rf else [0] * 6
        print(f"  holder: killed {h and h.get('killed')}, abandoned {h and h.get('abandoned')}, attempts "
              f"{h and h.get('attempts')}; refused: counted lock {r[5]}, defer count {r[1]}, other {r[0] + r[2] + r[3] + r[4]}", flush=True)
        check(h is not None and r[5] + r[1] > 0 and r[5] + r[1] >= (h.get("attempts") or 0) // 2,
              "holder: most stop signals landed while the mutex was held and were refused")
    finally:
        p.kill()
        p.wait()


def main():
    top = tempfile.mkdtemp(prefix="lfswh-")
    # long enough to outlast every round (about 0.2 s per command when it runs)
    open(os.path.join(top, "hammer.lean"), "w").write(HEAD + "".join(BLOCK.format(k=k) for k in range(8000)))
    open(os.path.join(top, "second.lean"), "w").write(SECOND)
    env = dict(os.environ, LEANFAST_TEST_STOP_HOLD=str(ROUNDS), LEAN_STACK_SIZE_KB="8192")
    p = subprocess.Popen([EMBED, "serve", "-"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=open(os.path.join(top, "lfembed.log"), "w"), env=env, cwd=top, text=True, bufsize=1)
    replies = queue.Queue()

    def read():
        for line in p.stdout:
            if not line.startswith("\x1eLF "):   # lfembed's replies; anything else is a check's own output
                continue
            try:
                replies.put(json.loads(line[4:]))
            except ValueError:
                pass
    threading.Thread(target=read, daemon=True).start()

    def send(cmd):
        p.stdin.write(cmd + "\n")
        p.stdin.flush()

    pending = []

    def wait_for(pred, timeout):
        end = time.time() + timeout
        for i, r in enumerate(pending):
            if pred(r):
                return pending.pop(i)
        while time.time() < end:
            try:
                r = replies.get(timeout=max(0.0, end - time.time()))
            except queue.Empty:
                break
            if pred(r):
                return r
            pending.append(r)
        return None

    try:
        check(wait_for(lambda r: r.get("ready"), 120) is not None, "lfembed serve ready")
        send("policy park -")
        send(f"check 1 hammer.lean {top}")
        time.sleep(1)
        send("kill 1")   # stopped once it is in its killable window (after its header)
        worst_stat = worst_second = 0.0
        late = bad = 0
        t_start = time.time()
        for r in range(1, ROUNDS + 1):
            got, end = 0, time.time() + 120
            while got != r and time.time() < end:
                send("held")
                h = wait_for(lambda x: "held" in x, 10)
                got = h["held"] if h else 0
                if got != r:
                    time.sleep(0.002)
            if got != r:
                check(False, f"round {r}: the hammer was not held stopped within 120 s")
                break
            t = time.time()
            send("stat")
            st = wait_for(lambda x: "engine" in x, 30)
            dt_stat = time.time() - t
            t = time.time()
            send(f"check {1000 + r} second.lean {top}")
            sc = wait_for(lambda x: x.get("id") == 1000 + r, 30)
            dt_second = time.time() - t
            send(f"release {r}")
            worst_stat, worst_second = max(worst_stat, dt_stat), max(worst_second, dt_second)
            if st is None or sc is None or dt_stat > LIMIT_S or dt_second > LIMIT_S:
                late += 1
                print(f"  round {r}: stat {dt_stat:.3f} s{'' if st else ' (no answer)'}, second check {dt_second:.3f} s{'' if sc else ' (no answer)'}", flush=True)
                if st is None or sc is None:
                    break
            elif sc.get("code") != 0 or "second ok" not in sc.get("out", ""):
                bad += 1
                print(f"  round {r}: second check answered {sc.get('code')} {sc.get('out', '')[:200]!r}", flush=True)
            if r % 100 == 0:
                print(f"  {r} rounds, {time.time() - t_start:.0f} s; worst stat {worst_stat * 1e3:.0f} ms, second check {worst_second * 1e3:.0f} ms", flush=True)
        check(late == 0, f"{ROUNDS} holds: stat and the second check answered within {LIMIT_S:.0f} s every time "
                         f"(late {late}; worst stat {worst_stat * 1e3:.0f} ms, second check {worst_second * 1e3:.0f} ms)")
        check(bad == 0, f"the second check's answer was right every time ({bad} wrong)")
        h = wait_for(lambda x: x.get("id") == 1, 60)
        check(h is not None and h.get("killed") is True,
              f"the hammer was stopped for good afterwards (killed {h and h.get('killed')}, resumes {h and h.get('resumes')}, "
              f"attempts {h and h.get('attempts')}, refusals {h and h.get('refusals')})")
        send("refusals")
        rf = wait_for(lambda x: "refusals" in x, 10)
        if rf:
            names = ["outside the code ranges", "defer count", "ref window", "task-manager lock", "outside lean_text",
                     "counted lock"]
            print("  refused by reason: " + ", ".join(f"{n} {v}" for n, v in zip(names, rf["refusals"])), flush=True)
    finally:
        p.kill()
        p.wait()
    holder(top)
    if failures:
        print(f"{len(failures)} failed (log: {top}/lfembed.log)")
        sys.exit(1)
    print("all ok")


main()
