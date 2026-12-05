#!/usr/bin/env python3
"""End-to-end check on the real files: thin client -> one-process server, compared with a finished stock replay run.

    clientcheck.py RUN [--client PATH] [--server PATH] [--config FILE] [--supervisor SCRIPT] [--passes 2] [--jobs 4]
                       [--limit N] [--max-gb 12] [--max-gb-grace 20] [--shed-every 5] [--wait S] [--keep-server]
                       [--client-wait 60]

RUN is a stock run directory as for realcheck.py: stock Lean's recorded output and exit code for every entry are the
reference. For every timed entry that stock finished, `CLIENT FILE` is run
the way the benchmark harness runs it: in the recorded working directory, with the recorded LEAN* environment and the
entry's overlay directory in front of LEAN_PATH, stdout and stderr captured together. Output and exit code are
compared with what stock printed; the pass is good when N of N are "same". Entries run in recorded order, --jobs at a time, --passes times (pass 1: first
sight of each file, later passes: everything already seen).

The server is started here, through its supervisor (mac/leanfastd-run.sh; --supervisor "" starts it directly, and
then nothing starts it again when it leaves for a restart), unless one already answers on the configured socket. It
is shut down at the end unless --keep-server is given or it was already running. Its memory (phys_footprint) is
sampled twice a second, and the sampling follows the supervisor's restarts. Above --max-gb the server is asked to
give up one check (`leanfastd shed`; that check's client reports "killed: shed") every --shed-every seconds; if it is
still above after --max-gb-grace seconds it is shut down (`leanfastd shutdown`, which ends the supervisor too), and
the checks that follow report "no verdict". When capacity.json says critical it is shut down at once. Only a server
that is still there after the shutdown (30 s; 5 s when critical) is killed, its supervisor stopped first.
The client only ever answers with the server's verdict. Without one it exits with a line of its own, recorded as the
status: "no verdict" (75: no server answered within --client-wait seconds, which this script sets through
LEANFAST_WAIT_MS), "killed: REASON" (the server stopped the check), "internal error: ..." or "not served: ..." (70).

Machine rules are those of realcheck.py (budget.json owner slot, capacity.json, nice 10).
Writes only under ~/lefttosolve/scratch/leanfast-clientcheck/ and what the server configuration names.
"""
import argparse, json, os, re, signal, subprocess, sys, threading, time
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import realcheck as rc

OUT = f"{rc.LTS}/scratch/leanfast-clientcheck"
NO_VERDICT = re.compile(rb"^leanfast: ((?:killed|no verdict|internal error|not served)\b.*)$", re.M)


def ctl(a, *cmd, timeout=20):
    try:
        r = subprocess.run([a.server, *cmd, "--config", a.config], capture_output=True, text=True, timeout=timeout)
        return r.returncode, r.stdout
    except Exception as e:
        return 1, str(e)


def status(a):
    code, out = ctl(a, "status")
    try: return json.loads(out) if code == 0 else None
    except Exception: return None


class Server:
    def __init__(self, a):
        self.a = a; self.p = None; self.pid = None; self.peak = 0.0; self.stop = False
        self.stopped = None; self.killed = None; self.sheds = 0; self.restarts = 0
        st = status(a)
        if st: self.pid = st.get("pid"); self.ours = False
        else:
            self.ours = True
            env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": rc.HOME, "TMPDIR": os.environ.get("TMPDIR", "/tmp"),
                   "LF_SERVER": a.server}
            cmd = ["bash", a.supervisor, a.config] if a.supervisor else [a.server, "serve", "--config", a.config]
            # With --keep-server the supervisor must outlive this script and its terminal.
            self.p = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=open(f"{a.out}/server.out", "ab"),
                                      stderr=open(f"{a.out}/server.err", "ab"), env=env, cwd=a.out,
                                      preexec_fn=lambda: os.nice(10), start_new_session=a.keep_server)
            t0 = time.time()
            while not st:
                if self.p.poll() is not None:
                    sys.exit(f"the server did not start (status {self.p.returncode}); see {a.out}/server.err")
                if time.time() - t0 > 60: self.p.terminate(); sys.exit("the server did not answer within 60 s")
                time.sleep(0.2)
                st = status(a)
            self.pid = st.get("pid")
        threading.Thread(target=self.watch, daemon=True).start()

    def watch(self):
        over_since = None; next_shed = 0.0; next_look = 0.0
        while not self.stop:
            time.sleep(0.5)
            now = time.time()
            if self.stopped: continue
            if rc.level() == "critical": self.end("reaper critical", 5); continue
            if not self.pid or not rc.alive(self.pid):
                # The server left for a restart or died: the supervisor starts the next one.
                if now >= next_look:
                    next_look = now + 1.0
                    st = status(self.a)
                    if st and st.get("pid") != self.pid: self.pid = st.get("pid"); self.restarts += 1; over_since = None
                continue
            g = rc.rss_gb(self.pid); self.peak = max(self.peak, g)
            if g <= self.a.max_gb: over_since = None; continue
            over_since = over_since or now
            if now - over_since >= self.a.max_gb_grace:
                self.end(f"memory {g:.1f} GB, above {self.a.max_gb:g} GB for {now - over_since:.0f} s", 30)
            elif now >= next_shed:
                next_shed = now + self.a.shed_every
                code, out = ctl(self.a, "shed")
                try: victim = json.loads(out).get("shed") if code == 0 else None
                except Exception: victim = None
                if victim is not None: self.sheds += 1
                print(f"server at {g:.1f} GB, above {self.a.max_gb:g} GB: shed -> check {victim}", flush=True)

    def gone(self, wait):
        t0 = time.time()
        while self.pid and rc.alive(self.pid):
            if time.time() - t0 > wait: return False
            time.sleep(0.2)
        return True

    def end(self, why, grace):
        """Shuts the server down; kills it only if it is still there `grace` seconds later."""
        self.stopped = why
        print(f"shutting the server down: {why}", flush=True)
        ctl(self.a, "shutdown", timeout=max(grace, 5))
        clean = self.gone(grace)
        supervised = self.ours and self.a.supervisor and self.p is not None
        # Told to stop, the supervisor stops its server and starts no other; a clean shutdown has ended it already.
        if supervised and self.p.poll() is None: self.p.terminate()
        if not clean and not self.gone(2 if supervised else 0):
            self.killed = why
            try: os.kill(self.pid, signal.SIGKILL)
            except Exception: pass

    def close(self):
        self.stop = True
        if self.ours and not self.a.keep_server and self.p and self.p.poll() is None:
            ctl(self.a, "shutdown")
            try: self.p.wait(timeout=30)
            except Exception:
                self.p.terminate()
                try: self.p.wait(timeout=10)
                except Exception: self.p.kill()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("run")
    ap.add_argument("--client", default=f"{rc.LTS}/leanfast/bin/leanfast")
    ap.add_argument("--server", default=f"{rc.LTS}/leanfast/bin/leanfastd")
    ap.add_argument("--config", default=f"{rc.LTS}/leanfast/leanfast.json")
    ap.add_argument("--passes", type=int, default=2)
    ap.add_argument("--jobs", type=int, default=4)
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--supervisor", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "leanfastd-run.sh"))
    ap.add_argument("--max-gb", type=float, default=12)
    ap.add_argument("--max-gb-grace", type=float, default=20)
    ap.add_argument("--shed-every", type=float, default=5)
    ap.add_argument("--wait", type=float, default=1800)
    ap.add_argument("--keep-server", action="store_true")
    ap.add_argument("--client-wait", type=float, default=60)
    a = ap.parse_args()
    root = a.run if os.path.isabs(a.run) else next((f"{d}/{a.run}" for d in rc.REPLAYS if os.path.isdir(f"{d}/{a.run}")), None)
    if not root or not os.path.isfile(f"{root}/results.jsonl"): sys.exit(f"no stock run {a.run}")
    root = root.rstrip("/")
    rows = [json.loads(l) for l in open(f"{root}/results.jsonl")]
    rows = [r for r in rows if r.get("timed") and not r.get("killed") and r.get("rc") in (0, 1)]
    rows.sort(key=lambda r: r["idx"])
    if a.limit: rows = rows[:a.limit]
    ev = rc.load_events({r["id"] for r in rows})
    rows = [r for r in rows if r["id"] in ev]
    run_id = time.strftime("%Y%m%d-%H%M%S") + "-clientcheck"
    a.out = f"{OUT}/{run_id}"; os.makedirs(a.out, exist_ok=True)
    b = rc.take_budget(run_id, a.wait)
    try: srv = Server(a)
    except BaseException: rc.release_budget(b); raise
    res = []; lock = threading.Lock(); t_all = time.time(); walls = {}

    def one(ps, r):
        e = ev[r["id"]]
        d = f"{root}/e{r['idx']:05d}"
        f = f"{d}/{os.path.basename(r['file'])}"
        env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": rc.HOME, "TMPDIR": os.environ.get("TMPDIR", "/tmp")}
        env.update({k: v for k, v in e["env"].items() if k.startswith("LEAN")})
        lp = e["env"].get("LEAN_PATH", "")
        if os.path.isdir(f"{d}/overlay"): lp = f"{d}/overlay" + (":" + lp if lp else "")
        if lp: env["LEAN_PATH"] = lp
        env["LEANFAST_CONFIG"] = a.config
        env["LEANFAST_WAIT_MS"] = str(int(a.client_wait * 1000))
        t0 = time.time()
        while rc.level() in ("high", "critical", "stale"):
            if time.time() - t0 > a.wait: return {"pass": ps, "idx": r["idx"], "status": "machine busy; skipped"}
            time.sleep(5)
        want = open(f"{d}/output.txt", "rb").read()
        limit = max(120.0, 4 * r["service_s"])
        t0 = time.time()
        try:
            p = subprocess.run([a.client, f], cwd=e["cwd"], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                               timeout=limit, preexec_fn=lambda: os.nice(10))
            got, code = p.stdout, p.returncode
        except subprocess.TimeoutExpired as x:
            got, code = (x.stdout or b""), -1
        dt = time.time() - t0
        row = {"pass": ps, "idx": r["idx"], "file": r["file"], "stock_s": r["service_s"], "fast_s": round(dt, 3),
               "stock_rc": r["rc"], "rc": code, "peak_gb": round(srv.peak, 2)}
        if code == -1: row["status"] = f"timeout {limit:.0f} s"
        elif code != 0 and (m := NO_VERDICT.search(got)):
            row["status"] = m.group(1).decode("utf8", "replace").strip()[:120]
        else:
            same = got == want and code == r["rc"]
            row["status"] = "same" if same else "DIFF"
            if not same:
                with open(f"{a.out}/p{ps}-e{r['idx']:05d}.fast.txt", "wb") as fh: fh.write(got)
                with open(f"{a.out}/p{ps}-e{r['idx']:05d}.stock.txt", "wb") as fh: fh.write(want)
        with lock:
            res.append(row)
            with open(f"{a.out}/results.jsonl", "a") as fh: fh.write(json.dumps(row) + "\n")
            print(f"p{ps} e{r['idx']:05d} {row['status']:<10} stock {r['service_s']:7.2f} s  fast {dt:7.3f} s  rc {code} "
                  f"{os.path.basename(r['file'])}", flush=True)
        return row

    try:
        for ps in range(1, a.passes + 1):
            t0 = time.time()
            with ThreadPoolExecutor(max_workers=a.jobs) as ex:
                list(ex.map(lambda r: one(ps, r), rows))
            walls[ps] = time.time() - t0
            st = status(a)
            if st:
                print(json.dumps({"pass": ps, "server": {k: st.get(k) for k in ("healthy", "lost_threads", "counters", "cache", "memory", "restarts")}}))
    finally:
        srv.close(); rc.release_budget(b)
    for ps in range(1, a.passes + 1):
        rs = [x for x in res if x["pass"] == ps]
        n = lambda s: sum(x["status"] == s for x in rs)
        print(json.dumps({"pass": ps, "checks": len(rs), "same": n("same"), "diff": n("DIFF"),
                          "no_verdict": sum(x["status"].startswith("no verdict") for x in rs),
                          "other": len(rs) - n("same") - n("DIFF"),
                          "stock_sum_s": round(sum(x.get("stock_s", 0) for x in rs), 1),
                          "fast_sum_s": round(sum(x.get("fast_s", 0) for x in rs), 1),
                          "fast_wall_s": round(walls.get(ps, 0), 1), "jobs": a.jobs,
                          "server_peak_gb": round(srv.peak, 2), "server_restarts": srv.restarts, "server_sheds": srv.sheds,
                          "server_stopped": srv.stopped, "server_killed": srv.killed}))
    print("results:", a.out, "wall", round(time.time() - t_all, 1), "s")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    main()
