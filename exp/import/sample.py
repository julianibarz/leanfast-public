#!/usr/bin/env python3
"""Sample the header derivation on real headers: for each given file, what its header state costs in one
engine process, and whether the derived state equals a full import.

    sample.py [--engine PATH] [--sysroot DIR] [--lean-path P] [--base FILE] [--no-verify] [--threads 4]
              [--max-gb 8] [--out FILE.jsonl] [--list FILE] [ENTRY...]

ENTRY is a Lean file, or FILE@LEAN_PATH (the LEAN_PATH `lean` would be started with for that file; default
--lean-path, else $LEAN_PATH). --list FILE reads entries from a file: one per line in the same form, or a
JSON object {"file":..., "leanPath":..., "cwd":...}. Only the header of each file is used: a copy without
the body is sent to `lfengine serve`, so a row costs the import and nothing else.

Two passes, each in a fresh engine process, entries in the given order:
  1. derivation as in production: where the state came from, time, growth of the process's private memory;
  2. (unless --no-verify) LEANFAST_DERIVE_VERIFY=1: every derived state is also imported in full and
     compared; reports "ok" or what differed (constant tables, header, extension states by name).
     This pass is slow and its memory is not representative: the comparison serialises both states.
--base FILE (for example a file that says `import Mathlib`) is checked first in both passes and reported
as its own row, so the rows after it show the derivation alone.

Private memory: Anonymous in /proc/PID/smaps_rollup on Linux; on macOS phys_footprint through
mac/realcheck.py's helper when it loads, else resident size from ps (which also counts mapped files).
On the Mac the script follows realcheck's envelope (capacity.json, budget.json) by importing it.
Exit code 1 when a comparison found a difference. Python 3.9 stdlib.
"""
import argparse, json, os, re, shutil, subprocess, sys, tempfile, threading, time

MARK = b"\x1eLF "
HERE = os.path.dirname(os.path.abspath(__file__))
rc = None   # mac/realcheck.py, when this is the Mac it was written for


def load_mac_envelope():
    global rc
    if sys.platform != "darwin": return
    sys.path.insert(0, os.path.join(HERE, "..", "..", "mac"))
    try:
        import realcheck
        if os.path.exists(realcheck.CAP): rc = realcheck
    except Exception as e:
        print(f"note: mac/realcheck.py not usable ({e}); no capacity or budget checks", file=sys.stderr)


def private_mb(pid):
    try:
        with open(f"/proc/{pid}/smaps_rollup") as fh:
            for line in fh:
                if line.startswith("Anonymous:"): return int(line.split()[1]) / 1024
    except OSError: pass
    if rc is not None: return rc.rss_gb(pid) * 1024
    try: return int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)]).split()[0]) / 1024
    except Exception: return 0.0


def header_of(path):
    """The file up to its last import line (comments between imports stay)."""
    lines = open(path, errors="replace").read().split("\n")
    last, depth = -1, 0
    for i, ln in enumerate(lines):
        t = ln.strip()
        if depth:
            depth += t.count("/-") - t.count("-/")
            continue
        if t.startswith("/-"):
            depth = max(0, t.count("/-") - t.count("-/"))
            continue
        if not t or t.startswith("--") or t.startswith("#lang"): continue
        if re.match(r"(module|prelude)$|((public|private|meta|all)\s+)*import\s", t): last = i
        else: break
    return "\n".join(lines[:last + 1]) + "\n"


class Engine:
    def __init__(self, a, verify, tmp, tag):
        self.a, self.killed, self.peak, self.stop = a, None, 0.0, False
        self.log = os.path.join(tmp, f"import-{tag}.jsonl")
        env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": os.path.expanduser("~"),
               "LEAN_NUM_THREADS": str(a.threads), "TMPDIR": os.environ.get("TMPDIR", "/tmp"),
               "LEANFAST_IMPORT_LOG": self.log, "LEANFAST_TMP": os.path.join(tmp, "verify")}
        if a.sysroot: env["LEANFAST_SYSROOT"] = a.sysroot
        if verify: env["LEANFAST_DERIVE_VERIFY"] = "1"
        for k in ("LEANFAST_DERIVE", "LEANFAST_DERIVE_SCOPED", "LEANFAST_AUTO_BASE", "LEANFAST_STATIC_ROOTS"):
            if k in os.environ: env[k] = os.environ[k]
        self.err = open(os.path.join(tmp, f"engine-{tag}.err"), "ab")
        self.p = subprocess.Popen([a.engine, "serve", "-"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=self.err, env=env, cwd=tmp, preexec_fn=lambda: os.nice(10))
        self.seen = 0
        threading.Thread(target=self.watch, daemon=True).start()

    def watch(self):
        while not self.stop:
            time.sleep(0.5)
            if self.p.poll() is not None: continue
            mb = private_mb(self.p.pid); self.peak = max(self.peak, mb)
            if mb > self.a.max_gb * 1024: self.killed = f"memory {mb / 1024:.1f} GB"; self.p.kill()
            elif rc is not None and rc.level() == "critical": self.killed = "machine critical"; self.p.kill()

    def check(self, req):
        try:
            self.p.stdin.write((json.dumps(req) + "\n").encode()); self.p.stdin.flush()
            while True:
                ln = self.p.stdout.readline()
                if not ln: return None
                if ln.startswith(MARK): return json.loads(ln[len(MARK):])
        except (BrokenPipeError, OSError): return None

    def new_log_lines(self):
        try: lines = open(self.log).read().split("\n")
        except OSError: return []
        lines = [l for l in lines if l.strip()]
        new, self.seen = lines[self.seen:], len(lines)
        return [json.loads(l) for l in new]

    def close(self):
        self.stop = True
        if self.p.poll() is None:
            try: self.p.stdin.close(); self.p.wait(timeout=30)
            except Exception: self.p.kill()


def run_pass(a, entries, verify, tmp):
    eng = Engine(a, verify, tmp, "verify" if verify else "plain")
    rows = []
    try:
        for i, e in enumerate(entries):
            if rc is not None:
                t0 = time.time()
                while rc.level() in ("high", "critical", "stale"):
                    if time.time() - t0 > 1800: raise SystemExit("machine busy (capacity.json); gave up")
                    time.sleep(5)
            d = os.path.join(tmp, f"h{i:04d}"); os.makedirs(d, exist_ok=True)
            f = os.path.join(d, os.path.basename(e["file"]))
            with open(f, "w") as fh: fh.write(header_of(e["file"]))
            req = {"file": f, "name": f, "cwd": e.get("cwd") or d}
            if e.get("leanPath") is not None: req["leanPath"] = e["leanPath"]
            m0 = private_mb(eng.p.pid); t0 = time.time()
            rep = eng.check(req)
            row = {"file": e["file"], "base": bool(e.get("base")), "verifyPass": verify,
                   "wallMs": round((time.time() - t0) * 1000), "heapMb": round(private_mb(eng.p.pid) - m0, 1)}
            if rep is None:
                row["status"] = f"engine died ({eng.killed})"; rows.append(row); break
            row["status"] = ("declined: " + str(rep["decline"])[:200]) if "decline" in rep else \
                ("ok" if rep.get("code") == 0 else "header error: " + str(rep.get("out"))[:300])
            log = eng.new_log_lines()
            if log:
                st = log[-1]["stats"]; dv = st.get("derive") or {}
                row.update(source=st["source"], importMs=log[-1]["ms"], baseMs=st.get("baseMs", 0), miss=st.get("miss", ""),
                           modules=st.get("modules"), foreignInits=st.get("foreignInits"), mutableInits=st.get("mutableInits"))
                if dv:
                    row.update(deriveMs=round(dv["totalUs"] / 1000, 1), appended=dv["appended"], baseModules=dv["baseModules"],
                               tablesRebuilt=bool(dv["rebuiltConsts"] or dv["rebuiltIdxs"]), kept=dv["shared"],
                               continued=dv["continued"], rerun=dv["rerunCount"], rerunMs=round(dv["rerunUs"] / 1000, 1),
                               slowest=[f'{c["name"]} {c["us"] / 1000:.1f} ms' for c in dv["rerun"][:3] if c["us"] >= 1000],
                               verify=dv.get("verify", ""), verifyMs=dv.get("verifyMs", 0))
            else:
                row["source"] = (rep.get("stats") or {}).get("headerSrc", "?") + " (already loaded)"
            rows.append(row)
            show(row)
    finally:
        eng.close()
    return rows, eng.peak


def show(r):
    s = f'{"verify" if r["verifyPass"] else "plain "} {os.path.basename(r["file"]):28} {r.get("source", "-"):9} {r["status"]}'
    if "importMs" in r: s += f'  import {r["importMs"]} ms'
    if r.get("baseMs"): s += f' (of which base {r["baseMs"]} ms)'
    if "deriveMs" in r:
        s += (f'  derive {r["deriveMs"]} ms: {r["baseModules"]}+{r["appended"]} modules, extensions kept {r["kept"]} / '
              f'continued {r["continued"]} / rerun {r["rerun"]} in {r["rerunMs"]} ms'
              + (", tables rebuilt" if r["tablesRebuilt"] else ""))
        if r["slowest"]: s += " [" + "; ".join(r["slowest"]) + "]"
    s += f'  heap {r["heapMb"]:+.1f} MB'
    if r.get("miss"): s += f'  not derived: {r["miss"]}' if r.get("source") != "derived" else ""
    if r.get("verify"): s += f'  VERIFY {"ok" if r["verify"] == "ok" else "DIFFERS: " + r["verify"]} ({r["verifyMs"]} ms)'
    print(s, flush=True)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("entries", nargs="*")
    ap.add_argument("--list")
    ap.add_argument("--engine", default=os.environ.get("LF_ENGINE", os.path.join(HERE, "..", "..", "lean", "build", "lfengine")))
    ap.add_argument("--sysroot", default=os.environ.get("LEANFAST_SYSROOT", ""))
    ap.add_argument("--lean-path", default=os.environ.get("LEAN_PATH"))
    ap.add_argument("--base")
    ap.add_argument("--no-verify", action="store_true")
    ap.add_argument("--threads", type=int, default=4)
    ap.add_argument("--max-gb", type=float, default=8)
    ap.add_argument("--out")
    a = ap.parse_args()
    load_mac_envelope()
    raw = list(a.entries)
    if a.list: raw += [l.strip() for l in open(a.list) if l.strip() and not l.startswith("#")]
    entries = []
    if a.base: entries.append({"file": a.base, "leanPath": a.lean_path, "base": True})
    for x in raw:
        if x.startswith("{"): e = json.loads(x)
        else:
            f, _, lp = x.partition("@")
            e = {"file": f, "leanPath": lp if lp else a.lean_path}
        e.setdefault("leanPath", a.lean_path)
        entries.append(e)
    if not entries: ap.error("no entries")
    for e in entries:
        if not os.path.isfile(e["file"]): sys.exit(f"no such file: {e['file']}")
    tmp = tempfile.mkdtemp(prefix="lfsample-", dir=os.environ.get("LF_SAMPLE_TMP"))
    os.makedirs(os.path.join(tmp, "verify"))
    budget = rc.take_budget(time.strftime("%Y%m%d-%H%M%S") + "-sample", 1800) if rc is not None else None
    rows, bad = [], 0
    try:
        for verify in ([False] if a.no_verify else [False, True]):
            got, peak = run_pass(a, entries, verify, tmp)
            rows += got
            print(f'{"verify" if verify else "plain "} pass: peak private memory {peak:.0f} MB', flush=True)
    finally:
        if budget is not None: rc.release_budget(budget)
    derived = [r for r in rows if not r["verifyPass"] and r.get("source") == "derived"]
    checked = [r for r in rows if r.get("verify")]
    bad = [r for r in checked if r["verify"] != "ok"]
    if derived:
        ms = sorted(r["deriveMs"] for r in derived); mb = sorted(r["heapMb"] for r in derived)
        print(f"derived {len(derived)} of {len([r for r in rows if not r['verifyPass'] and not r['base']])} headers: "
              f"derive median {ms[len(ms) // 2]} ms, max {ms[-1]} ms; heap median {mb[len(mb) // 2]:+.1f} MB, max {mb[-1]:+.1f} MB")
    if not a.no_verify:
        print(f"verified {len(checked)} derived states: {len(checked) - len(bad)} equal to the full import, {len(bad)} different")
    for r in bad: print(f"DIFFERS {r['file']}: {r['verify']}")
    if a.out:
        with open(a.out, "w") as fh:
            for r in rows: fh.write(json.dumps(r) + "\n")
    died = [r for r in rows if r["status"].startswith("engine died")]
    for r in died: print(f"{r['file']}: {r['status']}; see {tmp}/engine-*.err")
    if not died and not bad: shutil.rmtree(tmp, ignore_errors=True)
    sys.exit(1 if bad or died else 0)


if __name__ == "__main__":
    main()
