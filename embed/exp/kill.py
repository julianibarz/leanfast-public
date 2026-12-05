#!/usr/bin/env python3
"""Item 5(ii): stop check threads by force at random instants and see what is left of the process.

  kill.py [--n N] [--blind] [--mode park|escape] [--seed S]

Each round starts one check, calls Engine::kill after a random delay (no cancel first), then asks
whether the process is still usable: the runtime probe must answer and a small check must give its
normal output. A process that fails either is counted and replaced.
"""
import os, random, subprocess, sys, time
from drive import ELAB, HERE, Embed, stock

CASES = os.path.join(HERE, "cases")
WORK = [(CASES, "stress_mix.lean"), (CASES, "long_decide.lean"), (CASES, "long_simp.lean"), (CASES, "long_interp.lean"),
        (ELAB, "partial_fixpoint_aeneas2.lean"), (ELAB, "sym_arith_reify.lean"), (ELAB, "grind_field_panic.lean"),
        (ELAB, "tactic_config.lean")]


def main():
    args = sys.argv[1:]
    n, blind, mode, seed = 60, False, "park", 1
    while args:
        a = args.pop(0)
        if a == "--n": n = int(args.pop(0))
        elif a == "--blind": blind = True
        elif a == "--mode": mode = args.pop(0)
        elif a == "--seed": seed = int(args.pop(0))
    rnd = random.Random(seed)
    want = stock("pool_user.lean", CASES)
    tally = {"killed": 0, "abandoned": 0, "finished": 0, "unhealthy": 0, "wrong": 0, "died": 0}
    attempts, refusals, kill_ms = [], [], []
    per = {}
    e, first, rounds_in_proc = None, None, 0
    for i in range(n):
        if e is None:
            e = Embed(cwd="/")
            e.cmd("policy %s -%s" % (mode, " blind" if blind else ""))
            e.check(10**6 + i, "pool_user.lean", CASES)
            first, rounds_in_proc = e.stat(), 0
        cwd, f = WORK[rnd.randrange(len(WORK))]
        delay = rnd.uniform(0.02, 1.5)
        stage = "start"
        try:
            e.start(i, f, cwd)
            time.sleep(delay)
            e.cmd("kill %d" % i)
            stage = "waiting for the killed check to return"
            r = e.result(i, 30)
            key = "killed" if r["killed"] else "abandoned" if r["abandoned"] else "finished"
            tally[key] += 1
            attempts.append(r["attempts"]); refusals.append(r["refusals"] + r["resumes"])
            p = per.setdefault(f, {"killed": 0, "abandoned": 0, "finished": 0, "attempts": 0, "refusals": 0, "resumes": 0})
            p[key] += 1
            for k in ("attempts", "refusals", "resumes"):
                p[k] += r[k]
            if r["killed"]:
                kill_ms.append(r["kill_ms"])
            rounds_in_proc += 1
            stage = "probe after %s (%s at %.2f s)" % (key, f, delay)
            e.cmd("healthy 2000")
            ok = e.expect(lambda r: "healthy" in r, 30)["healthy"]
            if not ok:
                tally["unhealthy"] += 1
                raise RuntimeError("probe did not answer after round %d (%s killed at %.2f s: %s)" % (i, f, delay, key))
            stage = "follow-up check after %s (%s at %.2f s)" % (key, f, delay)
            got = e.check(10**6 + i, "pool_user.lean", CASES, timeout=30)
            if got["fallback"] or got["out"] != want["out"] or got["code"] != want["code"]:
                tally["wrong"] += 1
                raise RuntimeError("follow-up check wrong after round %d (%s): %r" % (i, f, got))
        except (RuntimeError, TimeoutError, EOFError) as ex:
            if not isinstance(ex, RuntimeError):
                tally["died"] += 1
            print("  FAILURE in round %d, %s: %s: %s" % (i, stage, type(ex).__name__, ex))
            dump = os.environ.get("LF_DUMP")
            if dump and e.alive():
                # every thread's stack, for the post-mortem
                with open(os.path.join(dump, "hang-%d-%d.txt" % (os.getpid(), i)), "w") as out:
                    subprocess.run(["gdb", "-p", str(e.p.pid), "-batch", "-ex", "thread apply all bt 14"],
                                   stdout=out, stderr=subprocess.DEVNULL, timeout=300)
            e.p.kill()
            e = None
    if e is not None:
        last = e.stat()
        print("  last process: %d rounds, threads %d -> %d, rss %d -> %d MB, anon %d -> %d MB" % (
            rounds_in_proc, first["threads"], last["threads"], first["rss_kb"] >> 10, last["rss_kb"] >> 10,
            first["anon_kb"] >> 10, last["anon_kb"] >> 10))
        e.p.kill()
    for f, p in sorted(per.items()):
        print("  %-32s %s" % (f, p))
    kill_ms.sort()
    med = kill_ms[len(kill_ms) // 2] if kill_ms else float("nan")
    print("mode %s%s, %d rounds: %s" % (mode, " blind" if blind else " careful", n, tally))
    print("  stop signals per round: mean %.1f, max %d; refused or resumed: mean %.1f, max %d; signal-to-stop ms median %.2f max %.2f" % (
        sum(attempts) / max(1, len(attempts)), max(attempts or [0]), sum(refusals) / max(1, len(refusals)),
        max(refusals or [0]), med, kill_ms[-1] if kill_ms else float("nan")))


if __name__ == "__main__":
    main()
