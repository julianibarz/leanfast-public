#!/usr/bin/env python3
"""Forced stops inside the kernel replace cache (lr-kcache, LEANRT_KCACHE=rust) leave the process
serving the same answers: kcache/kdecide.lean (the runtime thread's file), a kernel `decide` that spends most of its
time in replace_rec_fn, run with `set_option Elab.async false` so that the kernel runs on the check thread
(the one the careful stop stops), is stopped at random moments, and after each stop two more checks on the same engine
(kdecide.lean again, and kdecide_hb.lean, the same work with a heartbeat count per command) must give
exactly the output of an undisturbed run.

  LF_EMBED=<static lfembed, linked with bin/kcache-p6> python3 tests/test_kcache_stop.py hold|good [STOPS] [MODE]

hold  LEANFAST_TEST_STOP_HOLD: the stopped thread is held while the checks run, then released and
      stopped again after a random 0-300 ms of running (embed/src/engine.rs `stop`); hammers are started
      again until STOPS (default 20) holds were made, then LF_FAST_HOLDS (300) more released at once, then
      the checks once more. A released hammer must still answer as undisturbed.
good  each hammer is stopped for good (parked) at a random moment 1-8 s into it, then the two checks run.
MODE  LEANRT_KCACHE (default rust).

Prints the refusals by reason and where every stop signal landed (`pcs`: taken ones by function, refused
ones outside lean_text), and the process's RSS after every stop. Fails if a signal whose pc is outside
lean_text was taken, or if any output differs.
"""
import bisect, json, os, queue, random, shutil, subprocess, sys, tempfile, threading, time
HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
EMBED = os.environ.get("LF_EMBED", os.path.join(ROOT, "embed/target/release/lfembed"))
KIND = sys.argv[1] if len(sys.argv) > 1 else "hold"
STOPS = int(sys.argv[2]) if len(sys.argv) > 2 else 20
MODE = sys.argv[3] if len(sys.argv) > 3 else "rust"
# hold: after the STOPS checked holds, FAST more holds released at once (more landing points; the
# hammers' own answers are compared), then the two checks once more
FAST = int(os.environ.get("LF_FAST_HOLDS", "300")) if KIND == "hold" else 0
HB_HEAD = """import Lean
open Lean Elab Command
set_option Elab.async false
elab "hb " c:command : command => do
  let h0 ← IO.getNumHeartbeats
  elabCommand c
  logInfo m!"heartbeats {(← IO.getNumHeartbeats) - h0}"
"""
failures = []
UNSTABLE = set()


def same(r, b):
    if r is None or b is None or r[0] != b[0]:
        return False
    x, y = r[1].splitlines(), b[1].splitlines()
    return len(x) == len(y) and all(x[i] == y[i] for i in range(len(x)) if i not in UNSTABLE)


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


class Serve:
    def __init__(self, top, env, log):
        self.p = subprocess.Popen([EMBED, "serve", "-"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=open(log, "w"), env=env, cwd=top, text=True, bufsize=1)
        self.q, self.pending = queue.Queue(), []
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.p.stdout:
            if line.startswith("\x1eLF "):
                try:
                    self.q.put(json.loads(line[4:]))
                except ValueError:
                    pass

    def send(self, cmd):
        self.p.stdin.write(cmd + "\n")
        self.p.stdin.flush()

    def wait(self, pred, timeout):
        for i, r in enumerate(self.pending):
            if pred(r):
                return self.pending.pop(i)
        end = time.time() + timeout
        while time.time() < end:
            try:
                r = self.q.get(timeout=max(0.0, end - time.time()))
            except queue.Empty:
                break
            if pred(r):
                return r
            self.pending.append(r)
        return None

    def check(self, cid, f, top, timeout=600):
        self.send(f"check {cid} {f} {top}")
        r = self.wait(lambda x: x.get("id") == cid, timeout)
        return None if r is None else (r.get("code"), r.get("out"))

    def stat(self):
        self.send("stat")
        return self.wait(lambda x: "rss_kb" in x, 60) or {}

    def close(self):
        self.p.kill()
        self.p.wait()


def symbols():
    out = subprocess.run(["nm", "-C", "-n", "--defined-only", EMBED], capture_output=True, text=True).stdout
    addrs, names = [], []
    for l in out.splitlines():
        p = l.split(" ", 2)
        if len(p) == 3 and p[1] in "tTwW":
            addrs.append(int(p[0], 16))
            names.append(p[2])
    return [addrs, names, 0, addrs[names.index("lf_lean_text_start")] if "lf_lean_text_start" in names else 0]


def name_of(syms, pc):
    pc -= syms[2]   # load bias of a PIE: runtime lf_lean_text_start minus its link-time address
    i = bisect.bisect_right(syms[0], pc) - 1
    return syms[1][i] if i >= 0 else hex(pc)


def report_pcs(s, syms, expect_taken):
    s.send("pcs")
    r = s.wait(lambda x: "pcs" in x, 30)
    if not r:
        check(False, "pcs answered")
        return
    a, z = r["lean_text"]
    syms[2] = a - syms[3] if syms[3] else 0
    taken = [pc for pc, w in r["pcs"] if w == 0]
    outside_taken = [pc for pc in taken if not (a <= pc < z)]
    refused = [(pc, w) for pc, w in r["pcs"] if w != 0]
    out4 = [pc for pc, w in refused if w == 4]
    wrong = [(pc, w) for pc, w in refused if not (a <= pc < z) and w not in (4, 6)]
    by = lambda pcs: sorted(((sum(1 for p in pcs if name_of(syms, p) == n), n) for n in {name_of(syms, p) for p in pcs}), reverse=True)
    print(f"  signals: {len(r['pcs'])}, taken {len(taken)}, refused {len(refused)} "
          f"(reason 4: {len(out4)}, others: {sorted({w for _, w in refused})})")
    print("  taken in: " + "; ".join(f"{c}x {n[:90]}" for c, n in by(taken)[:12]))
    if out4:
        print("  refused outside lean_text (4) in: " + "; ".join(f"{c}x {n[:90]}" for c, n in by(out4)[:10]))
    kc = [p for p in taken if any(k in name_of(syms, p) for k in ("rust_cache", "leanrt_kc_", "lr_kcache"))]
    print(f"  taken inside kcache code (replace_*<rust_cache>, rust_cache, leanrt_kc_find/insert/clear, Table): {len(kc)}")
    check(not outside_taken, f"no stop was taken outside lean_text ({len(outside_taken)})")
    check(not wrong, f"every refused signal outside lean_text has reason 4 (or 6: outside the code ranges) ({wrong[:3]})")
    check(len(taken) >= expect_taken, f"{len(taken)} stops taken (expected at least {expect_taken})")


def main():
    top = tempfile.mkdtemp(prefix="lfkcs-")
    src = open(os.path.join(HERE, "kcache/kdecide.lean")).read()
    open(os.path.join(top, "kdecide.lean"), "w").write(src)
    # the hammer: the same file with the kernel on the check thread (with Elab.async the decide runs in a
    # pool task, and the careful stop, which stops only the check thread, finds that thread waiting in libc)
    open(os.path.join(top, "kdecide_sync.lean"), "w").write("set_option Elab.async false\n" + src)
    hb = [("hb " + l if l.startswith(("def ", "theorem ")) else l) for l in src.splitlines()]
    open(os.path.join(top, "kdecide_hb.lean"), "w").write(HB_HEAD + "\n".join(hb) + "\n")
    env = dict(os.environ, LEANRT_KCACHE=MODE, LEAN_STACK_SIZE_KB="8192")
    syms = symbols()
    # undisturbed answers, in a process of their own
    s = Serve(top, env, os.path.join(top, "base.log"))
    s.wait(lambda r: r.get("ready"), 120)
    base = {f: s.check(i, f, top) for i, f in [(1, "kdecide.lean"), (2, "kdecide_hb.lean"), (5, "kdecide_sync.lean")]}
    again = [s.check(3 + i, "kdecide_hb.lean", top) for i in range(2)]
    s.close()
    # a command whose count differs between undisturbed runs is not compared (reported)
    global UNSTABLE
    lines = [(r or (None, ""))[1].splitlines() for r in [base["kdecide_hb.lean"]] + again]
    UNSTABLE = {i for i in range(len(lines[0])) if any(len(l) != len(lines[0]) or l[i] != lines[0][i] for l in lines[1:])}
    print(f"  undisturbed kdecide_hb, 3 runs: commands whose count varies on their own (not compared): "
          f"{sorted(UNSTABLE)} of {len(lines[0])} ({[l[i] for l in lines for i in sorted(UNSTABLE)]})", flush=True)
    print(f"  undisturbed ({MODE}): kdecide {base['kdecide.lean']}, kdecide_hb {base['kdecide_hb.lean'][1]!r}", flush=True)
    check(base["kdecide.lean"] is not None and base["kdecide.lean"][0] == 0 and base["kdecide_hb.lean"][0] == 0,
          "undisturbed runs answered with code 0")
    if KIND == "hold":
        env.update(LEANFAST_TEST_STOP_HOLD=str(STOPS + FAST), LEANFAST_TEST_STOP_HOLD_GAP_MS="300")
    s = Serve(top, env, os.path.join(top, "serve.log"))
    s.wait(lambda r: r.get("ready"), 120)
    s.send("policy park -")
    rss0 = s.stat()
    diffs, rss, n, cid, hammers, hammer_diffs, last = 0, [], 0, 100, 0, 0, 0
    rnd = random.Random(int(os.environ.get("LF_SEED", "1")))
    try:
        while n < STOPS + FAST:
            hammers += 1
            hid = cid = cid + 1
            s.send(f"check {hid} kdecide_sync.lean {top}")
            if KIND == "good":
                time.sleep(rnd.uniform(1.0, 8.0))
            else:
                time.sleep(0.5)
            s.send(f"kill {hid}")
            if KIND == "good":
                h = s.wait(lambda x: x.get("id") == hid, 120)
                if h is None or not (h.get("killed") or h.get("abandoned")):
                    print(f"  hammer {hid} ended before its stop ({h and h.get('code')}); again", flush=True)
                    continue
                n += 1
                stopped_at = f"stop {n}: killed {h.get('killed')}, abandoned {h.get('abandoned')}, attempts {h.get('attempts')}, refusals {h.get('refusals')}"
                rounds = [stopped_at]
            else:
                rounds = []
            while True:
                if KIND == "hold":
                    # the next hold of this hammer, or its end
                    got, done = 0, None
                    end = time.time() + 120
                    while time.time() < end:
                        s.send("held")
                        x = s.wait(lambda r: "held" in r, 10)
                        got = x["held"] if x else 0
                        if got > last:
                            break
                        got = 0
                        done = s.wait(lambda r: r.get("id") == hid, 0.01)
                        if done:
                            break
                        time.sleep(0.005)
                    if done or not got:
                        if done:
                            eq = same((done.get("code"), done.get("out")), base["kdecide_sync.lean"])
                            hammer_diffs += not eq and not done.get("killed")
                            print(f"  hammer {hid} ended: code {done.get('code')}, killed {done.get('killed')}, "
                                  f"resumes {done.get('resumes')}{'' if eq or done.get('killed') else ' DIFFERENT ANSWER'}", flush=True)
                        break
                    last = got
                    n += 1
                    if n > STOPS:
                        s.send(f"release {got}")
                        continue
                    rounds = [f"hold {n} (round {got})"]
                for f in ("kdecide.lean", "kdecide.lean", "kdecide_hb.lean"):
                    cid += 1
                    r = s.check(cid, f, top)
                    if not same(r, base[f]):
                        diffs += 1
                        rounds.append(f"{f} DIFFERS: {r!r:.300}")
                st = s.stat()
                rss.append((n, int(st.get("rss_kb", 0)), int(st.get("anon_kb", 0)), int(st.get("threads", 0))))
                rounds.append(f"rss {rss[-1][1] // 1024} MB, anon {rss[-1][2] // 1024} MB, threads {rss[-1][3]}")
                print("  " + "; ".join(rounds), flush=True)
                if KIND == "hold":
                    s.send(f"release {got}")
                else:
                    break
        if FAST:
            rounds = [f"after {FAST} more holds released at once"]
            for f in ("kdecide.lean", "kdecide.lean", "kdecide_hb.lean"):
                cid += 1
                r = s.check(cid, f, top)
                if not same(r, base[f]):
                    diffs += 1
                    rounds.append(f"{f} DIFFERS: {r!r:.300}")
            st = s.stat()
            rounds.append(f"rss {int(st.get('rss_kb', 0)) // 1024} MB, anon {int(st.get('anon_kb', 0)) // 1024} MB")
            print("  " + "; ".join(rounds), flush=True)
        check(diffs == 0, f"{KIND}, {MODE}: {n} stops, the checks after each gave the undisturbed output and heartbeats ({diffs} differ)")
        if KIND == "hold":
            check(hammer_diffs == 0, f"every released hammer that ran to its end answered as undisturbed ({hammers} hammers)")
        s.send("refusals")
        rf = s.wait(lambda x: "refusals" in x, 10)
        if rf:
            names = ["outside the code ranges", "defer count", "ref window", "task-manager lock", "outside lean_text", "counted lock"]
            print("  refused by reason: " + ", ".join(f"{a} {v}" for a, v in zip(names, rf["refusals"])), flush=True)
        report_pcs(s, syms, min(n, 4096))
        if len(rss) >= 2:
            k = rss[-1][0] - rss[0][0]
            print(f"  RSS {int(rss0.get('rss_kb', 0)) // 1024} MB at start, {rss[0][1] // 1024} MB after stop {rss[0][0]}, "
                  f"{rss[-1][1] // 1024} MB after stop {rss[-1][0]}: {(rss[-1][1] - rss[0][1]) / max(k, 1) / 1024:.1f} MB per stop "
                  f"(anon {(rss[-1][2] - rss[0][2]) / max(k, 1) / 1024:.1f} MB); threads {rss[0][3]} -> {rss[-1][3]}", flush=True)
    finally:
        s.close()
    if failures:
        print(f"{len(failures)} failed (logs: {top})")
        sys.exit(1)
    shutil.rmtree(top, ignore_errors=True)
    print("all ok")


main()
