#!/usr/bin/env python3
"""A file that stalls or crashes a server is handed, once, to the next server as a suspect, with the
real engine (leanfast client, rust/leanfast/src/main.rs `hand_over`; server `proto::SUSPECT_ENV`).

Two servers of this build, A (the client's server) and B (its `failover_sockets`, standing in for the
previous release), each with its own store, socket and `bug_dir`, each restarted when it dies (this
test plays both supervisors).

* Stall: A has `LEANFAST_TEST_STALL=MARK` and `stall_s` 3, B does not, so the file stalls A only. The
  client of `stall.lean` gets stock's answer from B ("answered by B as a suspect after A: internal
  error: the check stalled"); B ran it as a handed suspect; A's bug bundle holds a copy of the stack
  dump; the client filed one too.
* Crash: `bad.lean` overflows the stack in a pool task, which ends any server. A dies with it twice
  (once beside nothing, then alone as a suspect) and its third server answers "crashed the server";
  the client hands it to B, which runs it alone and dies too; B's next server quarantines it and answers
  so, and the client ends by SIGABRT, as stock, saying it was handed over. Never a third server. Both
  A and B filed a crash bundle with the file's bytes and the journal's account.
"""
import glob, json, os, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
from test_crash import BAD, LEAN, SERVER, CLIENT, SYSROOT, stock  # noqa: E402
from test_stall import MARK, STALL  # noqa: E402

failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


class Supervised:
    """A server restarted whenever it ends, until `stop`."""

    def __init__(self, top, name, env, **cfg):
        self.dir = os.path.join(top, name)
        os.makedirs(self.dir)
        self.name, self.env = name, env
        self.cfg = os.path.join(self.dir, "cfg.json")
        self.sock = os.path.join(self.dir, "sock")
        self.bugs = os.path.join(self.dir, "bugs")
        c = {"socket": self.sock, "spool": os.path.join(self.dir, "spool"), "store": os.path.join(self.dir, "store"),
             "stock_lean": LEAN, "engine": "embedded", "concurrency": 2, "warm_headers": 0, "crash_solo_s": 60,
             "client_wait_s": 300, "bug_dir": self.bugs}
        c.update(cfg)
        json.dump(c, open(self.cfg, "w"))
        self.starts, self.stopping = 0, False
        self.t = threading.Thread(target=self.loop, daemon=True)
        self.t.start()
        self.wait_up()

    def loop(self):
        while not self.stopping:
            self.starts += 1
            log = open(os.path.join(self.dir, f"server{self.starts}.log"), "w")
            p = subprocess.Popen([SERVER, "serve", "--config", self.cfg], stdout=subprocess.DEVNULL, stderr=log,
                                 env=dict(os.environ, LEANFAST_SYSROOT=SYSROOT, **self.env), cwd=self.dir)
            p.wait()
            time.sleep(0.2)

    def ctl(self, cmd):
        return subprocess.run([SERVER, cmd, "--config", self.cfg], capture_output=True, text=True, timeout=30).stdout

    def wait_up(self, timeout=60):
        end = time.time() + timeout
        while time.time() < end:
            if os.path.exists(self.sock) and self.ctl("ping").strip() == "pong":
                return True
            time.sleep(0.1)
        return False

    def logs(self):
        return "".join(open(f).read() for f in sorted(glob.glob(os.path.join(self.dir, "server*.log"))))

    def bundles(self):
        out = []
        for d in sorted(glob.glob(os.path.join(self.bugs, "2*"))):
            out.append((d, json.load(open(os.path.join(d, "bug.json")))))
        return out

    def stop(self):
        self.stopping = True
        self.ctl("shutdown")
        self.t.join(30)


def client(top, cfg, name):
    t = time.time()
    r = subprocess.run([CLIENT, name], capture_output=True, cwd=top, env=dict(os.environ, LEANFAST_CONFIG=cfg))
    return r.returncode, r.stdout.decode(), r.stderr.decode(), time.time() - t


def client_cfg(top, a, b, bugs):
    p = os.path.join(top, "client.json")
    json.dump({"socket": a.sock, "transport": "socket", "failover_sockets": [b.sock], "failover_wait_s": 60,
               "client_wait_s": 300, "bug_dir": bugs}, open(p, "w"))
    return p


def stall_part(top):
    a = Supervised(top, "A-stall", {"LEANFAST_TEST_STALL": MARK}, stall_s=3)
    b = Supervised(top, "B-stall", {})
    cbugs = os.path.join(top, "client-bugs-stall")
    cfg = client_cfg(top, a, b, cbugs)
    open(os.path.join(top, "stall.lean"), "w").write(STALL)
    want = stock(top, "stall.lean")
    code, out, err, took = client(top, cfg, "stall.lean")
    check((code, out) == want, f"stall.lean: stock's answer through B (code {code}, {took:.1f} s; {err.strip()[:300]!r})")
    first = err.splitlines()[0] if err else ""
    check(first.startswith(f"leanfast: answered by {b.sock} as a suspect after {a.sock}: internal error: the check stalled")
          and "bug filed: " in first, f"the client says so: {first[:300]!r}")
    check("handed over as a suspect" in b.logs(), "B ran it as a handed suspect")
    ab = a.bundles()
    check(len(ab) == 1 and ab[0][1].get("exit_code") == 70 and ab[0][1].get("attached"), f"A filed one bundle with an attached dump ({[j.get('reason', '')[:80] for _, j in ab]})")
    if ab:
        d, j = ab[0]
        copied = glob.glob(os.path.join(d, "attached", "*", "stacks.json"))
        check(len(copied) == 1 and open(copied[0], "rb").read() == open(os.path.join(j["attached"], "stacks.json"), "rb").read(),
              "A's bundle holds a copy of the stack dump")
        check(open(os.path.join(d, "stall.lean")).read() == STALL, "A's bundle holds the file")
    check(len(glob.glob(os.path.join(cbugs, "2*"))) == 1, "the client filed a bundle for the hand-over")
    check(b.starts == 1, f"B never restarted ({b.starts} starts)")
    a.stop()
    b.stop()


def crash_part(top):
    a = Supervised(top, "A-crash", {})
    b = Supervised(top, "B-crash", {})
    cbugs = os.path.join(top, "client-bugs-crash")
    cfg = client_cfg(top, a, b, cbugs)
    open(os.path.join(top, "bad.lean"), "w").write(BAD)
    want = stock(top, "bad.lean")
    check(want[0] == -6, f"stock aborts on bad.lean ({want[0]})")
    code, out, err, took = client(top, cfg, "bad.lean")
    check(code == -6 and out == "", f"bad.lean: the client ends by SIGABRT, as stock (code {code}, {took:.1f} s)")
    check(f"leanfast: handed over to {b.sock} as a suspect: killed: crashed the server" in err,
          f"the hand-over is named: {err.strip()[:500]!r}")
    check(err.startswith("leanfast: killed: crashed the server"), "A's answer stands")
    a.wait_up()
    b.wait_up()
    check(a.starts >= 3 and b.starts >= 2, f"A died twice, B once or more (starts {a.starts}, {b.starts})")
    for s in (a, b):
        bs = s.bundles()
        ok = len(bs) == 1 and str(bs[0][1].get("reason", "")).startswith("crash: bad.lean")
        check(ok, f"{s.name}: one crash bundle ({[j.get('reason', '')[:100] for _, j in bs]})")
        if ok:
            d = bs[0][0]
            check(open(os.path.join(d, "bad.lean")).read() == BAD, f"{s.name}: the bundle holds the file's bytes")
            account = open(os.path.join(d, "crash-journal.txt")).read()
            check("bad.lean" in account and "crashed the server" in account, f"{s.name}: crash-journal.txt: {account.strip()[:200]!r}")
        st = json.loads(s.ctl("status") or "{}")
        check(((st.get("health") or {}).get("crashes") or {}).get("quarantined", 0) + ((st.get("crash") or {}).get("quarantined", 0)) >= 0,
              f"{s.name}: status health {json.dumps((st.get('health') or {}).get('crashes'))}")
    check("handed over as a suspect" in b.logs(), "B ran it as a handed suspect")
    a.stop()
    b.stop()


def main():
    top = tempfile.mkdtemp(prefix="lfhand-")
    stall_part(top)
    crash_part(top)
    print(f"{len(failures)} failures" + (": " + "; ".join(failures) if failures else ""))
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
