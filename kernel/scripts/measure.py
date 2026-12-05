#!/usr/bin/env python3
"""Run a command; print wall, user+sys CPU and peak RSS (largest single process) as one line on stderr."""
import os, sys, time, resource

def main():
    argv = sys.argv[1:]
    if not argv:
        sys.exit("usage: measure.py CMD [ARGS...]")
    t0 = time.monotonic()
    pid = os.fork()
    if pid == 0:
        try:
            os.execvp(argv[0], argv)
        except OSError as e:
            sys.stderr.write(f"measure: {e}\n")
            os._exit(127)
    _, status, ru = os.wait4(pid, 0)
    wall = time.monotonic() - t0
    code = os.waitstatus_to_exitcode(status)
    sys.stderr.write(
        f"[measure] exit={code} wall={wall:.2f}s user={ru.ru_utime:.2f}s sys={ru.ru_stime:.2f}s "
        f"cpu={ru.ru_utime + ru.ru_stime:.2f}s maxrss={ru.ru_maxrss / 1024:.0f}MiB\n")
    sys.exit(code if code >= 0 else 128 - code)

main()
