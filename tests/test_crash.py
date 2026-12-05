#!/usr/bin/env python3
"""A file that crashes the one-process server is found and quarantined (rust/leanfastd/src/crashlog.rs).

Runs the host server (`host/target/release/leanfastd`, engine "embedded") and the client
(`rust/target/release/leanfast`), with an 8 MB thread stack (`LEAN_STACK_SIZE_KB`, the same for server,
client and stock), and plays the supervisor: when the server dies, it starts the next one.

* `bad.lean` overflows the stack in native code in a pool task: stock aborts (SIGABRT), the server dies.
  It is sent while `slow.lean` runs, so the first crash cannot tell them apart: both are suspects.
* The next server runs each suspect alone and isolated, the oldest first; `plain.lean`, sent then, waits
  ("crash_solo" in its verdict line). `bad.lean` crashes it again while alone: the server after that
  quarantines it, and the client of `bad.lean` ends by SIGABRT ("killed: crashed the server"), as stock.
* `slow.lean` and `plain.lean` get stock's answers; `slow.lean` is no suspect any more; the last server
  is alive and its status counts the quarantine.
* A server killed with SIGKILL (as by the system's memory killer) while `slow2.lean` runs: the next one
  names it as the likely culprit by memory and makes it a suspect; it runs alone for `crash_solo_s`
  (1.5 s here), and `plain2.lean`, sent meanwhile, waits that long (`hold_ms.crash_solo`).
"""
import glob, json, os, shutil, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
LEAN = os.environ.get("LEAN", "/home/claude/tc/lean-4.33.1-linux/bin/lean")
SERVER = os.environ.get("LF_SERVER", os.path.join(ROOT, "host/target/release/leanfastd"))
CLIENT = os.environ.get("LF_CLIENT", os.path.join(ROOT, "rust/target/release/leanfast"))
SYSROOT = os.path.dirname(os.path.dirname(os.path.abspath(LEAN)))

BAD = """import Lean
open Lean
def deep (n : Nat) : Expr := Id.run do
  let mut e := mkBVar 0
  for _ in [0:n] do e := mkApp e (mkConst ``Nat)
  return e
#eval IO.sleep 1500
-- in a task of Lean's pool: an overflow on the check's own thread no longer ends the server
#eval (Task.spawn fun _ => ((deep 400000).instantiate1 (mkConst ``Nat)).approxDepth).get
"""
SLOW = '#eval IO.sleep 10000\n#eval IO.println "slow done"\ntheorem s : 2 + 2 = 4 := rfl\n'
PLAIN = "theorem p : 1 + 1 = 2 := rfl\n#check p\n"

failures = []



def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


class Servers:
    def __init__(self, top):
        self.top = top
        self.cfg = os.path.join(top, "cfg.json")
        self.sock = os.path.join(top, "sock")
        self.store = os.path.join(top, "store")
        json.dump({"socket": self.sock, "spool": os.path.join(top, "spool"), "store": self.store,
                   "stock_lean": LEAN, "engine": "embedded", "concurrency": 2, "warm_headers": 0,
                   "crash_solo_s": 30, "client_wait_s": 300}, open(self.cfg, "w"))
        self.n = 0
        self.p = None

    def start(self):
        self.n += 1
        self.log = os.path.join(self.top, f"server{self.n}.log")
        env = dict(os.environ, LEANFAST_SYSROOT=SYSROOT)
        self.p = subprocess.Popen([SERVER, "serve", "--config", self.cfg], stdout=subprocess.DEVNULL,
                                  stderr=open(self.log, "w"), env=env, cwd=self.top)
        for _ in range(600):
            if os.path.exists(self.sock) and self.ctl("ping").strip() == "pong":
                return
            if self.p.poll() is not None:
                break
            time.sleep(0.05)
        raise RuntimeError(f"server {self.n} did not start: {open(self.log).read()[-2000:]}")

    def ctl(self, cmd):
        r = subprocess.run([SERVER, cmd, "--config", self.cfg], capture_output=True, text=True, timeout=30)
        return r.stdout

    def wait_death(self, timeout):
        try:
            return self.p.wait(timeout)
        except subprocess.TimeoutExpired:
            return None

    def log_text(self):
        return open(self.log).read()

    def wait_log(self, text, timeout=10):
        """Whether the log has `text` within `timeout` seconds (the start-up lines come from the scheduler
        thread, beside the accept thread's)."""
        end = time.time() + timeout
        while time.time() < end:
            if text in self.log_text():
                return True
            time.sleep(0.05)
        return False


def start_with_optional(s, **keys):
    """Starts `s` with these extra configuration keys; a server too old for one (it refuses a key it
    does not know, and says which) is started without it."""
    cfg = json.load(open(s.cfg))
    cfg.update(keys)
    json.dump(cfg, open(s.cfg, "w"))
    try:
        s.start()
    except RuntimeError as e:
        unknown = [k for k in keys if k in str(e)]
        if not unknown:
            raise
        for k in unknown:
            cfg.pop(k)
        json.dump(cfg, open(s.cfg, "w"))
        s.start()


def client(top, name, out):
    t = time.time()
    r = subprocess.run([CLIENT, name], capture_output=True, cwd=top,
                       env=dict(os.environ, LEANFAST_CONFIG=os.path.join(top, "cfg.json")))
    out[name] = (r.returncode, r.stdout.decode(), r.stderr.decode(), time.time() - t)


def stock(top, name):
    r = subprocess.run([LEAN, name], capture_output=True, cwd=top)
    return r.returncode, r.stdout.decode()


def main():
    os.environ["LEAN_STACK_SIZE_KB"] = "8192"
    top = tempfile.mkdtemp(prefix="lfcrash-")
    for name, text in (("bad.lean", BAD), ("slow.lean", SLOW), ("plain.lean", PLAIN)):
        open(os.path.join(top, name), "w").write(text)
    want = {n: stock(top, n) for n in ("bad.lean", "slow.lean", "plain.lean")}
    check(want["bad.lean"][0] == -6, f"stock aborts on bad.lean (code {want['bad.lean'][0]})")
    s = Servers(top)
    s.start()
    got, threads = {}, []

    def send(name):
        t = threading.Thread(target=client, args=(top, name, got))
        t.start()
        threads.append(t)

    send("slow.lean")
    time.sleep(0.5)
    send("bad.lean")
    code = s.wait_death(120)
    check(code is not None and code != 0, f"server 1 died (status {code})")
    journal = open(os.path.join(s.store, "inflight.journal")).read()
    check("slow.lean" in journal and "bad.lean" in journal, "the journal names both checks in flight")
    s.start()
    check(s.wait_log("bad.lean) is a suspect") and s.wait_log("slow.lean) is a suspect"), "server 2: both are suspects")
    time.sleep(1.0)
    send("plain.lean")
    code = s.wait_death(120)
    check(code is not None and code != 0, f"server 2 died (status {code})")
    log2 = s.log_text()
    s.start()
    check(s.wait_log("bad.lean) ran alone: it crashed the server"), "server 3: bad.lean ran alone and is the culprit")
    kept = glob.glob(os.path.join(s.store, "crash", "*.lean"))
    check(any(open(f).read() == BAD for f in kept), "the culprit's bytes are kept in STORE/crash")
    for t in threads:
        t.join(300)
    code, out, err, _ = got.get("bad.lean", (None, "", "", 0))
    check(code == -6 and "killed: crashed the server" in err and out == "",
          f"bad.lean: client ends by SIGABRT, as stock (code {code}, stderr {err.strip()[:200]!r})")
    for n in ("slow.lean", "plain.lean"):
        code, out, err, _ = got.get(n, (None, "", "", 0))
        check((code, out) == want[n], f"{n}: stock's answer (code {code}, stock {want[n][0]}; {err.strip()[:200]!r})")
    st = json.loads(s.ctl("status"))
    crash = st.get("crash", {})
    check(crash.get("quarantined") == 1 and crash.get("killed", 0) >= 1, f"status: crash {json.dumps({k: crash.get(k) for k in ('quarantined', 'killed', 'suspects')})}")
    check(not any(x.get("file") == "slow.lean" for x in crash.get("suspects") or []), "slow.lean is no suspect any more")
    print("journal: %s writes, %.1f us each" % (crash.get("journal_writes"), crash.get("journal_us_per_write") or 0))
    s.ctl("shutdown")
    check(s.wait_death(30) == 0, "server 3 stops")
    log3 = s.log_text()

    # a suspect that does not crash runs alone for `crash_solo_s`, a request behind it waits that long
    open(os.path.join(top, "slow2.lean"), "w").write(SLOW.replace("slow done", "slow two"))
    open(os.path.join(top, "plain2.lean"), "w").write(PLAIN + "-- two\n")
    want.update({n: stock(top, n) for n in ("slow2.lean", "plain2.lean")})
    cfg = json.load(open(s.cfg))
    cfg["crash_solo_s"] = 1.5
    json.dump(cfg, open(s.cfg, "w"))
    # a crash while it runs makes it a suspect: here the supervisor's kill -9
    s.start()
    got.clear()
    threads.clear()
    send("slow2.lean")
    time.sleep(1.5)
    s.p.kill()
    s.wait_death(30)
    s.start()
    check(s.wait_log("slow2.lean) is a suspect"), "after a kill -9, the check that ran is a suspect")
    check("the likely culprit is check" in s.log_text() and "(slow2.lean)" in s.log_text().split("likely culprit")[-1][:40],
          "after a kill -9 (what the system's memory killer does) the log names the largest check by memory")
    for _ in range(200):
        if json.loads(s.ctl("status")).get("crash", {}).get("solo") is not None:
            break
        time.sleep(0.05)
    send("plain2.lean")
    for t in threads:
        t.join(120)
    for n in ("slow2.lean", "plain2.lean"):
        code, out, err, _ = got.get(n, (None, "", "", 0))
        check((code, out) == want[n], f"{n}: stock's answer (code {code}; {err.strip()[:200]!r})")
    lines = []
    for f in glob.glob(os.path.join(s.store, "verdicts", "*")):
        lines += [json.loads(l) for l in open(f) if l.strip()]
    held = [l["hold_ms"].get("crash_solo", 0) for l in lines if l.get("file", "").endswith("plain2.lean") and l.get("hold_ms")]
    check(bool(held) and 700 <= held[0] <= 3000, f"plain2.lean waited for the suspect alone until its 1.5 s were over (hold_ms.crash_solo {held})")
    check(s.wait_log("has run alone for 1.5 s"), "the log says when the suspect stopped running alone")
    st = json.loads(s.ctl("status"))
    crash = st.get("crash", {})
    check(crash.get("solo_runs") == 1 and crash.get("solo_ended") == 1 and crash.get("cleared") == 1 and not crash.get("suspects"),
          f"status: crash {json.dumps({k: crash.get(k) for k in ('solo_runs', 'solo_ended', 'cleared', 'suspects')})}")
    s.ctl("shutdown")
    s.wait_death(30)
    if failures:
        print("logs:\n--- 2\n" + log2[-3000:] + "\n--- 3\n" + log3[-3000:] + "\n--- 4\n" + s.log_text()[-3000:])
    print(f"{len(failures)} failures" + (": " + "; ".join(failures) if failures else ""))
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
