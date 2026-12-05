#!/usr/bin/env python3
"""Check the engine against a finished stock replay run, on the real files, with the real Mathlib.

    realcheck.py RUN [--engine PATH] [--store DIR|-] [--passes 2] [--limit N] [--max-gb 8] [--threads 4] [--static-path]

RUN is a stock run directory: a path, or a name under ~/lefttosolve/leanfast/replay/ or
~/lefttosolve/scratch/lean-replay/ (results.jsonl, eNNNNN/<file>, eNNNNN/output.txt, eNNNNN/overlay). For every timed entry that stock finished, in recorded order, the same file is
sent to one `lfengine serve` process with the entry's cwd and LEAN_PATH, and output and exit code are compared with
what stock printed. Entries are grouped by import set; each group is run --passes times in a row in one
engine process (pass 1: first sight of each file, pass 2: everything already seen).
Unless --share-process is given, each group gets a fresh engine process:
until the engine shares module files between import sets, a second set in one process copies the whole library
into private memory. The first check of a group is marked cold (it pays for loading the library).
--static-path is for an engine without the per-check `leanPath` request field: the engine process gets the
recorded LEAN_PATH in its environment and entries that need an overlay directory are skipped.

Machine rules (same envelope as the benchmark harness; this script is a guest in it):
  - one engine process, niced 10, LEAN_NUM_THREADS=--threads, killed above --max-gb of resident memory;
  - nothing is started while ~/lefttosolve/leanfast/budget.json has a live owner (a timed run is in progress);
    this script takes the owner slot itself while it runs and releases it at the end;
  - nothing is started while capacity.json says high or critical, or is stale; critical kills the engine.
Writes only under ~/lefttosolve/scratch/leanfast-realcheck/ and the store directory. Python 3.9 stdlib.
"""
import argparse, json, os, signal, subprocess, sys, threading, time

HOME = os.path.expanduser("~")
LTS = f"{HOME}/lefttosolve"
REPLAYS = [f"{LTS}/leanfast/replay", f"{LTS}/scratch/lean-replay"]
TRACE = f"{LTS}/scratch/lean-trace"
BUDGET = f"{LTS}/leanfast/budget.json"
CAP = f"{LTS}/open-math-agents/.oma/capacity.json"
OUT = f"{LTS}/scratch/leanfast-realcheck"
TOOLCHAIN = f"{HOME}/.elan/toolchains/leanprover--lean4---v4.33.1"
MARK = b"\x1eLF "


def rjson(p, d=None):
    try:
        with open(p) as f: return json.load(f)
    except Exception: return d


def level():
    c = rjson(CAP)
    if not c or time.time() - float(c.get("ts", 0)) > 120: return "stale"
    return c.get("level") or "high"


def alive(pid):
    try: os.kill(pid, 0); return True
    except ProcessLookupError: return False
    except PermissionError: return True


def write_budget(b):
    tmp = BUDGET + f".tmp{os.getpid()}"
    with open(tmp, "w") as f: json.dump(b, f, indent=1)
    os.replace(tmp, BUDGET)


def take_budget(run_id, wait_s):
    t0 = time.time()
    while True:
        b = rjson(BUDGET, {}) or {}
        o = b.get("owner") or {}
        if not (o.get("pid") and alive(int(o["pid"])) and int(o["pid"]) != os.getpid()): break
        if time.time() - t0 > wait_s: sys.exit(f"budget.json is held by {o}; gave up after {wait_s} s")
        time.sleep(10)
    b.setdefault("cpu_cores", 5.4); b.setdefault("mem_gb", 14)
    b["owner"] = {"pid": os.getpid(), "who": "leanfast-realcheck", "run": run_id, "since": int(time.time())}
    b["running"] = {"arm": "realcheck", "jobs": 1}
    write_budget(b); return b


def release_budget(b):
    cur = rjson(BUDGET, {}) or {}
    if (cur.get("owner") or {}).get("pid") == os.getpid():
        cur["owner"] = None; cur["running"] = {}; write_budget(cur)


try:   # the recorder's libproc helper: phys_footprint, the figure the benchmark harness budgets (read-only use)
    sys.path.insert(0, f"{LTS}/leantrace")
    import leantrace as _lt
except Exception:
    _lt = None


def rss_gb(pid):
    """Memory charged to the process: phys_footprint (private, dirty), not resident mapped library files."""
    if _lt is not None:
        try:
            ru = _lt.rusage(pid)
            if ru: return int(ru.phys_footprint) / (1 << 30)
        except Exception: pass
    try: return int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)]).split()[0]) / (1 << 20)
    except Exception: return 0.0


def header_key(f, d):
    """What decides the imported environment, seen from outside: the file's header lines and the overlay's
    content. Entries with different keys are run in separate engine processes (see --share-process)."""
    import hashlib
    h = hashlib.sha256()
    try:
        with open(f, errors="replace") as fh:
            for ln in fh:
                t = ln.strip()
                if t.startswith("import ") or t.startswith("public import ") or t in ("module", "prelude"): h.update(t.encode() + b"\n")
                elif t and not t.startswith("--") and not t.startswith("/-") and not t.startswith("#lang"): break
    except Exception: pass
    ov = f"{d}/overlay"
    for r, _, fs in sorted(os.walk(ov)):
        for n in sorted(fs):
            p = os.path.join(r, n)
            h.update(os.path.relpath(p, ov).encode())
            with open(p, "rb") as fh: h.update(hashlib.sha256(fh.read()).digest())
    return h.hexdigest()[:16]


class Engine:
    def __init__(self, a):
        self.a = a; self.p = None; self.peak = 0.0; self.killed = None; self.stop = False
        threading.Thread(target=self.watch, daemon=True).start()

    def spawn(self):
        env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": HOME, "LEANFAST_SYSROOT": TOOLCHAIN,
               "LEAN_NUM_THREADS": str(self.a.threads), "TMPDIR": os.environ.get("TMPDIR", "/tmp")}
        if self.a.static_path: env["LEAN_PATH"] = self.a.static_path
        self.killed = None
        self.p = subprocess.Popen([self.a.engine, "serve", self.a.store], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=open(f"{self.a.out}/engine.err", "ab"), env=env, cwd=self.a.out,
                                  preexec_fn=lambda: os.nice(10))

    def watch(self):
        while not self.stop:
            time.sleep(0.5)
            p = self.p
            if not p or p.poll() is not None: continue
            g = rss_gb(p.pid); self.peak = max(self.peak, g)
            lv = level()
            if g > self.a.max_gb: self.killed = f"memory {g:.1f} GB"; p.kill()
            elif lv == "critical": self.killed = "reaper critical"; p.kill()

    def check(self, req, timeout):
        if not self.p or self.p.poll() is not None: self.spawn()
        p = self.p
        timer = threading.Timer(timeout, lambda: (setattr(self, "killed", f"timeout {timeout:.0f} s"), p.kill()))
        timer.start()
        try:
            p.stdin.write((json.dumps(req) + "\n").encode()); p.stdin.flush()
            while True:
                ln = p.stdout.readline()
                if not ln: return None
                if ln.startswith(MARK): return json.loads(ln[len(MARK):])
        except (BrokenPipeError, OSError): return None
        finally: timer.cancel()

    def restart(self):
        if self.p and self.p.poll() is None:
            try: self.p.stdin.close(); self.p.wait(timeout=20)
            except Exception: self.p.kill()
        self.p = None

    def close(self):
        self.stop = True
        if self.p and self.p.poll() is None:
            try: self.p.stdin.close(); self.p.wait(timeout=20)
            except Exception: self.p.kill()


def load_events(ids):
    ev = {}
    for n in sorted(os.listdir(TRACE)):
        if n.startswith("events-") and n.endswith(".jsonl"):
            with open(f"{TRACE}/{n}") as fh:
                for ln in fh:
                    try: e = json.loads(ln)
                    except Exception: continue
                    if e.get("id") in ids: ev[e["id"]] = e
    return ev


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("run")
    ap.add_argument("--engine", default=f"{LTS}/leanfast/bin/lfengine")
    ap.add_argument("--store", default="-")
    ap.add_argument("--passes", type=int, default=2)
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--max-gb", type=float, default=8)
    ap.add_argument("--threads", type=int, default=4)
    ap.add_argument("--static-path", action="store_true")
    ap.add_argument("--share-process", action="store_true",
                    help="keep one engine process across different import sets (only once the engine shares module "
                         "files between headers; without that a second import set copies the whole library privately)")
    ap.add_argument("--wait", type=float, default=1800, help="seconds to wait for the budget slot / a calm machine")
    a = ap.parse_args()
    root = a.run if os.path.isabs(a.run) else next((f"{d}/{a.run}" for d in REPLAYS if os.path.isdir(f"{d}/{a.run}")), None)
    if not root or not os.path.isfile(f"{root}/results.jsonl"): sys.exit(f"no stock run {a.run}")
    root = root.rstrip("/")
    rows = [json.loads(l) for l in open(f"{root}/results.jsonl")]
    rows = [r for r in rows if r.get("timed") and not r.get("killed") and r.get("rc") in (0, 1)]
    rows.sort(key=lambda r: r["idx"])
    if a.limit: rows = rows[:a.limit]
    ev = load_events({r["id"] for r in rows})
    if a.static_path:
        rows = [r for r in rows if r["id"] in ev and not os.path.isdir(f"{root}/e{r['idx']:05d}/overlay")]
        a.static_path = ev[rows[0]["id"]]["env"].get("LEAN_PATH", "") if rows else ""
        rows = [r for r in rows if ev[r["id"]]["env"].get("LEAN_PATH", "") == a.static_path]
    # group entries by import set, groups in order of first appearance, recorded order inside a group
    keys = {r["idx"]: header_key(f"{root}/e{r['idx']:05d}/{os.path.basename(r['file'])}", f"{root}/e{r['idx']:05d}") for r in rows}
    first = {}
    for r in rows: first.setdefault(keys[r["idx"]], r["idx"])
    rows.sort(key=lambda r: (first[keys[r["idx"]]], r["idx"]))
    run_id = time.strftime("%Y%m%d-%H%M%S") + "-realcheck"
    a.out = f"{OUT}/{run_id}"; os.makedirs(a.out, exist_ok=True)
    if a.store != "-": os.makedirs(a.store, exist_ok=True)
    b = take_budget(run_id, a.wait)
    eng = Engine(a)
    res = []; t_all = time.time()
    try:
        groups = []
        for r in rows:
            if groups and keys[groups[-1][0]["idx"]] == keys[r["idx"]]: groups[-1].append(r)
            else: groups.append([r])
        for g in groups:
          if not a.share_process: eng.restart()
          for ps in range(1, a.passes + 1):
            cur = keys[g[0]["idx"]]
            for r in g:
                e = ev.get(r["id"])
                if not e: continue
                cold = eng.p is None or eng.p.poll() is not None
                d = f"{root}/e{r['idx']:05d}"
                f = f"{d}/{os.path.basename(r['file'])}"
                lp = e["env"].get("LEAN_PATH", "")
                if os.path.isdir(f"{d}/overlay"): lp = f"{d}/overlay" + (":" + lp if lp else "")
                t0 = time.time()
                while level() in ("high", "critical", "stale"):
                    if time.time() - t0 > a.wait: raise SystemExit("machine busy (capacity.json high/stale); gave up")
                    time.sleep(5)
                want = open(f"{d}/output.txt", "rb").read().decode("utf8", "replace")
                t0 = time.time()
                req = {"file": f, "name": f, "cwd": e["cwd"]}
                if not a.static_path: req["leanPath"] = lp
                rep = eng.check(req, max(120.0, 4 * r["service_s"]))
                dt = time.time() - t0
                row = {"pass": ps, "idx": r["idx"], "file": r["file"], "stock_s": r["service_s"], "fast_s": round(dt, 3),
                       "stock_rc": r["rc"], "peak_gb": round(eng.peak, 2), "cold": cold, "header": cur}
                if rep is None: row["status"] = f"engine died ({eng.killed})"
                elif "decline" in rep: row["status"] = "declined: " + str(rep["decline"])[:200]; row["stats"] = rep.get("stats")
                else:
                    same = rep["out"] == want and rep["code"] == r["rc"]
                    row["status"] = "same" if same else "DIFF"; row["rc"] = rep["code"]; row["stats"] = rep.get("stats")
                    if not same:
                        with open(f"{a.out}/p{ps}-e{r['idx']:05d}.fast.txt", "w") as fh: fh.write(rep["out"])
                        with open(f"{a.out}/p{ps}-e{r['idx']:05d}.stock.txt", "w") as fh: fh.write(want)
                res.append(row)
                with open(f"{a.out}/results.jsonl", "a") as fh: fh.write(json.dumps(row) + "\n")
                print(f"p{ps} e{r['idx']:05d} {row['status']:<10} stock {r['service_s']:7.2f} s  fast {dt:7.3f} s  "
                      f"{'cold' if cold else 'warm'} {cur[:6]} {os.path.basename(r['file'])}", flush=True)
    finally:
        eng.close(); release_budget(b)
    for ps in range(1, a.passes + 1):
        rs = [x for x in res if x["pass"] == ps]
        ok = [x for x in rs if x["status"] == "same"]
        print(json.dumps({"pass": ps, "checks": len(rs), "same": len(ok), "diff": sum(x["status"] == "DIFF" for x in rs),
                          "other": len(rs) - len(ok) - sum(x["status"] == "DIFF" for x in rs),
                          "stock_s": round(sum(x["stock_s"] for x in rs), 1), "fast_s": round(sum(x["fast_s"] for x in rs), 1),
                          "cold_checks": sum(bool(x["cold"]) for x in rs),
                          "fast_warm_s": round(sum(x["fast_s"] for x in rs if not x["cold"]), 1),
                          "stock_warm_s": round(sum(x["stock_s"] for x in rs if not x["cold"]), 1),
                          "peak_gb": max([x["peak_gb"] for x in rs] or [0])}))
    print("results:", a.out, "wall", round(time.time() - t_all, 1), "s")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    main()
