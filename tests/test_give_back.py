#!/usr/bin/env python3
"""lr-alloc's give-back on request (lf_core::allocstat::GiveBack; docs/STATE.md "lr-alloc give-back").

  LF_SERVER=<static leanfastd linked with an lr-alloc that has lr_alloc_trim, e.g.
             bin/rc-p7-once-nat-kc5-trim (box-trim1)> python3 tests/test_give_back.py

For a churn (the runtime thread's Churn.lean, a flat live set of big-Nat lists and arrays replaced at
random) and a burst (lists of short strings built on 4 tasks and dropped), each run alone, then 4 s
of idle, with the give-back on (default) and off (LF_ALLOC_GIVEBACK=0):

* the answers are stock's;
* status memory.allocator is there with the give-back (stats, trims) and absent without it; the
  engine counts its idle purges (engine.own.lr_alloc_purges);
* the server log says what the allocator gave back when the server went idle;
* anonymous RSS (RssAnon: the mapped .olean files are not memory to give back) over its value before
  the check, after the idle wait: with the give-back at most 60% of what it is without (measured on
  the rc-p7-once-nat-kc5-trim archive, 4 shared cores, 3 runs: rtchurn 227-230 MB against 527-528
  MB, 43%; burst 111 MB against 220-221 MB, 50%). What stays is in lr-alloc pages that are neither free nor given back
  (lr_alloc_stats resident), docs/STATE.md.
"""
import json, os, sys, tempfile, threading, time, subprocess, shutil

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from test_crash import Servers, client, LEAN
from test_purge_delay import RTCHURN  # noqa: E402

WALK_KEYS = {"live_bytes", "free_in_use_bytes", "remote_wait_bytes", "pages_current_bytes", "pages_partial_bytes",
             "pages_full_bytes", "pages_abandoned_bytes", "abandoned_live_bytes", "uncarved_bytes", "young_bytes",
             "pinned_bytes", "split_pages", "glibc_os_bytes", "glibc_used_bytes", "glibc_free_bytes", "ticker_runs",
             "ticker_state"}

# Strings, not big Nats: GMP's limbs come from glibc's malloc, which neither lr-alloc nor its trim sees.
BURST = """def build (n k : Nat) : List String := Id.run do
  let mut l : List String := []
  for i in [0:n] do
    l := s!"item {k} {i}" :: l
  return l

def main : IO Unit := do
  let ts ← (List.range 4).mapM fun k => IO.asTask (pure (build 1500000 k).length)
  let mut total := 0
  for t in ts do
    match t.get with
    | .ok n => total := total + n
    | .error _ => pure ()
  IO.println s!"burst {total}"

#eval main
"""
MB = 1 << 20
failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def rss(pid):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith("RssAnon:"):
            return int(line.split()[1]) * 1024
    return 0


def run(top, name, give_back):
    s = Servers(top)
    cfg = json.load(open(s.cfg))
    cfg.update(memory_poll_ms=100, concurrency=1)
    json.dump(cfg, open(s.cfg, "w"))
    if not give_back:
        os.environ["LF_ALLOC_GIVEBACK"] = "0"
    s.start()
    os.environ.pop("LF_ALLOC_GIVEBACK", None)
    got = {}
    client(top, "w.lean", got)  # the header, before the figures
    base = rss(s.p.pid)
    t = threading.Thread(target=client, args=(top, name, got))
    t.start()
    peak = base
    while t.is_alive():
        peak = max(peak, rss(s.p.pid))
        time.sleep(0.05)
    end = rss(s.p.pid)
    time.sleep(4.0)
    idle = rss(s.p.pid)
    st = json.loads(s.ctl("status"))
    s.ctl("shutdown")
    s.wait_death(60)
    return got, dict(base=base, peak=peak, end=end, idle=idle), st, s.log_text()


def main():
    top = tempfile.mkdtemp(prefix="lfgive-")
    files = {"rtchurn.lean": RTCHURN, "burst.lean": BURST, "w.lean": "#eval 1\n"}
    for n, text in files.items():
        open(os.path.join(top, n), "w").write(text)
    want = {}
    for n in ("rtchurn.lean", "burst.lean"):
        r = subprocess.run([LEAN, n], capture_output=True, cwd=top)
        want[n] = (r.returncode, r.stdout.decode())
    for n in ("rtchurn.lean", "burst.lean"):
        figs = {}
        for on in (True, False):
            tag = f"{n}, give-back {'on' if on else 'off'}"
            d = os.path.join(top, f"{n}-{on}")
            os.makedirs(d)
            for f, text in files.items():
                open(os.path.join(d, f), "w").write(text)
            got, f, st, log = run(d, n, on)
            code, out, err, _ = got[n]
            check((code, out) == want[n], f"[{tag}] stock's answer (code {code}, {out.strip()[:50]!r})")
            alloc = (st.get("memory") or {}).get("allocator")
            own = (st.get("engine") or {}).get("own") or {}
            if on:
                check(alloc is not None and (alloc.get("stats") or {}).get("committed_bytes", 0) > 0,
                      f"[{tag}] status memory.allocator.stats: {json.dumps((alloc or {}).get('stats'))[:200]}")
                # a runtime from 89cba33 on fills the page walk and glibc's figures; an older one only the ten
                walk = {k: v for k, v in ((alloc or {}).get("stats") or {}).items() if k in WALK_KEYS}
                if walk or os.environ.get("LF_ALLOC_WALK") == "1":
                    check(set(walk) == WALK_KEYS and walk["ticker_state"] in ("not started", "asleep", "awake", "off")
                          and walk["pages_current_bytes"] + walk["pages_partial_bytes"] + walk["pages_full_bytes"] > 0
                          and "; live " in log and " rounds" in log,
                          f"[{tag}] the allocator's page walk in status and the trim line: {json.dumps(walk)[:300]}")
                check((alloc or {}).get("trims", 0) >= 1 and "no check runs any more: the allocator gave back" in log,
                      f"[{tag}] trimmed when the server went idle ({(alloc or {}).get('trims')} trims, "
                      f"{((alloc or {}).get('trimmed_bytes') or 0) / MB:.0f} MB)")
                check(own.get("lr_alloc_give_back") is True and own.get("lr_alloc_purges", 0) > 0,
                      f"[{tag}] the engine purges while idle ({own.get('lr_alloc_purges')} purges, "
                      f"{(own.get('lr_alloc_purged_bytes') or 0) / MB:.0f} MB)")
            else:
                check(alloc is None and own.get("lr_alloc_give_back") is False, f"[{tag}] no give-back in status")
            print(f"     [{tag}] anonymous RSS MB: before {f['base'] / MB:.0f}, peak {f['peak'] / MB:.0f}, "
                  f"at the end {f['end'] / MB:.0f}, after 4 s idle {f['idle'] / MB:.0f}", flush=True)
            figs[on] = f
        a, b = (figs[k]["idle"] - figs[k]["base"] for k in (True, False))
        check(a <= 0.6 * b,
              f"[{n}] anonymous RSS over the base after the idle wait: {a / MB:.0f} MB with the give-back, at most "
              f"60% of {b / MB:.0f} MB without")
    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
