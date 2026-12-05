#!/usr/bin/env python3
"""Item 4: N different files at once in one process on one engine.

  bench.py [--reps R] [--ns 1,2,4] FILE...     (files from tests/elab, all with the header `import Lean`)

Prints: outputs against sequential and against stock, wall and CPU per N, and memory against
N separate `lfengine check` processes started at the same moment.
"""
import os, statistics, subprocess, sys, threading, time
from drive import ELAB, ENGINE, SYSROOT, Embed, smaps, stock


def cpu(st):
    return st["utime_ms"] + st["stime_ms"]


def separate_processes(files):
    """N `lfengine check` processes at once: wall, CPU, and peak of the summed memory figures."""
    env = dict(os.environ, LEANFAST_SYSROOT=SYSROOT)
    t0 = time.time()
    ps = [subprocess.Popen([ENGINE, "check", "-", f], cwd=ELAB, env=env, stdout=subprocess.PIPE,
                           stderr=subprocess.DEVNULL) for f in files]
    peak = {}
    done = threading.Event()

    def sample():
        while not done.is_set():
            tot = {}
            for p in ps:
                for k, v in smaps(p.pid).items():
                    tot[k] = tot.get(k, 0) + v
            for k, v in tot.items():
                peak[k] = max(peak.get(k, 0), v)
            time.sleep(0.02)

    th = threading.Thread(target=sample)
    th.start()
    outs, ucpu = [], 0.0
    for p in ps:
        outs.append(p.stdout.read().decode("utf-8", "replace"))
        _, status, ru = os.wait4(p.pid, 0)
        p.returncode = os.waitstatus_to_exitcode(status)
        ucpu += (ru.ru_utime + ru.ru_stime) * 1e3
    wall = (time.time() - t0) * 1e3
    done.set()
    th.join()
    return {"wall_ms": wall, "cpu_ms": ucpu, "peak_kb": peak, "outs": outs, "codes": [p.returncode for p in ps]}


def main():
    args = sys.argv[1:]
    reps, ns = 3, [1, 2, 4]
    while args and args[0].startswith("--"):
        a = args.pop(0)
        if a == "--reps": reps = int(args.pop(0))
        elif a == "--ns": ns = [int(x) for x in args.pop(0).split(",")]
    files = args
    os.chdir(ELAB)
    for f in files:
        head = [l for l in open(f) if l.startswith(("import", "module", "prelude"))]
        assert head == ["import Lean\n"], (f, head)
    truth = {f: stock(f, ELAB) for f in files}

    e = Embed(cwd=ELAB)
    warm = "/tmp/lf-embed-warm.lean"
    open(warm, "w").write("import Lean\n")
    t0 = time.time()
    e.check(0, warm)
    st_import = e.stat()
    print("import Lean (once): %.0f ms, rss %d MB (anon %d, file %d)" % (
        (time.time() - t0) * 1e3, st_import["rss_kb"] >> 10, st_import["anon_kb"] >> 10, st_import["file_kb"] >> 10))

    # first touch of each file (page faults, lazy initialisation): not timed
    for i, f in enumerate(files):
        e.check(100 + i, f)

    # sequential reference
    seq = {}
    for i, f in enumerate(files):
        runs = []
        for r in range(reps):
            c0 = cpu(e.stat())
            res = e.check(1000 + 10 * i + r, f)
            runs.append((res["ms"], cpu(e.stat()) - c0, res))
        seq[f] = {"ms": statistics.median(x[0] for x in runs), "cpu": statistics.median(x[1] for x in runs),
                  "out": runs[0][2]["out"], "code": runs[0][2]["code"]}
        same_runs = all(x[2]["out"] == seq[f]["out"] and x[2]["code"] == seq[f]["code"] for x in runs)
        same_stock = seq[f]["out"] == truth[f]["out"] and seq[f]["code"] == truth[f]["code"]
        print("seq %-32s %7.0f ms  cpu %7.0f ms  stock %5.0f ms  repeat-identical=%s  equals-stock=%s" % (
            f, seq[f]["ms"], seq[f]["cpu"], truth[f]["secs"] * 1e3, same_runs, same_stock))

    print("\n N | wall ms | sum of sequential ms | speed-up | cpu ms | sum of sequential cpu | identical to sequential | to stock")
    for n in ns:
        group = files[:n]
        walls, cpus, same, same_stock = [], [], True, True
        for r in range(reps):
            c0 = cpu(e.stat())
            t0 = time.time()
            for i, f in enumerate(group):
                e.start(5000 + 100 * n + 10 * r + i, f)
            res = [e.result(5000 + 100 * n + 10 * r + i) for i in range(n)]
            walls.append((time.time() - t0) * 1e3)
            cpus.append(cpu(e.stat()) - c0)
            for f, x in zip(group, res):
                same &= x["out"] == seq[f]["out"] and x["code"] == seq[f]["code"]
                same_stock &= x["out"] == truth[f]["out"] and x["code"] == truth[f]["code"]
        w, c = statistics.median(walls), statistics.median(cpus)
        sw, sc = sum(seq[f]["ms"] for f in group), sum(seq[f]["cpu"] for f in group)
        print(" %d | %7.0f | %20.0f | %8.2f | %6.0f | %21.0f | %s | %s" % (n, w, sw, sw / w, c, sc, same, same_stock))
    st = e.stat()
    print("\nembedded process after all runs: rss %d MB (anon %d, file %d), peak %d MB, threads %d, leaked stdout lines %d" % (
        st["rss_kb"] >> 10, st["anon_kb"] >> 10, st["file_kb"] >> 10, st["hwm_kb"] >> 10, st["threads"], len(e.leaked)))
    e.close()

    # memory and time: one fresh embedded process against N separate engine processes, same N files
    print("\n N | one process: wall ms, cpu ms, peak Rss / Pss / anon MB | N processes: wall ms, cpu ms, peak sum Rss / Pss / anon MB")
    for n in ns:
        group = files[:n]
        e = Embed(cwd=ELAB)
        peak = {}
        done = threading.Event()

        def sample():
            while not done.is_set():
                for k, v in smaps(e.p.pid).items():
                    peak[k] = max(peak.get(k, 0), v)
                time.sleep(0.02)

        th = threading.Thread(target=sample)
        th.start()
        t0 = time.time()
        e.check(0, warm)
        for i, f in enumerate(group):
            e.start(1 + i, f)
        for i in range(n):
            e.result(1 + i)
        wall = (time.time() - t0) * 1e3
        c = cpu(e.stat())
        done.set()
        th.join()
        e.close()
        sp = separate_processes(group)
        ok = all(o == truth[f]["out"] for o, f in zip(sp["outs"], group))
        mb = lambda d, k: d.get(k, 0) >> 10
        print(" %d | %6.0f %6.0f  %5d / %5d / %5d | %6.0f %6.0f  %5d / %5d / %5d  (outputs equal stock: %s)" % (
            n, wall, c, mb(peak, "Rss"), mb(peak, "Pss"), mb(peak, "Pss_Anon"),
            sp["wall_ms"], sp["cpu_ms"], mb(sp["peak_kb"], "Rss"), mb(sp["peak_kb"], "Pss"), mb(sp["peak_kb"], "Pss_Anon"), ok))


if __name__ == "__main__":
    main()
