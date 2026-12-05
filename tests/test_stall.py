#!/usr/bin/env python3
"""A check that stalls the engine is found, dumped, answered "internal error" and not run again; the
server leaves for a fresh one (rust/leanfastd/src/sched.rs `police_stalls`, prof.rs `stacks`).

Runs the host server (`host/target/release/leanfastd`, engine "embedded") and the client, plays the
supervisor, with `stall_s` 3 and `LEANFAST_TEST_STALL=MARK` in the server's environment: a file that
contains MARK waits after its header for a promise that is never resolved (embed/shim/lf_shim.c
`lf_shim_test_stall`), as a check whose tasks wait on each other; stock Lean answers it normally.

* `leanfastd stacks --out DIR` on a live, idle server, the profiler off: every thread with a stack,
  names and check ids; the server goes on serving.
* `stall.lean` beside `sleep.lean` (`IO.sleep` for longer than `stall_s`: waiting for the clock is
  not a stall): the client of `stall.lean` ends with 70 and the reason names the stack dump, which
  holds the stalled check's thread (its check id, its frames in Lean's task wait); the server drains
  (`sleep.lean` gets stock's answer) and leaves with 75.
* The next server answers `stall.lean` at once with 70 (quarantine of this release), `plain.lean`
  with stock's answer.
* A check that waits for its header's library-search indexes, built on a priming thread made slow
  (`LEANFAST_TEST_SLOW_INDEX_MS`, longer than `stall_s`), with nothing else running: its own threads
  wait in futexes for all that time, but the process is at work, so it gets stock's answer, no stall.
* The same `stacks` with the profiler on (LEANFAST_PROF), and a profile dump still works after it.
"""
import glob, json, os, re, subprocess, sys, tempfile, threading, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
from test_crash import Servers, client, stock, SERVER, ROOT

MARK = "lf-test-stall-7f3a"
STALL = f"-- {MARK}\ntheorem a : 1 + 1 = 2 := rfl\n#eval IO.println \"stalled?\"\n"
SLEEP = '#eval IO.sleep 6000\n#eval IO.println "slept"\ntheorem s : 2 + 2 = 4 := rfl\n'
PLAIN = "theorem p : 1 + 1 = 2 := rfl\n#check p\n"
SEARCH = "import Lean\nexample (a b : Nat) : a + b = b + a := by exact?\n"
SLOW_INDEX_MS = 9000
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def stacks(s, out):
    r = subprocess.run([SERVER, "stacks", "--config", s.cfg, "--out", out], capture_output=True, text=True, timeout=60)
    try:
        return json.loads(r.stdout), json.load(open(os.path.join(out, "stacks.json")))
    except (ValueError, OSError):
        return {"error": r.stdout + r.stderr}, {}


def lfprof(d):
    r = subprocess.run([sys.executable, os.path.join(ROOT, "linux/lfprof.py"), d], capture_output=True, text=True, timeout=300)
    return r.stdout + r.stderr


def look_at_live_stacks(s, top, tag):
    summary, dump = stacks(s, os.path.join(top, f"live-{tag}"))
    ts = dump.get("threads", [])
    names = {t.get("name") for t in ts}
    # the kernel's io_uring threads ("iou-*") have registers at most
    check(len(ts) > 5 and summary.get("threads") == len(ts)
          and all(t.get("frames") and t.get("source") == "signal" for t in ts if not (t.get("name") or "").startswith("iou-")),
          f"[{tag}] stacks of a live server: {summary}")
    check(any(n and n.startswith("lf-check") for n in names) and all("state" in t and "cpu_ns" in t for t in ts),
          f"[{tag}] thread names and states ({sorted(n for n in names if n)[:8]})")
    check(s.ctl("ping").strip() == "pong", f"[{tag}] the server answers after the dump")
    return dump


def main():
    top = tempfile.mkdtemp(prefix="lfstall-")
    files = {"stall.lean": STALL, "sleep.lean": SLEEP, "plain.lean": PLAIN, "warm.lean": "import Lean\n" + PLAIN}
    for n, t in files.items():
        open(os.path.join(top, n), "w").write(t)
    want = {n: stock(top, n) for n in files}
    check(want["stall.lean"][0] == 0 and "stalled?" in want["stall.lean"][1], "stock answers stall.lean")
    os.environ["LEANFAST_TEST_STALL"] = MARK
    s = Servers(top)
    cfg = json.load(open(s.cfg))
    cfg.update(stall_s=3, memory_drain_s=20)
    json.dump(cfg, open(s.cfg, "w"))
    s.start()
    look_at_live_stacks(s, top, "profiler off")
    got = {}
    client(top, "warm.lean", got)
    ts = [threading.Thread(target=client, args=(top, n, got)) for n in ("sleep.lean", "stall.lean")]
    for t in ts:
        t.start()
        time.sleep(0.3)
    for t in ts:
        t.join(120)
    code, out, err, took = got.get("stall.lean", (None, "", "", 0))
    check(code == 70 and out == "" and "stalled" in err and "stacks in" in err and 3 <= took <= 30,
          f"stall.lean: internal error after {took:.1f} s (code {code}, {err.strip()[:300]!r})")
    m = re.search(r"\(check (\d+); stacks in ([^)]+)\)", err)
    check(m is not None, "the reason names the check and the dump")
    code, out, err2, _ = got.get("sleep.lean", (None, "", "", 0))
    check((code, out) == want["sleep.lean"], f"sleep.lean, longer than stall_s: stock's answer (code {code}; {err2.strip()[:200]!r})")
    status = s.wait_death(60)
    check(status == 75, f"server 1 drained and left for a fresh one (status {status})")
    log1 = s.log_text()
    check("stalled: its 1 thread(s) have waited in a futex" in log1 and "after a stall" in log1, "the log says why it left")
    if m:
        cid, d = int(m.group(1)), m.group(2)
        dump = json.load(open(os.path.join(d, "stacks.json")))
        mine = [t for t in dump.get("threads", []) if t.get("check") == cid]
        check(len(mine) == 1 and mine[0].get("source") == "signal" and (mine[0].get("syscall") or "").split()[:1] == ["202"],
              f"the dump holds the stalled check's thread, waiting in a futex ({[(t['tid'], t.get('syscall', '')[:12]) for t in mine]})")
        text = lfprof(d)
        block = text.split(f" check {cid}:")[1][:3000] if f" check {cid}:" in text else ""
        # stock's task manager waits inside lean_task_get; the Rust one (leanrt_rs.o, lr_tasks) has
        # lean_task_get tail-call lr_tasks::task::task_get_slow, so that frame names the wait
        get = [n for n in ("lean_task_get", "lr_tasks::task::task_get") if n in block]
        check("lf_shim_test_stall" in block and get,
              f"lfprof.py names its frames ({(get or ['lean_task_get'])[0]} <- lf_shim_test_stall)")
        if "lf_shim_test_stall" not in block:
            print(text[:4000])

    s.start()
    got.clear()
    for n in ("stall.lean", "plain.lean"):
        client(top, n, got)
    code, out, err, took = got["stall.lean"]
    check(code == 70 and "stalled the server" in err and took < 5, f"server 2: stall.lean at once from the quarantine ({took:.1f} s, {err.strip()[:200]!r})")
    code, out, err, _ = got["plain.lean"]
    check((code, out) == want["plain.lean"], f"server 2: plain.lean, stock's answer (code {code})")
    st = json.loads(s.ctl("status"))
    q = [f for f in st["quarantine"]["files"] if f["kind"] == "stall"]
    check(len(q) == 1 and q[0].get("release"), f"status: the stall is quarantined for this release ({q})")
    check(((st.get("restarts") or {}).get("count") or {}).get("stall") == 1,
          f"status: the previous server left for a stall ({json.dumps(st.get('restarts'))[:200]})")
    s.ctl("shutdown")
    s.wait_death(30)

    # waiting for an index set that a priming thread builds is not a stall
    open(os.path.join(top, "search.lean"), "w").write(SEARCH)
    want["search.lean"] = stock(top, "search.lean")
    index_log = os.path.join(top, "index.log")
    os.environ.update(LEANFAST_TEST_SLOW_INDEX_MS=str(SLOW_INDEX_MS), LEANFAST_INDEX_LOG=index_log)
    s.start()
    for k in ("LEANFAST_TEST_SLOW_INDEX_MS", "LEANFAST_INDEX_LOG"):
        os.environ.pop(k)
    got.clear()
    client(top, "search.lean", got)
    code, out, err, took = got["search.lean"]
    check((code, out) == want["search.lean"] and took >= SLOW_INDEX_MS / 1000 - 1,
          f"search.lean, waiting {took:.1f} s for a slow index build (stall_s 3): stock's answer (code {code}; {err.strip()[:200]!r})")
    lines = [json.loads(l) for l in open(index_log)] if os.path.exists(index_log) else []
    waited = [l for l in lines if l.get("event") == "build" and l.get("ms", 0) >= 3000]
    check(bool(waited), f"the check waited for the index build for longer than stall_s ({[(l.get('event'), l.get('ms')) for l in lines][:6]})")
    st = json.loads(s.ctl("status"))
    check(st["stall"]["stalls"] == 0 and s.p.poll() is None, f"no stall, the server serves on (status stall {st['stall']})")
    s.ctl("shutdown")
    s.wait_death(30)

    os.environ["LEANFAST_PROF"] = "997"
    s.start()
    os.environ.pop("LEANFAST_PROF")
    client(top, "plain.lean", got)
    look_at_live_stacks(s, top, "profiler on")
    open(os.path.join(top, "busy.lean"), "w").write("#eval (List.range 300000).foldl (· + ·) 0\n")
    client(top, "busy.lean", got)
    r = subprocess.run([SERVER, "profile", "--config", s.cfg, "--out", os.path.join(top, "prof")], capture_output=True, text=True, timeout=60)
    try:
        samples = json.loads(r.stdout).get("samples", 0)
    except ValueError:
        samples = 0
    check(samples > 0, f"[profiler on] a profile dump after the stack dump: {r.stdout.strip()[:200]}")
    s.ctl("shutdown")
    s.wait_death(30)
    print(f"{len(failures)} failures" + (": " + "; ".join(failures) if failures else ""))
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
