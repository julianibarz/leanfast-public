#!/usr/bin/env python3
"""Driver for `lfembed serve`: starts the embedded engine and runs checks concurrently.

Shared by the experiment scripts in this directory (bench.py, leaks.py, cancel.py, kill.py).
"""
import hashlib, json, os, queue, subprocess, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
SYSROOT = os.environ.get("LEAN_SYSROOT", "/home/claude/tc/lean-4.33.1-linux")
LEAN = os.path.join(SYSROOT, "bin", "lean")
EMBED = os.environ.get("LF_EMBED", os.path.join(HERE, "../target/release/lfembed"))
ENGINE = os.environ.get("LF_ENGINE", os.path.join(HERE, "../../lean/build/lfengine"))
ELAB = "/home/claude/leanprover/lean4/tests/elab"
TRUTH = os.environ.get("LF_TRUTH", "/tmp/lf-truth-embed")


def stock(path, cwd=None, timeout=300, lean_path=None):
    """Stock `lean PATH` run in `cwd`: {"out", "code", "err", "secs"}, cached by content.
    With `lean_path` (not cached) the run has that LEAN_PATH."""
    os.makedirs(TRUTH, exist_ok=True)
    text = open(os.path.join(cwd or ".", path), "rb").read()
    h = hashlib.sha256(path.encode() + b"\0" + (cwd or "").encode() + b"\0" + text).hexdigest()
    cf = os.path.join(TRUTH, h + ".json")
    if lean_path is None and os.path.exists(cf):
        return json.load(open(cf))
    env = dict(os.environ)
    env.pop("LEAN_PATH", None)
    if lean_path is not None:
        env["LEAN_PATH"] = lean_path
        cf = os.devnull
    t = time.time()
    try:
        p = subprocess.run([LEAN, path], capture_output=True, cwd=cwd, timeout=timeout, stdin=subprocess.DEVNULL,
                           env=env)
        r = {"out": p.stdout.decode("utf-8", "replace"), "code": p.returncode,
             "err": p.stderr.decode("utf-8", "replace"), "secs": time.time() - t}
    except subprocess.TimeoutExpired:
        r = {"out": "", "code": -9, "err": "timeout", "secs": time.time() - t}
    json.dump(r, open(cf, "w"))
    return r


class Embed:
    def __init__(self, store="-", args=(), env=None, cwd=None):
        e = dict(os.environ)
        e.setdefault("LEAN_SYSROOT", SYSROOT)
        e.update(env or {})
        self.p = subprocess.Popen([EMBED, "serve", store, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, env=e, cwd=cwd)
        self.replies = queue.Queue()
        self.leaked = []          # lines a checked file wrote straight to the process's stdout
        self.pending = []
        threading.Thread(target=self._read, daemon=True).start()
        self.expect(lambda r: r.get("ready"), 120)

    def _read(self):
        for raw in self.p.stdout:
            line = raw.decode("utf-8", "replace")
            i = line.find("\x1eLF ")
            if i >= 0:
                if i > 0:
                    self.leaked.append(line[:i])
                self.replies.put(json.loads(line[i + 4:]))
            else:
                self.leaked.append(line)
        self.replies.put({"eof": True})

    def cmd(self, line):
        self.p.stdin.write((line + "\n").encode())
        self.p.stdin.flush()

    def expect(self, pred, timeout=600):
        """Next reply matching `pred`; others are kept for later calls."""
        for i, r in enumerate(self.pending):
            if pred(r):
                return self.pending.pop(i)
        end = time.time() + timeout
        while True:
            left = end - time.time()
            if left <= 0:
                raise TimeoutError("no reply")
            try:
                r = self.replies.get(timeout=left)
            except queue.Empty:
                raise TimeoutError("no reply")
            if r.get("eof"):
                raise EOFError("lfembed exited with %s" % self.p.wait())
            if pred(r):
                return r
            self.pending.append(r)

    def start(self, id, path, cwd=None, lean_path=None):
        self.cmd("check %d %s %s %s" % (id, path, cwd or "-", lean_path or ""))

    def result(self, id, timeout=600):
        return self.expect(lambda r: r.get("id") == id, timeout)

    def check(self, id, path, cwd=None, timeout=600, lean_path=None):
        self.start(id, path, cwd, lean_path)
        return self.result(id, timeout)

    def stat(self):
        self.cmd("stat")
        return self.expect(lambda r: "rss_kb" in r)

    def idle(self, timeout=600):
        self.cmd("wait")
        return self.expect(lambda r: r.get("idle"), timeout)

    def alive(self):
        return self.p.poll() is None

    def close(self):
        try:
            self.cmd("quit")
            self.p.stdin.close()
        except Exception:
            pass
        try:
            return self.p.wait(timeout=20)
        except subprocess.TimeoutExpired:
            self.p.kill()
            return self.p.wait()


def smaps(pid):
    """Rss/Pss/private figures of a process in kB (zeros if it is gone)."""
    out = {"Rss": 0, "Pss": 0, "Pss_Anon": 0, "Pss_File": 0, "Private_Dirty": 0, "Private_Clean": 0}
    try:
        for line in open("/proc/%d/smaps_rollup" % pid):
            k, _, v = line.partition(":")
            if k in out:
                out[k] = int(v.split()[0])
    except OSError:
        pass
    return out
