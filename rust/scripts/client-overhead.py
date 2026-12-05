#!/usr/bin/env python3
"""Wall time of `leanfast FILE` on a cache hit, against a server that is already running.

usage: client-overhead.py CLIENT CONFIG FILE [N]

Runs the client once to fill the cache, then N times (default 500), and N times `true` as the cost of
starting any process from this script. Prints medians and the difference.
"""
import os
import shutil
import sys
import time


def spawn_ms(argv, env):
    devnull = os.open(os.devnull, os.O_WRONLY)
    try:
        t0 = time.perf_counter_ns()
        pid = os.posix_spawn(argv[0], argv, env, file_actions=[(os.POSIX_SPAWN_DUP2, devnull, 1)])
        _, status = os.waitpid(pid, 0)
        return (time.perf_counter_ns() - t0) / 1e6, os.waitstatus_to_exitcode(status)
    finally:
        os.close(devnull)


def series(name, argv, env, n):
    ms = sorted(spawn_ms(argv, env)[0] for _ in range(n))
    print(f"{name:26s} n={n}  min {ms[0]:7.3f}  median {ms[n // 2]:7.3f}  p95 {ms[int(n * 0.95)]:7.3f}  max {ms[-1]:7.3f}  (ms)")
    return ms[n // 2]


def main():
    if len(sys.argv) < 4:
        sys.exit(__doc__)
    client, config, file = (os.path.abspath(a) for a in sys.argv[1:4])
    n = int(sys.argv[4]) if len(sys.argv) > 4 else 500
    env = {k: v for k, v in os.environ.items() if not k.startswith("LEANFAST_")}
    env["LEANFAST_CONFIG"] = config
    env["LEANFAST_DEBUG"] = "1"
    os.chdir(os.path.dirname(file))
    argv = [client, os.path.basename(file)]
    _, code = spawn_ms(argv, env)
    print(f"exit code {code}; a line 'leanfast: running stock lean' above means the server did not answer")
    del env["LEANFAST_DEBUG"]
    base = series("true", [shutil.which("true")], env, n)
    hit = series("leanfast FILE (cache hit)", argv, env, n)
    print(f"client overhead on a hit: {hit - base:.3f} ms over starting a process")


main()
