#!/usr/bin/env python3
"""A check stopped while `exact?` builds the index of the imported declarations ends promptly, and its work
with it.

  LF_SERVER=.../leanfastd LF_CLIENT=.../leanfast python3 tests/test_stop_latency.py

`exact?` over `import Lean` builds an index of every imported constant (some 150,000) before its search: on
4 cores about a second of the pool's work, longer over Mathlib. The check is cancelled
(`leanfastd cancel ID`) while that build runs (the process uses more than one core), and from the cancel on
the process's processor use and anonymous RSS are followed.

1. The check's own build (LEANFAST_PRIME_INDEXES=0: stock's path, `LazyDiscrTree.findImportMatches`, in
   tasks of Lean's pool, in a context without the check's cancel token). Within `LIMIT_S` of the cancel the
   process is quiet (the build's tasks skip the constants left: Leanfast/Image.lean, "A cancelled check's
   own index build"), RSS stops growing, status counts no stopping check, and no thread of the check was
   parked at an allocation (it ended by itself). A later check of the same header with `exact?` gets stock's
   answer: no partial index was kept for it.
2. The shared build (priming on, the default): the engine builds the header state's indexes for every check
   of it, as work of no check. The only check that wanted them is cancelled while they are built: the build
   stops at its next chunk (`primeUnwanted`; the index log says so), within `LIMIT_S`, and the next check of
   the header gets stock's answer (its indexes built again).

Before (memlimits a1d65b5), measured the same way: 1. the check returned at once but its 4-5 pool threads
went on until they parked at an allocation; 2. the build went on 1.2-1.9 s after the cancel, +150-200 MB,
charged to the cancelled check.
"""
import json, os, shutil, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from test_crash import Servers, client, LEAN, SERVER, check, failures  # noqa: E402

LIMIT_S = float(os.environ.get("LF_STOP_LIMIT_S", "1.0"))
HZ = os.sysconf("SC_CLK_TCK")

EXACT = "import Lean\n\nexample (a b c : Nat) (h : a * b = c + 17) : c ≤ a * b * 3 + a + 5 := by exact?\n"
AGAIN = "import Lean\n\nexample (xs ys : List Nat) : (xs ++ ys).length = xs.length + ys.length := by exact?\n"


def cpu(pid):
    f = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
    return (int(f[11]) + int(f[12])) / HZ


def rss(pid):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith("RssAnon:"):
            return int(line.split()[1]) * 1024
    return 0


def status(s):
    return json.loads(s.ctl("status"))


def stock(top, name):
    r = subprocess.run([LEAN, name], capture_output=True, cwd=top)
    return r.returncode, r.stdout.decode()


def stop_one(s, top, tag):
    """Runs exact.lean, cancels it while the index build runs, follows the process; returns the figures."""
    pid = s.p.pid
    got = {}
    t = threading.Thread(target=client, args=(top, "exact.lean", got))
    t.start()
    # the build: the check runs and the process uses more than 1.3 cores over 100 ms
    cid, start, building = None, time.time(), False
    last = (time.time(), cpu(pid))
    while time.time() - start < 20 and t.is_alive():
        time.sleep(0.1)
        now = (time.time(), cpu(pid))
        rate = (now[1] - last[1]) / (now[0] - last[0])
        last = now
        if cid is None:
            rows = [c for c in status(s).get("checks", []) if c.get("file", "").endswith("exact.lean")]
            cid = rows[0]["id"] if rows else None
        if cid is not None and rate > 1.3:
            building = True
            break
    check(building, f"[{tag}] the index build ran (check {cid}, {time.time() - start:.1f} s after the request)")
    if not building:
        t.join()
        return None
    t0 = time.time()
    subprocess.run([SERVER, "cancel", str(cid), "--config", s.cfg], capture_output=True, timeout=30)
    rss0 = rss(pid)
    samples = []
    while time.time() - t0 < 6:
        samples.append((time.time() - t0, cpu(pid), rss(pid), status(s).get("stopping_checks")))
        time.sleep(0.05)
    t.join()
    # quiet: the first moment after which the process used under 0.15 cores for 300 ms
    quiet = None
    for i, (ts, c, _, _) in enumerate(samples):
        later = [x for x in samples[i:] if x[0] - ts <= 0.3]
        if later[-1][0] - ts >= 0.25 and (later[-1][1] - c) / (later[-1][0] - ts) < 0.15:
            quiet = ts
            break
    stopping_at = next((ts for ts, _, _, n in samples if n == 0), None)
    end = [x for x in samples if x[0] >= (quiet or 0) + 0.3]
    grew = (max(x[2] for x in end) - end[0][2]) if end else None
    code, out, err, _ = got["exact.lean"]
    print(f"     [{tag}] cancelled check {cid}: answered code {code} ({(out + err).strip()[-50:]!r}); quiet "
          f"{quiet if quiet is None else round(quiet, 2)} s after the cancel, no stopping check from "
          f"{stopping_at if stopping_at is None else round(stopping_at, 2)} s; RSS at the cancel {rss0 >> 20} MB, "
          f"at quiet {end[0][2] >> 20 if end else '-'} MB, then grew {grew >> 20 if grew is not None else '-'} MB",
          flush=True)
    return dict(code=code, quiet=quiet, stopping_at=stopping_at, grew=grew, cid=cid)


def run(top, prime, tag):
    d = os.path.join(top, tag)
    os.makedirs(d)
    for n, text in (("exact.lean", EXACT), ("again.lean", AGAIN)):
        open(os.path.join(d, n), "w").write(text)
    ix = os.path.join(d, "index.log")
    os.environ["LEANFAST_PRIME_INDEXES"] = "1" if prime else "0"
    os.environ["LEANFAST_INDEX_LOG"] = ix
    s = Servers(d)
    cfg = json.load(open(s.cfg))
    cfg.update(timeout_s=120, cancel_grace_s=10)
    json.dump(cfg, open(s.cfg, "w"))
    s.start()
    try:
        time.sleep(0.5)
        parked0 = status(s).get("memory", {}).get("parked_threads", 0)
        f = stop_one(s, d, tag)
        if f is None:
            return
        check(f["code"] == 130, f"[{tag}] the check is answered as cancelled (code {f['code']})")
        check(f["quiet"] is not None and f["quiet"] <= LIMIT_S,
              f"[{tag}] the process is quiet within {LIMIT_S} s of the cancel ({f['quiet']} s)")
        check(f["stopping_at"] is not None and f["stopping_at"] <= LIMIT_S + 1.0,
              f"[{tag}] status counts no stopping check soon after ({f['stopping_at']} s)")
        check(f["grew"] is not None and f["grew"] < 30 << 20,
              f"[{tag}] RSS stops growing ({(f['grew'] or 0) >> 20} MB more after it went quiet)")
        st = status(s)
        parked = st.get("memory", {}).get("parked_threads", 0) - parked0
        if not prime:
            check(parked == 0, f"[{tag}] no thread of the check was parked: its build ended by itself ({parked} parked)")
        else:
            lines = [json.loads(x) for x in open(ix)] if os.path.exists(ix) else []
            stopped = [x for x in lines if "stopped" in str(x.get("error", ""))]
            check(bool(stopped), f"[{tag}] the shared build stopped for nobody: {[(x.get('error') or x.get('ms'), x.get('askers')) for x in lines]}")
        got = {}
        client(d, "again.lean", got)
        want = stock(d, "again.lean")
        check(got["again.lean"][:2] == want,
              f"[{tag}] the next check of the header gets stock's answer (code {got['again.lean'][0]}, "
              f"{got['again.lean'][1].strip()[:60]!r})")
        log = s.log_text()
        for line in log.splitlines():
            if f"check {f['cid']} " in line or f"check {f['cid']}:" in line:
                print("       " + line[:240])
    finally:
        s.ctl("shutdown")
        s.wait_death(60)


def main():
    top = tempfile.mkdtemp(prefix="lfstop-")
    try:
        run(top, False, "own build")
        run(top, True, "shared build")
    finally:
        shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
