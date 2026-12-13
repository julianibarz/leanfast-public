#!/usr/bin/env python3
"""lr-alloc's wholesale reclaim of a check given up for memory (embed::reclaim; runtime c18833c,
runtime/docs/reclaim.md; docs/STATE.md "tag reclaim").

  LF_SERVER=<static leanfastd linked with an lr-alloc built with the feature tag-reclaim> \\
    python3 tests/test_tag_reclaim.py

`hog.lean` builds some 500 MB of short strings on its own check thread and keeps them while it sleeps
(the sleep looks at no cancellation: the stop handler stops the thread). Over the per-check limit
(`memory_check_gb` 0.25, answered "killed") it is given up. Beside it `side.lean` (sleeps, then
proves and evaluates) runs through the give-up and the reclaim; after it, `burst.lean` (lists of
short strings on 4 tasks) and `plain.lean` run (a check that itself holds more than the limit, as
tests/test_give_back.py's rtchurn does, is given up and reclaimed in its turn). Each with the
reclaim (LF_TAG_RECLAIM=1; on by default with such a runtime) and with LF_TAG_RECLAIM=0:

* every other check's answer is stock's, and the same with and without the reclaim;
* with it: status engine.own.tag_reclaim counts a reclaim with bytes freed, the log has the engine's
  line ("its memory was reclaimed") and no refusal; anonymous RSS over its value before the hog, 5 s
  after the hog's answer, is at most 40% of what it is without it (without it the stopped thread's
  memory stays: its thread is parked or ended without freeing);
* without it: tag_reclaim.enabled is false and nothing is reclaimed.

Then the case where the check's own thread cannot be stopped: `grow.lean` of tests/test_park.py
(a pool task allocates without bound; the check thread waits for it in IO.wait, a futex, where a
stop signal is refused), cut at its timeout (2 s) and given up; its task is parked at an allocation.
With a runtime that counts a thread asleep in a task wait as parked (runtime 92377f8, reclaim.md
section 9) the reclaim never answers RUNNING until the engine's limit (rc-p7-once-nat-kc5-reclaim,
measured: the wait returns at the cancel, the check ends, its task parks, and the trim when the
server goes idle gives the 3.4 GB back; a check given up instead is reclaimed); anonymous RSS falls
to under half its peak over the base, and `plain.lean` gets stock's answer. An older runtime keeps
the memory (LF_RECLAIM_WAIT=0 skips this part).
"""
import json, os, sys, tempfile, threading, time, subprocess, shutil

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
os.environ["LEAN_STACK_SIZE_KB"] = "8192"
from test_crash import Servers, client, LEAN, start_with_optional
from test_give_back import BURST  # noqa: E402  (main() runs only as a script)

GROW = """def grow : Nat → List Nat → Nat
  | 0, acc => acc.length
  | n+1, acc => grow n (n :: acc)

#eval show IO Unit from do
  let t ← IO.asTask do
    let n ← IO.monoMsNow
    return grow (150000000 + n % 2) []
  match ← IO.wait t with
  | .ok n => IO.println n
  | .error e => throw e
"""

HOG = """def build (n : Nat) : List String := Id.run do
  let mut l : List String := []
  for i in [0:n] do
    l := s!"hog item {i}" :: l
  return l

#eval show IO Unit from do
  let t ← IO.monoMsNow
  let l := build (8000000 + t % 2)
  IO.println l.length
  for _ in [0:100000] do
    IO.sleep 100
  IO.println l.head!
"""
SIDE = """#eval IO.sleep 9000
theorem side (a b : Nat) : (a * b) % 3 = (b * a) % 3 := by
  rw [Nat.mul_comm]
#eval (List.range 200000).foldl (fun s i => s + toString i |>.length) 0
#eval show IO Unit from do
  let l := (List.range 300000).map fun i => s!"side {i}"
  IO.println (l.foldl (fun n s => n + s.length) 0)
"""
PLAIN = "theorem p : 1 + 1 = 2 := rfl\n#check p\n"
OTHERS = ("side.lean", "burst.lean", "plain.lean")
MB = 1 << 20
SMALL = 40 * MB  # left over the base when the memory is back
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


def run(top, on):
    s = Servers(top)
    cfg = json.load(open(s.cfg))
    cfg.update(memory_poll_ms=100, concurrency=2, memory_check_gb=0.25, memory_victim_answer="killed",
               memory_soft_gb=0, memory_hard_gb=0, memory_abort_gb=8, timeout_s=300)
    json.dump(cfg, open(s.cfg, "w"))
    os.environ["LF_TAG_RECLAIM"] = "1" if on else "0"
    s.start()
    os.environ.pop("LF_TAG_RECLAIM", None)
    st = lambda: json.loads(s.ctl("status"))
    got = {}
    client(top, "plain.lean", got)  # the header, before the figures
    got.pop("plain.lean")
    time.sleep(1.5)
    base = rss(s.p.pid)
    hog = threading.Thread(target=client, args=(top, "hog.lean", got))
    side = threading.Thread(target=client, args=(top, "side.lean", got))
    hog.start()
    time.sleep(0.3)
    side.start()
    peak = base
    while hog.is_alive():
        peak = max(peak, rss(s.p.pid))
        time.sleep(0.05)
    answered, t_ans = rss(s.p.pid), time.time()
    end = t_ans + 30
    while on and time.time() < end and (st()["engine"]["own"].get("tag_reclaim") or {}).get("reclaims", 0) < 1:
        time.sleep(0.2)
    time.sleep(max(0.0, 5.0 - (time.time() - t_ans)))
    after = rss(s.p.pid)
    side.join()
    for n in OTHERS[1:]:
        client(top, n, got)
    status = st()
    s.ctl("shutdown")
    s.wait_death(60)
    return got, dict(base=base, peak=peak, answered=answered, after=after), status, s.log_text()


def marker_missing(top):
    """LF_RECLAIM_EXPECT_OFF=1: a reclaim leanrt linked with a libleancpp without the H1/H16 marker
    (lean_lf_reclaim_safe_v1) keeps reclaim off, says why in status and in the log, and answers as stock."""
    d = os.path.join(top, "no-marker")
    os.makedirs(d)
    open(os.path.join(d, "plain.lean"), "w").write(PLAIN)
    s = Servers(d)
    s.start()
    got = {}
    client(d, "plain.lean", got)
    tr = json.loads(s.ctl("status"))["engine"]["own"].get("tag_reclaim") or {}
    s.ctl("shutdown")
    s.wait_death(60)
    log = s.log_text()
    line = next((l for l in log.splitlines() if "tag reclaim off:" in l), "")
    print("     " + line[:400])
    check(tr.get("enabled") is False and "lean_lf_reclaim_safe_v1" in (tr.get("off") or ""),
          f"[no marker] status tag_reclaim is off with the reason: {json.dumps(tr)[:300]}")
    check("lean_lf_reclaim_safe_v1" in line, "[no marker] the engine logs why reclaim is off")
    r = subprocess.run([LEAN, "plain.lean"], capture_output=True, cwd=d)
    check(got["plain.lean"][:2] == (r.returncode, r.stdout.decode()), "[no marker] plain.lean: stock's answer")


def waiting(top):
    """The check thread waits for a task that parks at an allocation (see the module doc)."""
    d = os.path.join(top, "wait")
    os.makedirs(d)
    for n, t in (("grow.lean", GROW), ("plain.lean", PLAIN)):
        open(os.path.join(d, n), "w").write(t)
    s = Servers(d)
    cfg = json.load(open(s.cfg))
    cfg.update(timeout_s=2, cancel_grace_s=1, memory_soft_gb=0, memory_hard_gb=0, memory_abort_gb=8, memory_check_gb=0,
               memory_poll_ms=100)
    json.dump(cfg, open(s.cfg, "w"))
    os.environ["LF_TAG_RECLAIM"] = "1"
    # a server that gives a check cut at its timeout a longer grace when memory is not urgent
    # (`cancel_grace_no_memory_s`, 30 s): the same 1 s here, or the task runs to its end first
    start_with_optional(s, cancel_grace_no_memory_s=1)
    os.environ.pop("LF_TAG_RECLAIM", None)
    st = lambda: json.loads(s.ctl("status"))
    got = {}
    client(d, "plain.lean", got)
    time.sleep(1.0)
    base = rss(s.p.pid)
    t = threading.Thread(target=client, args=(d, "grow.lean", got))
    t.start()
    peak = base
    end = time.time() + 60
    tr = {}
    while time.time() < end:
        peak = max(peak, rss(s.p.pid))
        tr = st()["engine"]["own"].get("tag_reclaim") or {}
        if not t.is_alive() and (tr.get("reclaims", 0) >= 1 or tr.get("timed_out", 0) >= 1):
            break
        time.sleep(0.1)
    t.join(30)
    code, out, err, took = got.get("grow.lean", (None, "", "", 0))
    check(code == 124, f"[task wait] grow.lean: killed at its timeout (code {code}, {err.strip()[:120]!r}, {took:.1f} s)")
    log = s.log_text()
    lines = [l for l in log.splitlines() if "its memory was reclaimed" in l or "not reclaimed" in l]
    for l in lines:
        print("     " + l[:400])
    # runtime 92377f8: the check thread's wait returns at the cancel and its task parks (the engine's
    # check ends, nothing to reclaim; the allocator's trim takes the memory back); else the check is
    # given up and reclaimed. Never RUNNING until the engine's limit.
    returned = "returned after its cancel, but" in log
    check((returned or tr.get("reclaims", 0) >= 1) and tr.get("timed_out", 0) == 0 and tr.get("refused", 0) == 0,
          f"[task wait] {'the check returned at its cancel' if returned else 'given up'}: {json.dumps(tr)}")
    time.sleep(2.0)
    after = rss(s.p.pid)
    print(f"     [task wait] anonymous RSS MB: before {base / MB:.0f}, peak {peak / MB:.0f}, after {after / MB:.0f}", flush=True)
    check(peak - base >= 200 * MB and after - base <= (peak - base) / 2,
          f"[task wait] memory back: {(after - base) / MB:.0f} MB over the base, peak {(peak - base) / MB:.0f} MB")
    want = subprocess.run([LEAN, "plain.lean"], capture_output=True, cwd=d)
    client(d, "plain.lean", got)
    c, o, _, _ = got["plain.lean"]
    check((c, o) == (want.returncode, want.stdout.decode()), f"[task wait] plain.lean afterwards: stock's answer (code {c})")
    s.ctl("shutdown")
    s.wait_death(60)


def main():
    top = tempfile.mkdtemp(prefix="lfreclaim-")
    files = {"hog.lean": HOG, "side.lean": SIDE, "burst.lean": BURST, "plain.lean": PLAIN}
    for n, text in files.items():
        open(os.path.join(top, n), "w").write(text)
    want = {}
    for n in OTHERS:
        r = subprocess.run([LEAN, n], capture_output=True, cwd=top)
        want[n] = (r.returncode, r.stdout.decode())
    if os.environ.get("LF_RECLAIM_EXPECT_OFF") == "1":
        marker_missing(top)
        shutil.rmtree(top, ignore_errors=True)
        print("FAILED: " + "; ".join(failures) if failures else "all ok")
        sys.exit(1 if failures else 0)
    figs, answers = {}, {}
    for on in (True, False):
        tag = f"reclaim {'on' if on else 'off'}"
        d = os.path.join(top, tag.replace(" ", "-"))
        os.makedirs(d)
        for f, text in files.items():
            open(os.path.join(d, f), "w").write(text)
        got, f, status, log = run(d, on)
        code, out, err, _ = got["hog.lean"]
        check(code != 0 and "8000000" not in out[-200:].split("\n")[-1:],
              f"[{tag}] hog.lean is not answered as done (code {code}, {(out + err).strip()[-120:]!r})")
        check("over the shared lane's limit" in log, f"[{tag}] hog.lean was given up over the per-check limit")
        for n in OTHERS:
            c, o, _, _ = got[n]
            check((c, o) == want[n], f"[{tag}] {n}: stock's answer (code {c}, {o.strip()[:60]!r})")
        answers[on] = {n: got[n][:2] for n in OTHERS}
        tr = (status.get("engine") or {}).get("own", {}).get("tag_reclaim") or {}
        if on:
            lines = [l for l in log.splitlines() if "its memory was reclaimed" in l or "not reclaimed" in l]
            for l in lines:
                print("     " + l[:400])
            check(not any("not reclaimed" in l for l in lines), f"[{tag}] the log has no refused reclaim")
            # A runtime whose interrupt releases the unwound frames' values (reclaim9) gives the
            # hog's memory back by itself, so nothing is left to reclaim. Either is fine; the
            # memory must be back either way (checked below).
            if tr.get("reclaims", 0) >= 1:
                check(tr.get("enabled") is True and tr.get("bytes_freed", 0) >= 200 * MB,
                      f"[{tag}] status tag_reclaim: {json.dumps(tr)}")
                check(any("its memory was reclaimed" in l for l in lines), f"[{tag}] the log has the reclaim")
            else:
                check(tr.get("enabled") is True and f["after"] - f["base"] <= SMALL,
                      f"[{tag}] no reclaim, so the hog's memory came back by itself: "
                      f"{(f['after'] - f['base']) / MB:.0f} MB over the base, {json.dumps(tr)}")
        else:
            check(tr.get("enabled") is False and tr.get("reclaims", 0) == 0, f"[{tag}] no reclaim: {json.dumps(tr)}")
        print(f"     [{tag}] anonymous RSS MB: before the hog {f['base'] / MB:.0f}, peak {f['peak'] / MB:.0f}, "
              f"at its answer {f['answered'] / MB:.0f}, 5 s later {f['after'] / MB:.0f}", flush=True)
        figs[on] = f
    check(answers[True] == answers[False], "the other checks' answers are the same with and without the reclaim")
    a, b = (figs[k]["after"] - figs[k]["base"] for k in (True, False))
    check(a <= SMALL or (b >= 200 * MB and a <= 0.4 * b),
          f"anonymous RSS over the base 5 s after the hog's answer: {a / MB:.0f} MB with the reclaim, at most "
          f"{SMALL / MB:.0f} MB or 40% of {b / MB:.0f} MB without")
    if os.environ.get("LF_RECLAIM_WAIT") != "0":
        waiting(top)
    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
