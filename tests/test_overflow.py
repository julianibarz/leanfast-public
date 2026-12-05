#!/usr/bin/env python3
"""A stack overflow on a check's thread ends that check only, as stock: death by SIGABRT, empty stdout.

Runs the embedded engine (`embed/target/release/lfembed serve -`: the fault handling is in the Rust host,
embed/src/engine.rs `fatal`), with an 8 MB thread stack (`LEAN_STACK_SIZE_KB`, the same for stock):

* native code that overflows (C++ `Expr.instantiate1` on a deep term): stock prints "Stack overflow
  detected. Aborting." and dies by SIGABRT;
* interpreted deep recursion: Lean's interpreter throws "deep recursion", nothing catches it, and stock
  dies by SIGABRT through std::terminate;
* each at the same time as a slow check that does not overflow, which keeps stock's answer;
* the engine answers checks afterwards (and its thread count does not grow);
* the same through the server and its client, with the in-process profiler off and on (SIGPROF on every
  thread at 997 Hz): the client ends by SIGABRT, as stock, and the server does not restart.

Not covered (the process still dies there, and the server's crash journal names the check): an overflow
in a task of Lean's pool (a theorem's proof), in an isolated check, or while the header is imported.
"""
import json, os, select, subprocess, sys, tempfile, time
HERE = os.path.dirname(os.path.abspath(__file__))
LFEMBED = os.environ.get("LF_EMBED", os.path.join(HERE, "../embed/target/release/lfembed"))
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
from lfharness import _run_stock, MARK


class Embed:
    """`lfembed serve -`: `check ID FILE CWD` lines in, `LF {"id":..}` replies out, in any order."""
    def __init__(self):
        self.p = subprocess.Popen([LFEMBED, "serve", "-"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, bufsize=0)
        self.buf, self.got, self.next = b"", {}, 1
        self.wait_for(lambda: "ready" in self.got)

    def _read(self, timeout):
        r = select.select([self.p.stdout], [], [], timeout)[0]
        if not r:
            return
        chunk = os.read(self.p.stdout.fileno(), 1 << 16)
        if not chunk:
            raise RuntimeError(f"lfembed exited with {self.p.wait()}")
        self.buf += chunk
        while (i := self.buf.find(MARK)) >= 0 and (j := self.buf.find(b"\n", i)) >= 0:
            j_ = json.loads(self.buf[i + len(MARK):j])
            self.got[j_.get("id", "ready")] = j_
            self.buf = self.buf[j + 1:]

    def wait_for(self, pred, timeout=300):
        end = time.time() + timeout
        while not pred():
            if time.time() > end:
                raise RuntimeError("no reply")
            self._read(0.5)

    def start(self, cwd):
        i = self.next
        self.next += 1
        self.p.stdin.write(f"check {i} {os.path.join(cwd, 't.lean')} {cwd}\n".encode())
        return i

    def result(self, i):
        self.wait_for(lambda: i in self.got)
        return self.got.pop(i)

    def check(self, cwd):
        return self.result(self.start(cwd))

    def close(self):
        try:
            self.p.stdin.write(b"quit\n")
            self.p.wait(30)
        except Exception:
            self.p.kill()


NATIVE = """import Lean
open Lean
def deep (n : Nat) : Expr := Id.run do
  let mut e := mkBVar 0
  for _ in [0:n] do e := mkApp e (mkConst ``Nat)
  return e
#eval IO.println "before"
#eval ((deep 400000).instantiate1 (mkConst ``Nat)).approxDepth
#eval IO.println "after"
"""
INTERPRETED = """partial def f (n : Nat) : Nat := if n == 0 then 0 else f (n - 1) + 1
#eval IO.println "before"
#eval f 10000000
#eval IO.println "after"
"""
SLOW = '#eval IO.sleep 2500\n#eval IO.println "slow"\ntheorem s : 2 + 2 = 4 := rfl\n'
PLAIN = "theorem p : 1 + 1 = 2 := rfl\n#check p\n"


def threads(pid):
    return len(os.listdir(f"/proc/{pid}/task"))


def main():
    top = tempfile.mkdtemp(prefix="lfoverflow-")
    eng = Embed()
    failures, n = [], [0]

    def write(text):
        n[0] += 1
        cwd = os.path.join(top, str(n[0]))
        os.makedirs(cwd)
        open(os.path.join(cwd, "t.lean"), "w").write(text)
        return cwd

    def judge(label, cwd, got, want_aborted=False):
        exp = _run_stock("t.lean", cwd)
        st = got.get("stats") or {}
        ok = not got.get("fallback") and got.get("code") == exp["code"] and got.get("out") == exp["out"]
        if want_aborted:
            ok = ok and exp["code"] == -6 and bool(st.get("aborted"))
        print(f"{'ok  ' if ok else 'FAIL'} {label}: code {got.get('code')} (stock {exp['code']}), "
              f"{len(got.get('out', ''))} bytes (stock {len(exp['out'])}) aborted={st.get('aborted')} at={st.get('abortedAt')}",
              flush=True)
        if not ok:
            failures.append(label)
            print("--- stock\n" + exp["out"] + "--- engine\n" + got.get("out", "") + f"--- {got}")

    # a check that loads the header first, so that the overflowing ones run in their killable window
    cwd = write("import Lean\n" + PLAIN)
    judge("warm-up", cwd, eng.check(cwd))
    t0 = None
    for label, text in (("native overflow", NATIVE), ("interpreted deep recursion", INTERPRETED)):
        for rnd in (1, 2):
            cwd = write(text)
            judge(f"{label} ({rnd})", cwd, eng.check(cwd), want_aborted=True)
            if t0 is None:
                t0 = threads(eng.p.pid)
        a, b = write(text.replace("before", "beside")), write(SLOW)
        ia, ib = eng.start(b), eng.start(a)
        got = [eng.result(ib), eng.result(ia)]
        judge(f"{label}, beside a slow check", a, got[0], want_aborted=True)
        judge(f"the slow check beside the {label}", b, got[1])
    cwd = write(PLAIN)
    judge("afterwards: a plain check", cwd, eng.check(cwd))
    t1 = threads(eng.p.pid)
    ok = t1 <= t0 + 1
    print(f"{'ok  ' if ok else 'FAIL'} threads after the first overflow {t0}, at the end {t1}")
    if not ok:
        failures.append("threads")
    eng.close()
    # LF_OVERFLOW_HOST=0: only the engine (another build of lfembed, for example the static one)
    if os.environ.get("LF_OVERFLOW_HOST") != "0":
        for prof in ("", "997,4096,cpu"):
            failures += host_phase(top, prof)
    print(f"{len(failures)} failures" + (": " + "; ".join(failures) if failures else ""))
    return 1 if failures else 0


def host_phase(top, prof):
    """The same through the server (host leanfastd) and its client, with the profiler on
    (`LEANFAST_PROF`, SIGPROF on every thread) or off: the client ends by SIGABRT, the server lives."""
    from test_crash import Servers, client
    tag = f"host, profiler {prof or 'off'}"
    d = os.path.join(top, "host-" + (prof.split(",")[0] or "off"))
    os.makedirs(d)
    if prof:
        os.environ["LEANFAST_PROF"] = prof
    s = Servers(d)
    s.start()
    os.environ.pop("LEANFAST_PROF", None)
    failures = []
    files = {"warm.lean": "import Lean\n" + PLAIN, "slow.lean": SLOW}
    for k in range(3):
        files[f"native{k}.lean"] = NATIVE.replace("before", f"before {k}")
        files[f"interp{k}.lean"] = INTERPRETED.replace("before", f"before {k}")
    for name, text in files.items():
        open(os.path.join(d, name), "w").write(text)
    got = {}
    client(d, "warm.lean", got)
    for k in range(3):
        import threading
        ts = [threading.Thread(target=client, args=(d, n, got)) for n in (f"native{k}.lean", f"interp{k}.lean", "slow.lean")]
        for t in ts: t.start()
        for t in ts: t.join(300)
    for name in files:
        r = _run_stock(name, d)
        code, out, err, _ = got.get(name, (None, "", "", 0))
        ok = (code, out) == (r["code"], r["out"])
        print(f"{'ok  ' if ok else 'FAIL'} [{tag}] {name}: code {code} (stock {r['code']}) {err.strip()[:120]!r}", flush=True)
        if not ok:
            failures.append(f"[{tag}] {name}")
    alive = s.p.poll() is None and s.ctl("ping").strip() == "pong"
    print(f"{'ok  ' if alive else 'FAIL'} [{tag}] the server is alive (restarts: {s.n - 1})")
    if not alive:
        failures.append(f"[{tag}] server alive")
        print(s.log_text()[-2000:])
    s.ctl("shutdown")
    s.wait_death(30)
    return failures


if __name__ == "__main__":
    sys.exit(main())
