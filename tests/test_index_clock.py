#!/usr/bin/env python3
"""Deterministic tests of discrhook.c's simulated clock; no Lean or Mathlib needed.

  python3 tests/test_index_clock.py       (CC defaults to cc)

Compiles the actual clock/accounting section with a fake monotonic clock and scalar Lean stubs.
"""
import os
from pathlib import Path
import shlex
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent

PREFIX = r"""
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#define LEAN_EXPORT
typedef void lean_object;
static lean_object *lean_box(uintptr_t n) { return (lean_object *)n; }
"""

HARNESS = r"""
static uint64_t tick;
static uint64_t check_id;

uint64_t lf_tm_current(void) { return check_id; }

int clock_gettime(int clock, struct lf_ix_timespec *t) {
    (void)clock;
    t->tv_sec = tick / 1000000000u;
    t->tv_nsec = tick % 1000000000u;
    return 0;
}

static void at(uint64_t ns) { tick = ns - 2; }

static void reset(void) {
    lf_ix_install(11, 22, 0, 0, 100, 200);
    lf_ix_begin(check_id);
    at(1000);
}

static void command(uint64_t ns, uint64_t pos) {
    at(ns);
    lf_ix_command(check_id, pos);
}

static uint64_t use(uint64_t ns, uint32_t bit, uint64_t branch, uint64_t pos) {
    at(ns);
    return lf_ix_first(bit, bit, branch, pos);
}

static void cases(void) {
    reset();
    command(1000, 10);
    assert(use(1001, LF_IX_EXACT, 0, 10) == 11);
    command(1010, 20);
    /* Stock's synchronous build ended at 1101; the theorem starts at 1111. */
    assert(use(1011, LF_IX_EXACT, 101, 20) == 0);
    /* A later search in the same branch, and a second theorem, stay past the end. */
    assert(use(1012, LF_IX_EXACT, 101, 20) == 0);
    command(1013, 30);
    assert(use(1014, LF_IX_EXACT, 103, 30) == 0);

    reset();
    command(1000, 10);
    assert(use(1001, LF_IX_EXACT, 101, 10) == 11);
    command(1010, 20);
    /* The main thread really races the earlier asynchronous theorem's build. */
    assert(use(1011, LF_IX_EXACT, 0, 20) == 11);
    assert(use(1012, LF_IX_EXACT, 0, 20) == 0);

    reset();
    command(1000, 10);
    assert(use(1001, LF_IX_EXACT, 101, 10) == 11);
    command(1010, 20);
    /* A theorem spawned during that build waits for the occupied pool. */
    assert(use(1011, LF_IX_EXACT, 103, 20) == 0);

    reset();
    command(1000, 10);
    assert(use(1001, LF_IX_EXACT, 0, 10) == 11);
    command(1010, 20);
    assert(use(1011, LF_IX_RW, 101, 20) == 22);
    command(1020, 30);
    /* Both the inherited 100 ns and the remaining pool wait must be retained. */
    assert(use(1021, LF_IX_RW, 103, 30) == 0);
    assert(use(1022, LF_IX_EXACT, 103, 30) == 0);

    reset();
    command(1000, 10);
    assert(use(1001, LF_IX_EXACT, 0, 10) == 11);
    /* Main-thread work after a theorem's spawn cannot move its spawn time forward. */
    command(1010, 20);
    command(1012, 30);
    assert(use(1013, LF_IX_RW, 0, 30) == 22);
    assert(use(1014, LF_IX_RW, 101, 20) == 22);

    reset();
    command(1000, 10);
    assert(use(1001, LF_IX_EXACT, 0, 10) == 11);
    /* Command snapshots wrap without losing the matching command's delay. */
    for (uint64_t i = 1; i <= LF_IX_COMMANDS + 3; i++) command(1010 + i, 10 + i);
    assert(use(1050, LF_IX_EXACT, 101, 10 + LF_IX_COMMANDS + 3) == 0);
    lf_ix_mark(check_id, LF_IX_RW);
    assert(use(1051, LF_IX_RW, 103, 10 + LF_IX_COMMANDS + 3) == 0);
    lf_ix_end(check_id);
}

int main(void) {
    cases();
    check_id = 7;
    cases();
    puts("12 simulated-clock cases passed (standalone and registered check)");
}
"""


def main():
    source = (ROOT / "lean" / "discrhook.c").read_text()
    clock = source[source.index("enum { LF_IX_EXACT"):source.index("static uint64_t lf_ix_hb(void)")]
    with tempfile.TemporaryDirectory(prefix="lf-index-clock-") as tmp:
        src, exe = Path(tmp) / "clock.c", Path(tmp) / "clock"
        src.write_text(PREFIX + clock + HARNESS)
        subprocess.run(shlex.split(os.environ.get("CC", "cc")) +
                       ["-std=c11", "-Wall", "-Wextra", "-Werror", "-Wno-unused-variable", str(src), "-o", str(exe)], check=True)
        subprocess.run([str(exe)], check=True)


if __name__ == "__main__":
    main()
