#!/usr/bin/env python3
"""Verdict on a runtime archive for LF_STATIC_LEAN=1: is it equivalent to the dynamic build, and how fast.

  embed/runtime/verdict.py ARCHIVE [--out DIR] [--only STEPS] [--skip STEPS] [--reruns N] [--jobs N]

Needs LEAN_SYSROOT (Lean v4.33.1), LEAN4_SRC (a lean4 checkout: its tests/elab are the corpus) and
cargo on PATH; lean/build must hold this tree's engine objects (lean/build.sh). Builds lfembed and
leanfastd twice from this tree: dynamic (the default target dirs) and static against ARCHIVE
(OUT/target-*), then runs, with logs under OUT/logs and the results in OUT/verdict.json:

  symbols    what ARCHIVE exports: the task-check tag (required), the task counters, the A2 marking
  stress     stress/run.sh ARCHIVE 16 20000: checksums of stock, patched, patched-locked must agree
  unit       test/run.sh ARCHIVE (lean_mark_persistent_local), when ARCHIVE has that symbol
  equiv      every file of verdict-files.txt (142 files of tests/elab) through `lfembed check`, dynamic
             and static, one process per file
  heartbeat  heartbeats.lean (heartbeat counts around commands that spawn, map and wait on tasks)
             through stock, dynamic and static, 3 runs each; every count that stock gives the same in
             its 3 runs must be equal in all 9
  server     the first 60 files through leanfastd (dynamic, then static) and the client, 4 at a time
  index      16 checks at once over 4 headers, half with exact?/apply?/rw? (test_index_stress's mix)
             through `lfembed serve`, 2 rounds, on both builds: output = stock and indexReruns 0
  tests      tests/test_index_kill.py, test_header_lock.py, test_crash.py, test_overflow.py and
             test_stall.py (those present) with LF_EMBED, LF_SERVER = the static builds
  --base B   compare with static builds against archive B instead of the dynamic builds

This container is loaded, so a difference is not called before it repeats: a file whose dynamic and
static outputs differ is run --reruns more times on both builds, and it is a difference only when no
static output ever equals a dynamic one (otherwise "unstable", listed). A test that fails is run
again up to --reruns times; one that never passes on static is then run on dynamic: failing there too
it is "fails on both" (not the archive's), else a failure. Timings are printed, never judged: the
speed row gives static/dynamic ratios for the reader.
"""
import argparse, hashlib, json, os, re, shutil, signal, subprocess, sys, tempfile, time
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "../.."))
sys.path.insert(0, os.path.join(REPO, "tests"))
sys.path.insert(0, os.path.join(REPO, "embed/exp"))
STEPS = ["symbols", "stress", "unit", "equiv", "heartbeat", "server", "index", "tests"]


def sh(cmd, log=None, cwd=None, env=None, timeout=None, check=False):
    t = time.time()
    p = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, timeout=timeout, stdin=subprocess.DEVNULL)
    if log:
        with open(log, "ab") as f:
            f.write(b"$ " + " ".join(cmd).encode() + b"\n" + p.stdout + p.stderr + b"\n")
    if check and p.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd[:3])}... exited {p.returncode}; see {log}")
    return p, time.time() - t


class Verdict:
    def __init__(self, a):
        self.a = a
        self.T = os.environ.get("LEAN_SYSROOT") or sys.exit("set LEAN_SYSROOT to the Lean v4.33.1 toolchain")
        src = os.environ.get("LEAN4_SRC") or sys.exit("set LEAN4_SRC to a lean4 checkout (its tests/elab)")
        self.elab = os.path.join(src, "tests/elab")
        self.archive = os.path.abspath(a.archive)
        self.sha = hashlib.sha256(open(self.archive, "rb").read()).hexdigest()
        self.out = os.path.abspath(a.out or os.path.join(tempfile.gettempdir(), "lfverdict-" + self.sha[:12]))
        self.logs = os.path.join(self.out, "logs")
        os.makedirs(self.logs, exist_ok=True)
        self.env = dict(os.environ, LEAN_SYSROOT=self.T, LEANFAST_SYSROOT=self.T,
                        LF_ENGINE_OBJ_DIR=os.path.join(REPO, "lean/build"))
        self.base = os.path.abspath(a.base) if a.base else None
        self.L = "base" if self.base else "dynamic"   # what the static build is compared with
        self.rows = []      # (step, verdict, detail)
        self.results = {"archive": self.archive, "sha256": self.sha}
        if self.base:
            self.results["base"] = self.base
            self.results["base_sha256"] = hashlib.sha256(open(self.base, "rb").read()).hexdigest()
        self.files = [l.strip() for l in open(os.path.join(HERE, "verdict-files.txt")) if l.strip() and not l.startswith("#")]
        if a.files:
            self.files = self.files[:a.files]  # a smoke run of the script itself; not a verdict

    def row(self, step, verdict, detail):
        self.rows.append((step, verdict, detail))
        print(f"[{step}] {verdict}: {detail}", flush=True)

    def log(self, name):
        return os.path.join(self.logs, name)

    # builds -------------------------------------------------------------------------------------
    def build(self):
        j = str(self.a.jobs)
        cargo = lambda d, tdir, static, extra: sh(
            ["nice", "-n", "10", "cargo", "build", "--release", "--locked", "-j", j, *extra], log=self.log("build.log"),
            cwd=os.path.join(REPO, d), check=True,
            env=dict(self.env, CARGO_TARGET_DIR=tdir,
                     **({"LF_STATIC_LEAN": "1", "LF_LEANRT_ARCHIVE": static} if static else {})))
        print(f"building ({self.L} and static lfembed and leanfastd, the client) ...", flush=True)
        t = time.time()
        if self.base:
            ed, hd = os.path.join(self.out, "target-embed-base"), os.path.join(self.out, "target-host-base")
        else:
            ed, hd = os.path.join(REPO, "embed/target"), os.path.join(REPO, "host/target")
        cargo("embed", ed, self.base, ["--bin", "lfembed"])
        split = open(self.log("build.log"), "rb").read()
        cargo("embed", os.path.join(self.out, "target-embed"), self.archive, ["--bin", "lfembed"])
        split = open(self.log("build.log"), "rb").read()[len(split):]
        cargo("host", hd, self.base, [])
        cargo("host", os.path.join(self.out, "target-host"), self.archive, [])
        cargo("rust", os.path.join(REPO, "rust/target"), False, ["--bin", "leanfast"])
        m = re.findall(rb"runtime archive [^\n]*", split)
        self.split = m[-1].decode(errors="replace") if m else "(no split line: lfembed was not relinked; remove OUT/target-embed)"
        self.bin = {"dyn": os.path.join(ed, "release/lfembed"), "sta": os.path.join(self.out, "target-embed/release/lfembed")}
        self.srv = {"dyn": os.path.join(hd, "release/leanfastd"), "sta": os.path.join(self.out, "target-host/release/leanfastd")}
        self.client = os.path.join(REPO, "rust/target/release/leanfast")
        for k in (("sta", "dyn") if self.base else ("sta",)):
            for b in (self.bin[k], self.srv[k]):
                d = subprocess.run(["readelf", "-d", b], capture_output=True, text=True).stdout
                if "libleanshared" in d:
                    raise RuntimeError(f"{b} still loads libleanshared: not a static build")
        print(f"built in {time.time() - t:.0f} s; {self.split}", flush=True)
        self.row("link", "info", self.split)

    # steps --------------------------------------------------------------------------------------
    def symbols(self):
        nm = subprocess.run(["nm", "-g", "--defined-only", self.archive], capture_output=True, text=True).stdout
        defined = set(re.findall(r"^[0-9a-f]+ [A-Z] (\S+)$", nm, re.M))
        want = {"lean_task_check_set": True, "lean_task_free_stats_names": False, "lean_mark_persistent_local": False}
        have = {s: s in defined for s in want}
        self.results["symbols"] = have
        self.has_mark_local = have["lean_mark_persistent_local"]
        missing = [s for s, req in want.items() if req and not have[s]]
        self.row("symbols", "FAIL" if missing else "PASS",
                 ", ".join(f"{s} {'yes' if v else 'no'}" for s, v in have.items()) +
                 (f" (required: {', '.join(missing)})" if missing else ""))

    def stress(self):
        p, secs = sh(["nice", "-n", "10", os.path.join(HERE, "stress/run.sh"), self.archive, "16", "20000"],
                     log=self.log("stress.log"), env=self.env, timeout=7200)
        out = p.stdout.decode(errors="replace")
        times = {}
        for label, t in re.findall(r"^(\S+)\s+checksum \d+\s+([\d.]+)s$", out, re.M):
            times.setdefault(label, []).append(float(t))
        med = {k: sorted(v)[len(v) // 2] for k, v in times.items()}
        self.results["stress"] = {"code": p.returncode, "median_s": med}
        ratio = lambda a, b: f"{med[a] / med[b]:.2f}" if a in med and b in med and med[b] else "?"
        self.speed = getattr(self, "speed", {})
        self.speed["stress patched/stock"] = ratio("patched", "stock")
        self.speed["pure patched/stock"] = ratio("pure-patched", "pure-stock")
        ok = p.returncode == 0 and "all checksums equal" in out
        self.row("stress", "PASS" if ok else "FAIL",
                 ("checksums equal" if ok else "CHECKSUMS DIFFER or run failed, see logs/stress.log") +
                 f"; median s stock {med.get('stock')}, patched {med.get('patched')}, locked {med.get('patched-locked')}"
                 f"; pure stock {med.get('pure-stock')}, patched {med.get('pure-patched')}")

    def unit(self):
        if not self.has_mark_local:
            self.row("unit", "n/a", "no lean_mark_persistent_local in the archive")
            return
        p, _ = sh([os.path.join(HERE, "test/run.sh"), self.archive], log=self.log("unit.log"), env=self.env, timeout=1800)
        out = p.stdout.decode(errors="replace")
        self.row("unit", "PASS" if p.returncode == 0 else "FAIL",
                 f"mark_local: {out.count('ok   ')} checks ok, {out.count('FAIL ')} failed")

    def check(self, b, f, cwd):
        p, secs = sh(["nice", "-n", "10", b, "check", "-", f], cwd=cwd, env=self.env, timeout=600)
        return (p.stdout, p.returncode), secs

    def equiv(self):
        from lfharness import stock
        same, diffs, unstable, st_dyn, st_sta = 0, [], [], 0, 0
        static_only = []
        td = ts = 0.0
        with open(self.log("equiv.log"), "w") as lg:
            for i, f in enumerate(self.files):
                d, sd = self.check(self.bin["dyn"], f, self.elab)
                s, ss = self.check(self.bin["sta"], f, self.elab)
                td += sd; ts += ss
                if d != s:
                    dset, sset = {d}, {s}
                    for _ in range(self.a.reruns):
                        dset.add(self.check(self.bin["dyn"], f, self.elab)[0])
                        sset.add(self.check(self.bin["sta"], f, self.elab)[0])
                        if dset & sset:
                            break
                    (unstable if dset & sset else diffs).append(f)
                else:
                    same += 1
                exp = stock(f, self.elab)
                eq = lambda r: r[1] != 3 and r[0].decode("utf-8", "surrogateescape") == exp["out"] and r[1] == exp["code"]
                st_dyn += eq(d); st_sta += eq(s)
                if eq(d) and not eq(s) and f not in unstable:
                    static_only.append(f)
                lg.write(f"{f} dyn {d[1]} {sd:.2f}s static {s[1]} {ss:.2f}s {'same' if d == s else 'DIFF'}\n"); lg.flush()
                print(f"  equiv {i + 1}/{len(self.files)} {f} {'same' if d == s else 'differs'}", flush=True)
        n = len(self.files)
        self.results["equiv"] = {"files": n, "same": same, "diffs": diffs, "unstable": unstable, "dyn_eq_stock": st_dyn,
                                 "static_eq_stock": st_sta, "static_only_ne_stock": static_only, "secs_dyn": td, "secs_static": ts}
        self.speed = getattr(self, "speed", {})
        self.speed[f"equiv static/{self.L}"] = f"{ts / td:.2f}" if td else "?"
        verdict = "FAIL" if diffs else "PASS"
        self.row("equiv", verdict,
                 f"{same}/{n} same at once; {len(unstable)} unstable {unstable or ''}; {len(diffs)} differ {diffs or ''}; "
                 f"= stock: {self.L} {st_dyn}, static {st_sta}; total s {self.L} {td:.0f}, static {ts:.0f}")

    def heartbeat(self):
        w = os.path.join(self.out, "hb")
        os.makedirs(w, exist_ok=True)
        shutil.copy(os.path.join(HERE, "heartbeats.lean"), os.path.join(w, "heartbeats.lean"))
        pat = re.compile(rb"heartbeats (\d+)")
        mask = lambda o: pat.sub(b"heartbeats N", o)
        runs = {"stock": [], "dyn": [], "sta": []}
        outs = {"stock": set(), "dyn": set(), "sta": set()}
        for _ in range(3):
            p, _ = sh(["nice", "-n", "10", os.path.join(self.T, "bin/lean"), "heartbeats.lean"], cwd=w, env=self.env, timeout=600)
            runs["stock"].append([int(x) for x in pat.findall(p.stdout)]); outs["stock"].add(mask(p.stdout))
            for k in ("dyn", "sta"):
                (o, code), _ = self.check(self.bin[k], "heartbeats.lean", w)
                runs[k].append([int(x) for x in pat.findall(o)]); outs[k].add(mask(o))
        n = len(runs["stock"][0])
        stable = [i for i in range(n) if len({r[i] for r in runs["stock"] if len(r) == n}) == 1]
        bad = []
        for k in ("dyn", "sta"):
            for r in runs[k]:
                if len(r) != n:
                    bad.append(f"{k}: {len(r)} counts, stock {n}")
                    continue
                bad += [f"{k} #{i + 1}: {r[i]} (stock {runs['stock'][0][i]})" for i in stable if r[i] != runs["stock"][0][i]]
        if not (outs["sta"] <= outs["stock"] | outs["dyn"]):
            bad.append("static output (counts masked) differs")
        # The maxHeartbeats boundary of decide_spec's heartbeats-boundary scenario, swept: maxHeartbeats N
        # allows N * 1000 small allocations, so the first N that passes must be the same everywhere.
        bound = {}
        for k in ("stock", "dyn", "sta"):
            first = None
            for N in range(852, 862):
                f = f"boundary{N}.lean"
                open(os.path.join(w, f), "w").write(f"set_option maxHeartbeats {N}\n"
                    "theorem hb : ∀ a < 20, ∀ b < 20, (a * b) % 7 = (b * a) % 7 := by decide\n")
                if k == "stock":
                    p, _ = sh(["nice", "-n", "10", os.path.join(self.T, "bin/lean"), f], cwd=w, env=self.env, timeout=600)
                    code = p.returncode
                else:
                    (_, code), _ = self.check(self.bin[k], f, w)
                if code == 0:
                    first = N
                    break
            bound[k] = first
        if len(set(bound.values())) != 1:
            bad.append(f"maxHeartbeats boundary (first N that passes): stock {bound['stock']}, {self.L} {bound['dyn']}, static {bound['sta']}")
        self.results["heartbeat"] = {"runs": runs, "stable": stable, "bad": bad, "boundary": bound}
        unst = [i + 1 for i in range(n) if i not in stable]
        exact = runs["stock"][0][-2:] if n >= 2 else []
        self.row("heartbeat", "FAIL" if bad else "PASS",
                 (f"{len(stable)}/{n} counts stable on stock, all equal on {self.L} and static (decide boundary scenarios: "
                  f"{exact} allocations); maxHeartbeats boundary {bound['stock']} on all three" if not bad else "; ".join(bad[:6]))
                 + (f"; unstable on stock itself (sync map runs where the task finishes): #{unst}" if unst else ""))

    def sock(self, k):
        if not hasattr(self, "sockdir"):
            self.sockdir = tempfile.mkdtemp(prefix="lfv-")  # a socket path must be short (SUN_LEN)
        return os.path.join(self.sockdir, f"{k}.sock")

    def serve(self, k, files, stats=False):
        d = os.path.join(self.out, f"srv-{k}")
        shutil.rmtree(d, ignore_errors=True)
        os.makedirs(os.path.join(d, "spool"))
        cfg = {
            "socket": self.sock(k), "socket_mode": "600", "spool": f"{d}/spool", "transport": "auto",
            "store": f"{d}/store", "store_cap_gb": 100, "store_floor_gb": 5, "store_max_age_days": 7, "capacity_file": None,
            "stock_lean": os.path.join(self.T, "bin/lean"), "toolchain_id": "lean-4.33.1-819816b2",
            "deps_fingerprint": "verdict", "static_roots": ["**/.lake/packages/*/.lake/build/lib/lean"],
            "deps_by_content": True, "engine": "embedded", "concurrency": 4, "thread_budget": 8, "warm_headers": 6,
            "memory_soft_gb": 24, "memory_hard_gb": 32, "memory_abort_gb": 40, "memory_release_wait_s": 2,
            "memory_victim_answer": "retry", "memory_check_gb": 3, "memory_kill_wait_s": 1, "memory_drain_s": 20,
            "memory_idle_exit_s": 1, "memory_idle_restart_gb": 12, "quarantine_hours": 24, "client_wait_s": 600,
            "watchdog_period_s": 5, "watchdog_probe_timeout_ms": 2000, "watchdog_probe_failures": 3,
            "watchdog_import_s": 300, "watchdog_abandoned_threads": 3, "watchdog_canary_idle_s": 300,
            "watchdog_canary_timeout_s": 60, "niceness": 10, "audit_fraction": 0,
        }
        json.dump(cfg, open(f"{d}/cfg.json", "w"), indent=1)
        env = dict(self.env, **({"LEANFAST_TASK_STATS": "1"} if stats else {}))
        logf = open(f"{d}/server.log", "wb")
        srv = subprocess.Popen(["nice", "-n", "10", self.srv[k], "serve", "--config", f"{d}/cfg.json"], stdout=logf,
                               stderr=subprocess.STDOUT, env=env, stdin=subprocess.DEVNULL)
        try:
            for _ in range(300):
                if os.path.exists(cfg["socket"]):
                    break
                if srv.poll() is not None:
                    raise RuntimeError(f"leanfastd ({k}) exited {srv.returncode}; see {d}/server.log")
                time.sleep(0.2)
            cenv = dict(self.env, LEANFAST_SOCKET=cfg["socket"])

            def one(f):
                p = subprocess.run([self.client, f], cwd=self.elab, env=cenv, capture_output=True, stdin=subprocess.DEVNULL,
                                   timeout=1200)
                return f, (p.stdout, p.returncode)
            t = time.time()
            with ThreadPoolExecutor(4) as ex:
                res = dict(ex.map(one, files))
            wall = time.time() - t
            st = open(f"/proc/{srv.pid}/status").read()
            self.rss = getattr(self, "rss", {})
            self.rss[k] = {f: int(re.search(rf"^{f}:\s+(\d+) kB", st, re.M).group(1)) // 1024 for f in ("VmRSS", "VmHWM")}
            return res, wall
        finally:
            srv.send_signal(signal.SIGTERM)
            try:
                srv.wait(60)
            except subprocess.TimeoutExpired:
                srv.kill(); srv.wait()
            logf.close()

    def server(self):
        from lfharness import stock
        files = self.files[:min(60, len(self.files))]
        rd, wd = self.serve("dyn", files)
        rs, ws = self.serve("sta", files, stats=self.a.stats)
        rss = dict(self.rss)
        diff = [f for f in files if rd[f] != rs[f]]
        unstable, diffs = [], []
        if diff:
            seen = {f: ({rd[f]}, {rs[f]}) for f in diff}
            for _ in range(self.a.reruns):
                left = [f for f in diff if not (seen[f][0] & seen[f][1])]
                if not left:
                    break
                a, _ = self.serve("dyn", left)
                b, _ = self.serve("sta", left)
                for f in left:
                    seen[f][0].add(a[f]); seen[f][1].add(b[f])
            for f in diff:
                (unstable if seen[f][0] & seen[f][1] else diffs).append(f)
        eq = lambda r, f: r[0].decode("utf-8", "surrogateescape") == stock(f, self.elab)["out"] and r[1] == stock(f, self.elab)["code"]
        sd = sum(eq(rd[f], f) for f in files); ss = sum(eq(rs[f], f) for f in files)
        counters = ""
        if self.a.stats:
            m = re.findall(rb"runtime_tasks[^\n]*", open(os.path.join(self.out, "srv-sta/server.log"), "rb").read())
            counters = m[-1].decode(errors="replace") if m else "(no counter line)"
        self.results["server"] = {"files": len(files), "diffs": diffs, "unstable": unstable, "dyn_eq_stock": sd,
                                  "static_eq_stock": ss, "wall_dyn": wd, "wall_static": ws, "counters": counters,
                                  "rss_mb": rss}
        self.speed = getattr(self, "speed", {})
        self.speed[f"server wall static/{self.L}"] = f"{ws / wd:.2f}" if wd else "?"
        self.row("server", "FAIL" if diffs else "PASS",
                 f"{len(files) - len(diff)}/{len(files)} same at once; {len(unstable)} unstable {unstable or ''}; "
                 f"{len(diffs)} differ {diffs or ''}; = stock: {self.L} {sd}, static {ss}; wall s {self.L} {wd:.0f}, static {ws:.0f}"
                 + f"; MB after the run (RSS/peak): {self.L} {rss['dyn']['VmRSS']}/{rss['dyn']['VmHWM']}, "
                 f"static {rss['sta']['VmRSS']}/{rss['sta']['VmHWM']}"
                 + (f"; {counters}" if counters else ""))

    def index_round(self, k):
        import drive
        from lfharness import stock_text
        headers = ["", "import Std\n", "import Lean\n", "import Lean.Elab.Command\n"]
        search = ["example (xs ys : List Nat) : (xs ++ ys).length = xs.length + ys.length := by exact?",
                  "example (a b : Nat) (h : a < b) : a ≤ b := by apply?",
                  "example (xs : List Nat) : (xs ++ []).length = xs.length := by rw?",
                  "example (a b : Nat) (h : a ≤ b) : a < b + 1 := by exact?"]
        plain = ["theorem t{k} (xs : List Nat) : (xs ++ []).length = xs.length := by simp",
                 "theorem u{k} (a b : Nat) (h : a ≤ b) : a < b + {k} + 1 := by omega",
                 "def f{k} : Nat → Nat | 0 => {k} | n + 1 => f{k} n + 1\ntheorem v{k} : f{k} 3 = {k} + 3 := by decide"]
        work = tempfile.mkdtemp(prefix="lfvidx-", dir=self.out)
        files = []
        for i in range(16):
            body = "\n".join(search[(i // 2) % 4:] + search[:(i // 2) % 4][:1]) if i % 2 == 0 else "\n".join(p.format(k=i) for p in plain)
            n = f"s{i:02d}.lean"
            open(os.path.join(work, n), "w").write(headers[i % 4] + "\n" + body + "\n")
            files.append(n)
        exp = {n: stock_text(n, open(os.path.join(work, n), "rb").read()) for n in files}
        old = drive.EMBED
        drive.EMBED = self.bin[k]
        bad = []
        e = drive.Embed(os.path.join(work, "store"))
        try:
            for j, h in enumerate(headers):
                open(os.path.join(work, "_leanfast_warm.lean"), "w").write(h)
                e.check(1000 + j, "_leanfast_warm.lean", work)
            for rnd in range(2):
                for i, n in enumerate(files):
                    e.start(rnd * 100 + i, n, work)
                for i, n in enumerate(files):
                    r = e.result(rnd * 100 + i)
                    st = r.get("stats") or {}
                    if r.get("fallback") or r.get("out") != exp[n]["out"] or r.get("code") != exp[n]["code"] or st.get("indexReruns", 0):
                        bad.append(f"round {rnd} {n} same={r.get('out') == exp[n]['out']} reruns={st.get('indexReruns')}")
        finally:
            e.close()
            drive.EMBED = old
        return bad

    def index(self):
        res = {}
        for k in ("sta", "dyn"):
            bad = self.index_round(k)
            tries = 1
            while bad and tries <= self.a.reruns:
                bad = self.index_round(k); tries += 1
            res[k] = (bad, tries)
        self.results["index"] = res
        sb, st = res["sta"]; db, dt = res["dyn"]
        if not sb:
            v = "PASS" if st == 1 else "PASS (unstable)"
        else:
            v = "fails on both" if db else "FAIL"
        self.row("index", v, f"16 checks x 2 rounds: static {'ok' if not sb else sb[:3]} ({st} run(s)), "
                             f"{self.L} {'ok' if not db else db[:3]} ({dt} run(s))")

    def test(self, name, k):
        p, secs = sh(["python3", os.path.join(REPO, "tests", name)], log=self.log(f"{name}.{k}.log"),
                     env=dict(self.env, LF_EMBED=self.bin[k], LF_SERVER=self.srv[k], LF_CLIENT=self.client),
                     timeout=3600, cwd=REPO)
        fails = re.findall(r"^FAIL (.*)$", p.stdout.decode(errors="replace"), re.M)
        return p.returncode == 0, fails

    def tests(self):
        names = ["test_index_kill.py", "test_header_lock.py", "test_crash.py", "test_overflow.py", "test_stall.py"]
        for name in [n for n in names if os.path.exists(os.path.join(REPO, "tests", n))]:
            ok, fails, runs = False, [], 0
            while not ok and runs <= self.a.reruns:
                ok, fails = self.test(name, "sta"); runs += 1
            if ok:
                self.row(f"tests {name}", "PASS" if runs == 1 else f"PASS (unstable: {runs} runs)",
                         "static" + (f"; earlier failure: {fails[:2]}" if runs > 1 else ""))
                continue
            dok, druns = False, 0
            while not dok and druns <= self.a.reruns:
                dok, dfails = self.test(name, "dyn"); druns += 1
            self.row(f"tests {name}", "FAIL" if dok else "fails on both",
                     f"static failed {runs} runs ({fails[:3]}); {self.L} {'passed' if dok else 'failed'} after {druns} run(s)")

    def run(self):
        only = set(self.a.only.split(",")) if self.a.only else set(STEPS)
        skip = set(self.a.skip.split(",")) if self.a.skip else set()
        steps = [s for s in STEPS if s in only and s not in skip]
        print(f"archive {self.archive}\nsha256 {self.sha}\nout {self.out}\nload {open('/proc/loadavg').read().split()[0]}", flush=True)
        self.has_mark_local = False
        t0 = time.time()
        try:
            if "symbols" not in steps:
                self.symbols(); self.rows.pop()
            if set(steps) & {"equiv", "heartbeat", "server", "index", "tests"}:
                self.build()
            for s in steps:
                t = time.time()
                try:
                    getattr(self, s)()
                except Exception as ex:  # one broken step must not hide the others
                    self.row(s, "ERROR", f"{type(ex).__name__}: {ex}")
                print(f"  ({s}: {time.time() - t:.0f} s)", flush=True)
        except Exception as ex:
            self.row("build", "ERROR", f"{type(ex).__name__}: {ex}")
        speed = getattr(self, "speed", {})
        if speed:
            self.rows.append(("speed", "info", ", ".join(f"{k} {v}" for k, v in speed.items()) + " (ratios; load "
                              f"{open('/proc/loadavg').read().split()[0]}, not judged)"))
        verdicts = [v for s, v, _ in self.rows if s != "speed"]
        overall = "REJECT" if any(v in ("FAIL", "ERROR") for v in verdicts) else \
            "INCONCLUSIVE" if any(v == "fails on both" for v in verdicts) else "ACCEPT"
        self.results["rows"] = self.rows
        self.results["overall"] = overall
        json.dump(self.results, open(os.path.join(self.out, "verdict.json"), "w"), indent=1, default=str)
        w = max(len(s) for s, _, _ in self.rows)
        v = max(len(x) for _, x, _ in self.rows)
        print("\n" + "=" * 100)
        if self.a.files:
            print(f"(--files {self.a.files}: a smoke run, not a verdict)")
        print(f"verdict for {os.path.basename(self.archive)} sha256 {self.sha[:16]} ({time.time() - t0:.0f} s)")
        for s, x, d in self.rows:
            print(f"{s:<{w}}  {x:<{v}}  {d}")
        print(f"{'overall':<{w}}  {overall}")
        return 0 if overall == "ACCEPT" else 1


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("archive")
    ap.add_argument("--out", help="work directory (default: $TMPDIR/lfverdict-<sha>)")
    ap.add_argument("--base", help="compare with a static build against this archive instead of the dynamic build")
    ap.add_argument("--only", help="comma-separated steps: " + ",".join(STEPS))
    ap.add_argument("--skip", help="comma-separated steps to leave out")
    ap.add_argument("--reruns", type=int, default=3, help="extra runs before a difference or failure is called")
    ap.add_argument("--jobs", type=int, default=2, help="cargo -j")
    ap.add_argument("--files", type=int, help="only the first N corpus files (to try the script, not for a verdict)")
    ap.add_argument("--stats", action="store_true", help="LEANFAST_TASK_STATS=1 on the static server; print its counters")
    sys.exit(Verdict(ap.parse_args()).run())


main()
