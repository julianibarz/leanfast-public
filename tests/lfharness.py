"""Shared pieces of the differential tests: stock truth, the engine process, the comparison."""
import collections, hashlib, json, os, re, select, shutil, subprocess, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
LEAN = os.environ.get("LEAN", "/home/claude/tc/lean-4.33.1-linux/bin/lean")
ENGINE = os.environ.get("LF_ENGINE", os.path.join(HERE, "../lean/build/lfengine"))
os.environ.setdefault("LEANFAST_SYSROOT", os.path.dirname(os.path.dirname(os.path.abspath(LEAN))))
TRUTH = os.environ.get("LF_TRUTH", "/tmp/lf-truth")
STOCK_TIMEOUT = float(os.environ.get("LF_STOCK_TIMEOUT", "120"))
MAX_RSS_MB = int(os.environ.get("LF_MAX_RSS_MB", "3000"))
MARK = b"\x1eLF "
# Warnings that a library gives once per file from whichever command's linter task runs first: stock itself
# puts them at different commands from run to run. One text (the start of the message) per line in
# LF_MOVABLE_WARNINGS. A text written `?TEXT` may also be absent or repeated on one side: FC's moduleDocstring
# linter checks and inserts into a process-global set in two steps, so stock gives it 0, 1 or 2 times.
MOVABLE = [t for t in os.environ.get("LF_MOVABLE_WARNINGS", "").split("\n") if t.strip()]


def read_text(path):
    return open(path, "rb").read().decode("utf-8", errors="surrogateescape")


def _cached(key, compute):
    os.makedirs(TRUTH, exist_ok=True)
    cf = os.path.join(TRUTH, hashlib.sha256(key).hexdigest() + ".json")
    if os.path.exists(cf):
        try:
            return json.load(open(cf))
        except ValueError:
            pass
    r = compute()
    tmp = cf + ".%d.%d.tmp" % (os.getpid(), threading.get_ident())
    json.dump(r, open(tmp, "w"))
    os.replace(tmp, cf)
    return r


def _run_stock(path, cwd, lean_path=None):
    t = time.time()
    env = dict(os.environ, LEAN_PATH=lean_path) if lean_path is not None else None
    try:
        p = subprocess.run([LEAN, path], capture_output=True, timeout=STOCK_TIMEOUT, stdin=subprocess.DEVNULL, cwd=cwd,
                           env=env)
        return {"out": p.stdout.decode("utf-8", errors="surrogateescape"), "code": p.returncode,
                "err": p.stderr.decode("utf-8", errors="replace")[-2000:], "secs": time.time() - t}
    except subprocess.TimeoutExpired:
        return {"out": "", "code": -9, "err": "timeout", "secs": time.time() - t}


def stock(path, cwd=None):
    """Stock `lean PATH` started in `cwd`: {out, code, secs}. Cached by cwd, path and file bytes.
    code -9 is a timeout, other negative codes are the signal that killed stock."""
    cwd = cwd or os.getcwd()
    data = open(os.path.join(cwd, path), "rb").read()
    return _cached(b"2\0" + cwd.encode() + b"\0" + path.encode() + b"\0" + data, lambda: _run_stock(path, cwd))


def stock_unstable(path, cwd, exp):
    """Whether a second, uncached run of stock disagrees with the cached one `exp` (timings, addresses or
    scheduling in the output). Remembered with the cached result."""
    cwd = cwd or os.getcwd()
    if "unstable" not in exp:
        again = _run_stock(path, cwd)
        exp["unstable"] = again["out"] != exp["out"] or again["code"] != exp["code"]
        data = open(os.path.join(cwd, path), "rb").read()
        key = b"2\0" + cwd.encode() + b"\0" + path.encode() + b"\0" + data
        cf = os.path.join(TRUTH, hashlib.sha256(key).hexdigest() + ".json")
        if os.path.exists(cf):
            tmp = cf + ".%d.%d.tmp" % (os.getpid(), threading.get_ident())
            json.dump(exp, open(tmp, "w"))
            os.replace(tmp, cf)
    return exp["unstable"]


def stock_text(name, data):
    """Stock result for a file called `name` with contents `data`, run in a directory of its own (so that
    several versions of one file can be computed at once). Cached by name and contents."""
    def compute():
        d = tempfile.mkdtemp(prefix="lfstock-")
        try:
            open(os.path.join(d, name), "wb").write(data)
            return _run_stock(name, d)
        finally:
            shutil.rmtree(d, ignore_errors=True)
    return _cached(b"text\0" + name.encode() + b"\0" + data, compute)


class EngineGone(Exception):
    """The engine process exited or stopped answering. `kind` is "died" or "timeout"."""
    def __init__(self, kind, detail, leaked=""):
        super().__init__(f"{kind}: {detail}")
        self.kind, self.detail, self.leaked = kind, detail, leaked


class Engine:
    def __init__(self, store):
        self.store = store
        self.start()

    def start(self):
        self.p = subprocess.Popen([ENGINE, "serve", self.store], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, bufsize=0)
        # stderr is read all the time: an engine whose stderr pipe is full blocks in the middle of a check
        self.err = collections.deque(maxlen=64)
        self.err_reader = threading.Thread(target=self._drain, args=(self.p.stderr, self.err), daemon=True)
        self.err_reader.start()
        self.buf = b""

    @staticmethod
    def _drain(f, sink):
        try:
            while True:
                chunk = f.read(1 << 16)
                if not chunk: break
                sink.append(chunk)
        except (OSError, ValueError):
            pass

    def stderr_tail(self):
        return b"".join(self.err).decode("utf-8", errors="replace")[-600:]

    def where_stuck(self):
        """What the threads of an engine that does not answer are doing: on macOS their stacks (`sample`,
        written to a file), on Linux each thread's state and the system call it sits in."""
        pid = self.p.pid
        try:
            if shutil.which("sample"):
                out = os.path.join(tempfile.gettempdir(), "lfengine-stuck-%d-%d.txt" % (pid, time.time()))
                subprocess.run(["sample", str(pid), "2", "-file", out], capture_output=True, timeout=60)
                return "thread stacks: " + out
            names = {"0": "read", "1": "write", "7": "poll", "35": "nanosleep", "202": "futex", "230": "nanosleep",
                     "running": "running"}
            seen = collections.Counter()
            for t in os.listdir(f"/proc/{pid}/task"):
                stat = open(f"/proc/{pid}/task/{t}/stat").read()
                state = stat[stat.rindex(")") + 2]
                call = open(f"/proc/{pid}/task/{t}/syscall").read().split()[0]
                seen[f"{state}/{names.get(call, call)}"] += 1
            return "threads (state/system call): " + ", ".join(f"{k} x{v}" for k, v in sorted(seen.items()))
        except Exception as err:
            return f"no thread report: {err}"

    def rss_mb(self):
        try:
            for line in open(f"/proc/{self.p.pid}/status"):
                if line.startswith("VmRSS:"):
                    return int(line.split()[1]) // 1024
        except OSError:
            pass
        return 0

    def restart(self):
        self.kill()
        self.start()

    def kill(self):
        try:
            self.p.kill()
        except OSError:
            pass
        self.p.wait()
        for f in (self.p.stdin, self.p.stdout, self.p.stderr):
            try:
                f.close()
            except OSError:
                pass

    def check(self, path, cwd=None, timeout=300, **extra):
        """One check. Returns the reply plus `leaked`: bytes the checked file wrote straight to the
        process's stdout before the reply. Restarts the engine and raises EngineGone if it dies or hangs."""
        return self._ask(self._request(path, cwd, extra), timeout)

    def check_many(self, checks, timeout=300):
        """Several checks at the same time: `checks` is a list of (path, cwd, extra). Returns the replies in
        that order. What any of them wrote to the process's stdout is `leaked` of the first reply."""
        got = self._ask({"batch": [self._request(p, c, x) for p, c, x in checks]}, timeout)
        replies = got["batch"]
        for i, r in enumerate(replies):
            r["leaked"] = got["leaked"] if i == 0 else ""
        return replies

    @staticmethod
    def _request(path, cwd, extra):
        return dict(file=os.path.join(cwd or os.getcwd(), path), name=path, cwd=cwd or os.getcwd(), **extra)

    def _ask(self, req, timeout):
        try:
            self.p.stdin.write((json.dumps(req) + "\n").encode())
        except OSError:
            pass
        deadline = time.time() + timeout
        fd = self.p.stdout.fileno()
        while True:
            i = self.buf.find(MARK)
            if i >= 0:
                j = self.buf.find(b"\n", i)
                if j >= 0:
                    leaked, line, self.buf = self.buf[:i], self.buf[i + len(MARK):j], self.buf[j + 1:]
                    got = json.loads(line)
                    got["leaked"] = leaked.decode("utf-8", errors="surrogateescape")
                    return got
            left = deadline - time.time()
            r = select.select([fd], [], [], max(left, 0))[0] if left > 0 else []
            if not r:
                leaked = self.buf.decode("utf-8", errors="replace")
                detail = (f"no reply within {timeout:.0f} s; {self.where_stuck()}; "
                          f"stderr: {self.stderr_tail().strip()}")
                self.restart()
                raise EngineGone("timeout", detail, leaked)
            chunk = os.read(fd, 1 << 16)
            if not chunk:
                code = self.p.wait()
                self.err_reader.join(2)
                leaked = self.buf.decode("utf-8", errors="replace")
                detail = f"exit code {code}; stderr: {self.stderr_tail().strip()}"
                self.kill()
                self.start()
                raise EngineGone("died", detail, leaked)
            self.buf += chunk

    def close(self):
        try:
            self.p.stdin.close()
            self.p.wait(timeout=30)
        except Exception:
            pass
        self.kill()


def run_one(eng, path, cwd=None, timeout=None, exp=None, **extra):
    """Checks `path` with the engine and with stock. Returns a record with `outcome`:
    same      output and exit code equal stock's
    diff      they differ
    decline   the engine declined, or the file wrote to the process's stdout (an engine answer with no verdict)
    died      the engine process exited
    timeout   the engine did not answer
    skip      stock itself timed out or crashed
    unstable  they differ, and so do two runs of stock
    moved     they differ only in the command at which a once-per-file warning (MOVABLE) is given (or, for a
              `?TEXT`, in whether it is given at all)
    """
    exp_is_file = exp is None
    if exp is None:
        exp = stock(path, cwd)
    rec = {"file": path, "stock_code": exp["code"], "stock_secs": round(exp["secs"], 3)}
    if timeout is None:
        timeout = max(120.0, 4 * exp["secs"] + 60)
    t = time.time()
    try:
        got = eng.check(path, cwd, timeout=timeout, **extra)
    except EngineGone as err:
        rec.update(outcome=err.kind, detail=err.detail, leaked=err.leaked[-300:], fast_secs=round(time.time() - t, 3))
        if exp["code"] < 0:
            rec["stock_bad"] = True
        return rec, exp, None
    rec["fast_secs"] = round(time.time() - t, 3)
    _classify(rec, exp, got, path, cwd, exp_is_file)
    return rec, exp, got


def _classify(rec, exp, got, path, cwd, exp_is_file):
    rec["stats"] = got.get("stats")
    if exp["code"] < 0:
        rec["outcome"] = "skip"
    elif "decline" in got:
        rec.update(outcome="decline", detail=got["decline"])
    elif "internal" in got:
        rec.update(outcome="internal", detail=got["internal"])
    elif got["leaked"]:
        rec.update(outcome="decline", detail="wrote %d bytes to the process's stdout" % len(got["leaked"]))
    elif got["out"] == exp["out"] and got["code"] == exp["code"]:
        rec["outcome"] = "same"
    elif got["code"] == exp["code"] and same_but_position(exp["out"], got["out"]):
        rec["outcome"] = "moved"
    elif exp_is_file and stock_unstable(path, cwd, exp):
        rec["outcome"] = "unstable"
    else:
        rec["outcome"] = "diff"


def run_many(eng, paths, cwd=None):
    """`run_one` for several files checked at the same time. Returns the (record, stock, reply) triples in
    order. An engine that dies or hangs gives that outcome to every file of the group."""
    exps = [stock(p, cwd) for p in paths]
    recs = [{"file": p, "stock_code": e["code"], "stock_secs": round(e["secs"], 3)} for p, e in zip(paths, exps)]
    timeout = max(120.0, 4 * sum(e["secs"] for e in exps) + 60)
    t = time.time()
    try:
        gots = eng.check_many([(p, cwd, {}) for p in paths], timeout=timeout)
    except EngineGone as err:
        for rec in recs:
            rec.update(outcome=err.kind, detail=err.detail, leaked=err.leaked[-300:], fast_secs=round(time.time() - t, 3))
        return [(rec, exp, None) for rec, exp in zip(recs, exps)]
    secs = round((time.time() - t) / len(paths), 3)
    leaked = any(g["leaked"] for g in gots)
    for rec, exp, got, p in zip(recs, exps, gots, paths):
        rec["fast_secs"] = secs
        # what one file wrote to the process's stdout cannot be told from what the others wrote
        got["leaked"] = "?" if leaked else ""
        _classify(rec, exp, got, p, cwd, True)
    return list(zip(recs, exps, gots))


HEADER = re.compile(r"^[^\n]*?:\d+:\d+: (?:error|warning|info|information)(?:\([^)\n]*\))?: ", re.M)


def _drop_messages(out, text):
    """`out` without the messages (header line through the line before the next message header) that are a
    warning starting with `text`, and how many there were."""
    starts = [m.start() for m in HEADER.finditer(out)] + [len(out)]
    keep, n = [out[:starts[0]]], 0
    for i, j in zip(starts, starts[1:]):
        msg = out[i:j]
        first = msg.split("\n", 1)[0]
        if re.search(r":\d+:\d+: warning: " + re.escape(text), first):
            n += 1
        else:
            keep.append(msg)
    return "".join(keep), n


def same_but_position(a, b, texts=None):
    """Whether two outputs are equal once the messages `FILE:LINE:COL: warning: TEXT...` (with their following
    lines) for the given texts are taken out, with the same number of such messages for every text in both;
    for a text written `?TEXT` the numbers may differ (absent or repeated on one side). Nothing else is
    tolerated."""
    texts = MOVABLE if texts is None else texts
    if not texts:
        return False
    rests, counts = [], []
    for out in (a, b):
        n = []
        for t in texts:
            out, k = _drop_messages(out, t[1:] if t.startswith("?") else t)
            n.append(None if t.startswith("?") else k)
        rests.append(out); counts.append(n)
    return rests[0] == rests[1] and counts[0] == counts[1]


def first_diff(a, b, ctx=3):
    """A short description of where two outputs differ."""
    la, lb = a.split("\n"), b.split("\n")
    n = 0
    while n < len(la) and n < len(lb) and la[n] == lb[n]:
        n += 1
    lo = max(0, n - 1)
    return ("@@ line %d\n" % (n + 1) + "\n".join("- " + x[:300] for x in la[lo:n + ctx]) + "\n"
            + "\n".join("+ " + x[:300] for x in lb[lo:n + ctx]))
