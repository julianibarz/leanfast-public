#!/usr/bin/env python3
"""The guards on the process memory figures (Engine.lean `saneBytes`, Export.lean `toU64`), evaluated by stock
`lean` against the engine's build (`#guard`).

  LF_BUILD=lean/build python3 tests/test_memory_guard.py

A count above 2^62 is no byte count of this process (mimalloc's committed count below zero reads as nearly
2^64) and counts as 0; a figure handed to the host as UInt64 saturates instead of wrapping.
"""
import os, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
LEAN = os.environ.get("LEAN", "/home/claude/tc/lean-4.33.1-linux/bin/lean")
BUILD = os.path.abspath(os.environ.get("LF_BUILD", os.path.join(HERE, "../lean/build")))

TEXT = """import Leanfast.Export
open Leanfast
#guard saneBytes 0 == 0
#guard saneBytes (1600 * 1024 * 1024) == 1600 * 1024 * 1024
#guard saneBytes (2 ^ 62) == 2 ^ 62
#guard saneBytes (2 ^ 62 + 1) == 0
-- the status figure read on macOS, and a committed count of -1 GiB as size_t
#guard saneBytes 18446744064575635000 == 0
#guard saneBytes (2 ^ 64 - 2 ^ 30) == 0
#guard Export.toU64 0 == 0
#guard Export.toU64 (2 ^ 62) == 4611686018427387904
#guard Export.toU64 (2 ^ 64 - 1) == 18446744073709551615
#guard Export.toU64 (2 ^ 64) == 18446744073709551615
#guard Export.toU64 (2 ^ 70 + 3) == 18446744073709551615
"""


def main():
    d = tempfile.mkdtemp(prefix="lfmemguard-")
    open(os.path.join(d, "g.lean"), "w").write(TEXT)
    p = subprocess.run([LEAN, "g.lean"], cwd=d, capture_output=True, env=dict(os.environ, LEAN_PATH=BUILD))
    out = (p.stdout + p.stderr).decode()
    print(out, end="")
    print("all ok" if p.returncode == 0 and not out.strip() else "FAILED")
    sys.exit(0 if p.returncode == 0 and not out.strip() else 1)


main()
