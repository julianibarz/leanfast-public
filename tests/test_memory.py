#!/usr/bin/env python3
"""What an engine process keeps in memory after its checks (Linux: /proc/PID/smaps_rollup).

1. A check's garbage goes back to the system: half a second after a check that allocates much and keeps
   little, the process's anonymous memory is near what it was before.
2. The kept states have a budget (LEANFAST_STATE_MB) and go by check, the one used longest ago first: with
   room for one of two files, the second check pushes the first file's states out; the second is still
   continued from memory; the first is elaborated again and gives the same output.
3. A release request lets go of all states and the memory comes back; every file still gives stock's
   output afterwards.
4. Four checks at once, then release: the same.
5. The figure for a running check (`Engine.checkMemory`, asked for with `probeAfterMs`): of two checks at
   once, the one that sits in one command that allocates has the large figure, the one that goes through
   many quick commands a smaller one; both against a control that allocates nothing, probed alone.
7. A header state that is let go (`Image.release`) takes its index set with it, also after a check that
   used the set and left the lazy tables filled.
8. Header states go at a release (`Engine.releaseHeaders`, which the server's release at the soft limit
   calls): after checks of six files with six different headers, release gives back most of what they
   took, and a header is imported again afterwards with the same answer.
Every figure starts after the first small file's header has its library-search index set, which is built
in the background and kept while the header state is (some 60 MB for Init). A release lets go of that
state too: the base is measured after the next check has imported it again (`settle`).
6. Arrays of more than 64 MiB go back too (the toolchain's allocator keeps the first seven for good unless
   its arenas are widened, `widenArenas` in Engine.lean).
"""
import os, shutil, sys, tempfile, time
from lfharness import Engine, _run_stock

MB = 1024 * 1024
PRE = "set_option maxRecDepth 100000\nset_option maxHeartbeats 0\n"


def churn(tag):
    """Allocates some hundred megabytes while it is checked; the states it leaves are small."""
    return PRE + "".join(f"theorem {tag}{i} : ∀ a < 44, ∀ b < 44, (a * b + {i}) % 7 = (b * a + {i}) % 7 := by decide\n"
                         for i in range(6))


def proofs(tag, n=150):
    """States with proof terms of some size."""
    return "".join(
        f"theorem {tag}s{i} (a b c : Nat) (h : a + {i} ≤ b) (h2 : b < c) : a + {i} < c + 1 := by omega\n"
        f"theorem {tag}t{i} (xs ys : List Nat) : (xs ++ ys ++ [{i}]).length = ys.length + xs.length + 1 := by simp; omega\n"
        for i in range(n))


def grow(n=1500000):
    """One command that runs some seconds in the interpreter and holds more and more."""
    return ("def grow (n : Nat) : Nat := Id.run do\n  let mut acc : Array (List Nat) := #[]\n  for i in [0:n] do\n"
            "    let mut s := 0\n    for j in [0:10] do s := s + j * i\n    acc := acc.push [i, s, s + 1]\n"
            f"  return acc.size\n#eval grow {n}\n")


def anon_mb(pid):
    for line in open(f"/proc/{pid}/smaps_rollup"):
        if line.startswith("Anonymous:"):
            return int(line.split()[1]) / 1024


class Run:
    def __init__(self, top, tag, env=None):
        self.tag, self.failures, self.n = tag, [], 0
        self.work = os.path.join(top, tag)
        os.makedirs(self.work)
        old = {k: os.environ.get(k) for k in (env or {})}
        os.environ.update(env or {})
        self.eng = Engine(os.path.join(top, "store-" + tag))
        for k, v in old.items():
            if v is None: del os.environ[k]
            else: os.environ[k] = v
        self.dirs = {}

    def dir_of(self, name, text):
        """One directory per file name: `t.lean` in it holds the text."""
        d = self.dirs.setdefault(name, os.path.join(self.work, name))
        os.makedirs(d, exist_ok=True)
        open(os.path.join(d, "t.lean"), "w").write(text)
        return d

    def ok(self, cond, what):
        print(f"{'ok  ' if cond else 'FAIL'} [{self.tag}] {what}", flush=True)
        if not cond: self.failures.append(f"[{self.tag}] {what}")

    def judge(self, label, d, got, want=None):
        exp = _run_stock("t.lean", d)
        st = got.get("stats", {})
        same = "decline" not in got and got["code"] == exp["code"] and got["out"] == exp["out"]
        seen = {k: st.get(k) for k in (want or {})}
        self.ok(same and seen == (want or {}),
                f"{label}: {'same as stock' if same else 'DIFFERS from stock'}; replayed={st.get('replayed')} "
                f"reelab={st.get('reelab')} stateHits={st.get('stateHits')} of {st.get('cmds')} commands, "
                f"states {st.get('stateBytes', 0) / MB:.1f} MB" + (f"; want {want}, got {seen}" if seen != (want or {}) else ""))
        return st

    def check(self, label, name, text, want=None):
        d = self.dir_of(name, text)
        return self.judge(label, d, self.eng.check("t.lean", cwd=d, timeout=900), want)

    def await_indexes(self):
        """Waits until the library-search index set of every header state is built: it is kept for the
        life of the process (`Image.primeIndexes`), so it belongs to the base the figures start from."""
        d = os.path.join(self.work, "_indexes")
        os.makedirs(d, exist_ok=True)
        open(os.path.join(d, "_leanfast_indexes.lean"), "w").write("")
        self.eng.check("_leanfast_indexes.lean", cwd=d, timeout=900)

    def release(self):
        return self.eng._ask({"op": "release"}, 120)

    def settle(self):
        """The memory with nothing kept but the header state every file here starts from: release lets go
        of header states too, and the next check would import that one again."""
        self.release()
        self.eng.check("t.lean", cwd=self.dirs["tiny"], timeout=900)
        self.await_indexes()
        return self.mem()

    def mem(self, wait=0.5):
        time.sleep(wait)
        return anon_mb(self.eng.p.pid)


def main():
    if not os.path.exists("/proc/self/smaps_rollup"):
        print("skipped: no /proc/PID/smaps_rollup here")
        return
    top = tempfile.mkdtemp(prefix="lfmem-")
    failures = []

    r = Run(top, "garbage")
    r.check("a first small file", "tiny", "theorem tiny : True := trivial\n")
    base = r.settle()
    st = r.check("a file that allocates much and keeps little", "churn", churn("c"))
    after = r.mem()
    r.ok(after - base < 60, f"half a second after it: {after:.0f} MB, before it {base:.0f} MB")
    r.release()
    freed = r.mem()
    r.ok(freed - base < 25, f"after release: {freed:.0f} MB")
    failures += r.failures; r.eng.close()

    texts = {n: proofs(n) for n in "AB"}
    cmds = 301
    r = Run(top, "measure")
    size = r.check("file A, to see what its states are estimated at", "A", texts["A"]).get("stateBytes", 0) / MB
    failures += r.failures; r.eng.close()

    # room for one of the two files: the second check pushes the states of the first out
    r = Run(top, "budget", env={"LEANFAST_STATE_MB": str(max(1, round(1.6 * size)))})
    for n in "AB":
        r.check(f"file {n}", n, texts[n])
    r.check("B again: continued from memory", "B", texts["B"] + "theorem b_new : True := trivial\n",
            dict(replayed=cmds - 1, reelab=0))
    r.check("A again: its states were pushed out, elaborated again", "A", texts["A"] + "theorem a_new : True := trivial\n",
            dict(replayed=0, reelab=cmds - 1))
    r.check("A once more: continued from memory", "A", texts["A"] + "theorem a_newer : True := trivial\n",
            dict(replayed=cmds - 1, reelab=0))
    r.check("B once more: pushed out by A, elaborated again", "B", texts["B"] + "theorem b_newer : True := trivial\n",
            dict(replayed=0, reelab=cmds - 1))
    failures += r.failures; r.eng.close()

    r = Run(top, "release")
    r.check("a first small file", "tiny", "theorem tiny : True := trivial\n")
    base = r.settle()
    for n in "AB":
        r.check(f"file {n}", n, texts[n])
    held = r.mem()
    got = r.release()
    freed = r.mem()
    r.ok(got.get("states") == 0 and got.get("released", 0) > 20 * MB,
         f"release let go of {got.get('released', 0) / MB:.1f} MB of states, {got.get('states')} left")
    r.ok(held - base > 20 and freed - base < 12, f"memory: before {base:.0f} MB, with the states {held:.0f} MB, "
         f"after release {freed:.0f} MB")
    r.check("A after release: elaborated again", "A", texts["A"], dict(replayed=0, reelab=cmds))
    r.check("A once more: from memory", "A", texts["A"], dict(replayed=cmds, reelab=0))
    failures += r.failures; r.eng.close()

    r = Run(top, "at once")
    r.check("a first small file", "tiny", "theorem tiny : True := trivial\n")
    base = r.settle()
    items = [("A", texts["A"]), ("B", texts["B"]), ("churn1", churn("x")), ("churn2", churn("y"))]
    dirs = [r.dir_of(n, t) for n, t in items]
    for (n, _), d, got in zip(items, dirs, r.eng.check_many([("t.lean", d, {}) for d in dirs], timeout=900)):
        r.judge(f"{n}, with three others at once", d, got)
    held = r.mem()
    r.release()
    freed = r.mem()
    r.ok(freed - base < 30, f"memory: before {base:.0f} MB, after four checks at once {held:.0f} MB, "
         f"after release {freed:.0f} MB")
    failures += r.failures; r.eng.close()

    # 7. a header state that is let go takes its index set with it
    r = Run(top, "header release")
    base = r.mem()
    r.check("a first small file", "tiny", "theorem tiny : True := trivial\n")
    r.await_indexes()
    # installs the set in the process-wide references, and fills the lazy tables for this state
    r.check("a file that searches the library", "search", "example (a b : Nat) (h : a < b) : a ≤ b := by exact?\n")
    held = r.mem()
    got = r.eng._ask({"op": "releaseHeaders"}, 120)
    freed = r.mem(1.0)
    r.ok(got.get("freed", 0) >= 1 and held - base > 30 and freed - base < 25,
         f"before any header {base:.0f} MB, with the Init state and its index set {held:.0f} MB, after "
         f"releasing it ({got}) {freed:.0f} MB")
    failures += r.failures; r.eng.close()

    r = Run(top, "meter")
    r.check("a first small file", "tiny", "theorem tiny : True := trivial\n")
    r.await_indexes()
    # The bar is a ratio against a control that allocates next to nothing, probed alone first in the same
    # process, not a speed: under load (25 to 30 on 4 cores here) the allocating command can get little
    # processor time in 2.5 s, so its own figure only has to be clear of the noise (8 MB, and 4 times the
    # control's). The control is alone because the figure is the process's growth since the oldest
    # running command of the check began: a check that sits in one long command beside the allocating one
    # is charged with its growth (measured: 22 MB beside 31), which is why the server's per-check limits
    # count what a check's own threads touched instead. The check of quick commands is charged with some
    # of the allocating one's growth too, while one of its commands runs (measured: 10 to 16 MB beside
    # 31 to 33): it only has to be clearly below.
    quiet = "#eval IO.sleep 3000\ntheorem quiet : True := trivial\n"
    qd = r.dir_of("quiet", quiet)
    got = r.eng.check_many([("t.lean", qd, {"probeAfterMs": 2500})], timeout=900)[0]
    r.judge("quiet, alone", qd, got)
    still = got.get("probe")
    items = [("grow", grow()), ("A", texts["A"])]
    dirs = [r.dir_of(n, t) for n, t in items]
    replies = r.eng.check_many([("t.lean", d, {"probeAfterMs": 2500}) for d in dirs], timeout=900)
    for (n, _), d, got in zip(items, dirs, replies):
        r.judge(f"{n}, with the other at once", d, got)
    big, small = (got.get("probe") for got in replies)
    mb = lambda v: "-" if v is None else round(v / MB, 1)
    r.ok(big is not None and big > 8 * MB and big >= 4 * max(still or 0, MB) and (small is None or small < big * 0.7),
         f"after 2.5 s the check in one allocating command is put at {mb(big)} MB, the one with quick "
         f"commands at {mb(small)} MB; the one that sleeps, alone before them, at {mb(still)} MB")
    failures += r.failures; r.eng.close()

    r = Run(top, "large arrays")
    r.check("a first small file", "tiny", "theorem tiny : True := trivial\n")
    base = r.settle()
    for i in range(3):
        r.check(f"a 160 MB array, check {i + 1}", f"big{i}", f"-- {i}\n#eval (Array.range 20000000).size\n")
    after = r.mem()
    r.ok(after - base < 60, f"after three checks that each held a 160 MB array: {after:.0f} MB, before them {base:.0f} MB")
    failures += r.failures; r.eng.close()

    r = Run(top, "headers")
    r.check("a first small file", "tiny", "theorem tiny : True := trivial\n")
    base = r.settle()
    mods = ["Lean.Elab.Tactic.Omega", "Lean.Meta.Tactic.Simp", "Lean.Elab.Deriving.DecEq", "Lean.Server",
            "Lean.Compiler.LCNF", "Lean.Widget"]
    for i, m in enumerate(mods):
        r.check(f"header {i + 1}: import {m}", f"h{i}", f"import {m}\ntheorem h{i} : True := trivial\n")
    # their index sets are built in the background: all of them first, then the release
    r.await_indexes()
    held = r.mem()
    got = r.release()
    freed = r.mem()
    r.ok(held - base > 200 and freed - base < (held - base) / 3,
         f"memory: before {base:.0f} MB, with six header states {held:.0f} MB, after release {freed:.0f} MB "
         f"(released {got.get('released', 0) / MB:.0f} MB)")
    r.check("header 1 again after release", "h0", f"import {mods[0]}\ntheorem h0 : True := trivial\n")
    failures += r.failures; r.eng.close()

    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
