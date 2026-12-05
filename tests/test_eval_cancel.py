#!/usr/bin/env python3
"""A check cancelled while an `#eval` runs in Lean's interpreter stops by itself, promptly.

  LF_SERVER=.../leanfastd LF_CLIENT=.../leanfast python3 tests/test_eval_cancel.py

Production (rc9r, l2s-lean-3, 2026-12-01): checks whose `#eval` searched for longer than the client's
1,800 s went on in the interpreter (interpreter::eval_body / stub_m) after their cancel, were given up and
parked, and the third one made the watchdog restart the server. The interpreter's `check_interrupted` read
only the kernel's cancel token, null for `#eval`. With the runtime's interp-cancel (reclaim7, every 4096
`check_system` calls a poll of `lf_check_cancelled` for the thread's check), the evaluation throws Lean's
interrupt and the check ends by itself.

For each loop shape: the check runs, is cancelled (`leanfastd cancel ID`) once it has used the processor for
a second, and from the cancel on: the process is quiet within `LIMIT_S`, status counts no stopping and no
given-up check, no thread was parked, and the next check (a plain `#eval`) gets stock's answer. What the interrupted evaluations held is
taken back: the interpreter's frames unwound by the interrupt never release their values (400 MB stayed
live for good, locally), so the engine reclaims the tag of a check that ended at its cancel still holding
memory. Needs a
server linked with a libleancpp that has interp-cancel; `LEANRT_INTERP_CANCEL=0` is the "before".
"""
import json, os, shutil, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from test_crash import Servers, client, LEAN, SERVER, check, failures  # noqa: E402

LIMIT_S = float(os.environ.get("LF_STOP_LIMIT_S", "2.0"))
HZ = os.sysconf("SC_CLK_TCK")

SHAPES = {
    # a tail-recursive search with no allocation
    "spin": "partial def spin (n : Nat) : Nat := if n == 0 then 1 else spin (n + 1)\n\n#eval spin 1\n",
    # a search that allocates (arrays, as the production stacks show: vector<ir::value>::resize)
    "alloc": "partial def grow (a : Array Nat) (n : Nat) : Nat :=\n"
             "  if a.size > 1000000000 then a.size else grow ((a.push n).pop.push (n % 7)) (n + 1)\n\n"
             "#eval grow #[] 0\n",
    # a decide-by-evaluation shape: a long `List.range` scan through a library function
    "scan": "def bad (n : Nat) : Bool := (List.range n).all fun k => k * k + 1 != 0\n\n"
            "#eval (List.range 100000000).all fun n => bad (n % 1000)\n",
}
AFTER = "#eval (List.range 10).foldl (· + ·) 0\n"


def cpu(pid):
    f = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
    return (int(f[11]) + int(f[12])) / HZ


def status(s):
    return json.loads(s.ctl("status"))


def live(s):
    """The allocator's live bytes (lr-alloc), None without it."""
    return ((status(s).get("memory") or {}).get("allocator") or {}).get("stats", {}).get("live_bytes")


def stock(top, name):
    r = subprocess.run([LEAN, name], capture_output=True, cwd=top)
    return r.returncode, r.stdout.decode()


def one(s, d, name):
    pid = s.p.pid
    got = {}
    t = threading.Thread(target=client, args=(d, name, got))
    t.start()
    cid, start = None, time.time()
    while time.time() - start < 60 and t.is_alive() and cid is None:
        time.sleep(0.1)
        rows = [c for c in status(s).get("checks", []) if c.get("file", "").endswith(name)]
        cid = rows[0]["id"] if rows else None
    check(cid is not None, f"[{name}] the check runs")
    if cid is None:
        t.join()
        return
    c0 = cpu(pid)
    while time.time() - start < 60 and cpu(pid) - c0 < 1.0:
        time.sleep(0.1)
    t0 = time.time()
    subprocess.run([SERVER, "cancel", str(cid), "--config", s.cfg], capture_output=True, timeout=30)
    samples = []
    while time.time() - t0 < 8:
        st = status(s)
        samples.append((time.time() - t0, cpu(pid), st.get("stopping_checks"),
                        len([c for c in st.get("checks", []) if c.get("state") == "lost"])))
        time.sleep(0.05)
    t.join(timeout=60)
    quiet = None
    for i, (ts, c, _, _) in enumerate(samples):
        later = [x for x in samples[i:] if x[0] - ts <= 0.3]
        if later[-1][0] - ts >= 0.25 and (later[-1][1] - c) / (later[-1][0] - ts) < 0.15:
            quiet = ts
            break
    code = got.get(name, (None,))[0]
    print(f"     [{name}] check {cid}: answered code {code}; quiet {None if quiet is None else round(quiet, 2)} s "
          f"after the cancel; stopping {samples[-1][2]}, lost {samples[-1][3]} at the end", flush=True)
    check(code == 130, f"[{name}] the check is answered as cancelled (code {code})")
    check(quiet is not None and quiet <= LIMIT_S, f"[{name}] the process is quiet within {LIMIT_S} s ({quiet} s)")
    check(samples[-1][2] in (0, None) and samples[-1][3] == 0,
          f"[{name}] no stopping or given-up check at the end (stopping {samples[-1][2]}, lost {samples[-1][3]})")


def main():
    top = tempfile.mkdtemp(prefix="lfevalcancel-")
    try:
        d = os.path.join(top, "w")
        os.makedirs(d)
        for n, text in SHAPES.items():
            open(os.path.join(d, n + ".lean"), "w").write(text)
        open(os.path.join(d, "after.lean"), "w").write(AFTER)
        s = Servers(d)
        cfg = json.load(open(s.cfg))
        cfg.update(timeout_s=600, cancel_grace_s=30)
        json.dump(cfg, open(s.cfg, "w"))
        s.start()
        try:
            time.sleep(0.5)
            parked0 = status(s).get("memory", {}).get("parked_threads", 0)
            live0 = live(s)
            for n in SHAPES:
                one(s, d, n + ".lean")
            # again: an interrupted command's state must not have been kept as a finished one, or this
            # run would answer at once with the interrupt instead of evaluating (and being cancelled) again
            one(s, d, "spin.lean")
            parked = status(s).get("memory", {}).get("parked_threads", 0) - parked0
            check(parked == 0, f"no thread was parked: the evaluations ended by themselves ({parked} parked)")
            if parked:
                for line in s.log_text().splitlines():
                    if any(w in line for w in ("parked", "given up", "give up", "stopping", "cancel")):
                        print("       " + line[:240])
            # what the interrupted evaluations held: an interpreter frame unwound by the interrupt never
            # releases its values, so the engine reclaims the tag of a check that ended at its cancel
            # still holding memory (embed engine.rs, LEFT_AFTER_CANCEL)
            if live0 is not None:
                end, grew = time.time() + 20, None
                while time.time() < end:
                    grew = live(s) - live0
                    if grew < 64 << 20:
                        break
                    time.sleep(0.5)
                check(grew < 64 << 20, f"the cancelled evaluations' memory is taken back ({grew >> 20} MB more live than before them)")
                print(f"     reclaim: {json.dumps((status(s).get('engine', {}).get('own') or {}).get('tag_reclaim'))}", flush=True)
            got = {}
            client(d, "after.lean", got)
            want = stock(d, "after.lean")
            check(got["after.lean"][:2] == want,
                  f"the next check gets stock's answer (code {got['after.lean'][0]}, {got['after.lean'][1].strip()[:40]!r})")
        finally:
            s.ctl("shutdown")
            s.wait_death(60)
    finally:
        shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
