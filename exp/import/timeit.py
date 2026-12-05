#!/usr/bin/env python3
"""timeit.py [-n N] LABEL CMD...: wall, user and system time and peak RSS of a command (median of N)."""
import os, resource, subprocess, sys, time
args = sys.argv[1:]
n = 1
if args[0] == "-n":
    n = int(args[1]); args = args[2:]
label, cmd = args[0], args[1:]
rows = []
for _ in range(n):
    t0 = time.monotonic()
    pid = os.fork()
    if pid == 0:
        os.execvp(cmd[0], cmd)
    _, status, ru = os.wait4(pid, 0)
    rows.append((time.monotonic() - t0, ru.ru_utime, ru.ru_stime, ru.ru_maxrss, os.waitstatus_to_exitcode(status)))
rows.sort()
w, u, s, rss, code = rows[len(rows) // 2]
print(f"{label}: wall {w:.3f} s (min {rows[0][0]:.3f}, max {rows[-1][0]:.3f}, n={n}), user {u:.2f}, sys {s:.2f}, peak rss {rss/1024:.0f} MB, exit {code}", flush=True)
