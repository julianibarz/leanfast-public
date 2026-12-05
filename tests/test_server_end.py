#!/usr/bin/env python3
"""The checks a server had when it ended without answering (its watchdog, a crash, a kill) are run
once more by the next server, and their clients get that answer: never silence until their deadline.

Runs the plain server of this build (`rust/target/release/leanfastd`, engine "stock") with a fake
`lean` that sleeps as each file says, and the client (`rust/target/release/leanfast`); plays the
supervisor. No Lean is needed.

* Two clients wait, one over the socket and one over the file transport, while their checks run. The
  server leaves the sign of a restart and is killed (as its watchdog's exit does: `watchdog.rs`
  `exit_for_restart`). The next server takes both as suspects of the end, runs each once, alone, and
  both clients get the verdict, each from one run.
* The rerun ends the server too (killed while the suspect runs alone): the server after it names the
  file as the culprit and its client is answered "killed: crashed the server", with a bug bundle,
  instead of a third run.
"""
import glob, json, os, signal, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
SERVER = os.environ.get("LF_SERVER", os.path.join(ROOT, "rust/target/release/leanfastd"))
CLIENT = os.environ.get("LF_CLIENT", os.path.join(ROOT, "rust/target/release/leanfast"))

FAKE_LEAN = """#!/bin/sh
# lean FILE: sleeps the seconds of the file's first line ("-- sleep N"), then answers.
for a in "$@"; do case "$a" in *.lean) f="$a";; esac; done
n=$(head -1 "$f" | sed -n 's/^-- sleep //p')
[ -n "$n" ] && sleep "$n"
echo "checked $(basename "$f")"
"""

failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


class Run:
    def __init__(self, top):
        self.top = top
        self.work = os.path.join(top, "work")
        os.makedirs(self.work)
        lean = os.path.join(top, "lean")
        open(lean, "w").write(FAKE_LEAN)
        os.chmod(lean, 0o755)
        self.cfg = os.path.join(top, "cfg.json")
        self.store = os.path.join(top, "store")
        self.bugs = os.path.join(top, "bugs")
        json.dump({"socket": os.path.join(top, "s"), "spool": os.path.join(top, "spool"), "store": self.store,
                   "stock_lean": lean, "engine": "stock", "concurrency": 2, "warm_headers": 0,
                   "client_wait_s": 120, "crash_solo_s": 60, "timeout_s": 120, "bug_dir": self.bugs},
                  open(self.cfg, "w"))
        self.servers = []

    def start(self):
        log = open(os.path.join(self.top, f"server{len(self.servers) + 1}.log"), "w")
        p = subprocess.Popen([SERVER, "serve", "--config", self.cfg], stdout=log, stderr=subprocess.STDOUT)
        self.servers.append(p)
        self.wait(lambda: self.status() is not None, "the server to answer")
        return p

    def status(self):
        r = subprocess.run([SERVER, "status", "--config", self.cfg], capture_output=True, text=True)
        try:
            return json.loads(r.stdout) if r.returncode == 0 else None
        except ValueError:
            return None

    def running(self):
        st = self.status() or {}
        return sorted(c.get("file") for c in st.get("checks") or [] if c.get("state") == "running")

    def end(self, p):
        """As the watchdog does: the sign of a restart, then the process is gone at once."""
        subprocess.run([SERVER, "mark-restart", "--config", self.cfg], capture_output=True)
        p.send_signal(signal.SIGKILL)
        p.wait()

    def wait(self, cond, what, timeout=30):
        t = time.time()
        while time.time() - t < timeout:
            if cond():
                return True
            time.sleep(0.05)
        check(False, f"timed out waiting for {what}")
        return False

    def client(self, name, transport):
        env = {k: v for k, v in os.environ.items() if not k.startswith("LEAN")}
        env.update(LEANFAST_CONFIG=self.cfg, LEANFAST_TRANSPORT=transport, LEANFAST_DEBUG="1")
        return subprocess.Popen([CLIENT, name], cwd=self.work, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def file(self, name, secs):
        open(os.path.join(self.work, name), "w").write(f"-- sleep {secs}\ntheorem t : True := trivial -- {name}\n")

    def log(self, n):
        return open(os.path.join(self.top, f"server{n}.log")).read()

    def verdicts(self):
        """The verdict lines of every server so far (a killed server wrote none for its checks)."""
        lines = []
        for f in sorted(glob.glob(os.path.join(self.store, "verdicts", "*"))):
            lines += [json.loads(x) for x in open(f) if x.strip()]
        return lines

    def stop(self):
        for p in self.servers:
            if p.poll() is None:
                p.terminate()
                p.wait()


def both_transports(top):
    r = Run(top)
    s1 = r.start()
    r.file("a.lean", 3)
    r.file("b.lean", 3)
    a = r.client("a.lean", "socket")
    b = r.client("b.lean", "spool")
    r.wait(lambda: r.running() == ["a.lean", "b.lean"], "both checks to run")
    t0 = time.time()
    r.end(s1)
    time.sleep(1)
    r.start()
    outs = {n: p.communicate(timeout=60) + (p.returncode,) for n, p in (("a", a), ("b", b))}
    took = time.time() - t0
    for n in "ab":
        out, err, code = outs[n]
        check(code == 0 and out == f"checked {n}.lean\n", f"{n}.lean ({'socket' if n == 'a' else 'spool'}): the next server's verdict (exit {code}, {out!r}, {err.strip()[-200:]!r})")
    # each runs alone (3 s), one after the other, plus the restart: well inside the reruns' time
    check(took < 20, f"both answered {took:.1f} s after the end")
    log2 = r.log(2)
    check(all(f"({n}.lean) is a suspect" in log2 for n in "ab"), "the next server took both as suspects")
    verdicts = [v for v in r.verdicts() if v.get("file") in ("a.lean", "b.lean")]
    counts = {n: sum(1 for v in verdicts if v.get("file") == f"{n}.lean") for n in "ab"}
    check(counts == {"a": 1, "b": 1}, f"one run each in the verdict log {counts}")
    check(len(glob.glob(os.path.join(r.bugs, "*"))) == 0, "a plain kill files no bundle (the watchdog's exit does)")
    r.stop()


def rerun_ends_it_too(top):
    r = Run(top)
    s1 = r.start()
    r.file("c.lean", 4)
    c = r.client("c.lean", "socket")
    r.wait(lambda: r.running() == ["c.lean"], "c to run")
    r.end(s1)
    s2 = r.start()
    r.wait(lambda: r.running() == ["c.lean"], "c to run again, alone")
    r.end(s2)
    r.start()
    out, err = c.communicate(timeout=60)
    code = c.returncode
    check(code in (134, -6) and "crashed the server" in err and "bug filed" in err,
          f"the second end names it: crashed the server, with a bundle (exit {code}, {err.strip()[-300:]!r})")
    runs = sum(1 for v in r.verdicts() if v.get("file") == "c.lean")
    check(runs == 1 and "ran alone: it crashed the server" in r.log(3), f"no third run (verdict lines: {runs})")
    r.stop()


def main():
    for b in (SERVER, CLIENT):
        if not os.access(b, os.X_OK):
            print(f"missing {b}: cargo build --release in rust/")
            return 2
    with tempfile.TemporaryDirectory(prefix="lf-end-") as top:
        if os.environ.get("KEEP"):
            top = tempfile.mkdtemp(prefix="lf-end-keep-")
        both_transports(os.path.join(top, "1"))
        rerun_ends_it_too(os.path.join(top, "2"))
    print(f"{len(failures)} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
