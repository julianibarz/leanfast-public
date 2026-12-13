#!/usr/bin/env python3
"""A check on a warm header must not crash when a later header registered more environment extensions.

  LEAN_PATH=<FC workspace's lake env LEAN_PATH> python3 tests/test_check_late_extension.py

A warm header's environment is sized to the extension registry at its import. Checking a file that imports
FormalConjecturesUtil registers FC's extensions and attributes (`initialize`) process-wide; the global
attribute map then reaches them from a file on the older Mathlib-only header (`@[category ...]`), whose
environment has no slot for them ("invalid environment extension has been accessed", then a crash). Every
answer must have stock's exit code, the server must stay up and never log that panic; output differences
are printed (stdout is compared in full only with LF_LATE_STRICT=1, where FC's module-docstring warning may
move: stock itself gives it at varying commands).
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

import test_crash as tc
from lfharness import same_but_position

# stock gives this one at varying commands (FC linter race): the equality contract lets it move
MOVABLE = ["?This file has no module docstring"]

BASE = os.environ.get("LF_LATE_BASE", "Mathlib.Data.Nat.Basic")
LATE = os.environ.get("LF_LATE_IMPORT", "FormalConjecturesUtil")


def main():
    top = Path(tempfile.mkdtemp(prefix="lf-late-ext-"))
    files = {
        "warm.lean": f"import {BASE}\nexample : 1 + 1 = 2 := rfl\n",
        "late.lean": f"import {LATE}\nexample : True := trivial\n",
        "attr.lean": f"import {BASE}\n@[category research open]\ntheorem lf_late_attr : 1 + 1 = 2 := rfl\n",
        "attr2.lean": f"import {BASE}\ntheorem lf_late_attr2 : 2 = 2 := rfl\nattribute [category test] lf_late_attr2\n",
        "after.lean": f"import {BASE}\nexample : 2 + 2 = 4 := rfl\n",
    }
    for name, text in files.items():
        (top / name).write_text(text)
    stock = {}
    for name in files:
        r = subprocess.run([tc.LEAN, name], cwd=top, capture_output=True, timeout=600)
        stock[name] = (r.returncode, r.stdout)
    s = tc.Servers(str(top))
    cfg = json.load(open(s.cfg))
    cfg.update(concurrency=1, warm_headers=4)  # one engine, so the second Mathlib check reuses the first's header
    json.dump(cfg, open(s.cfg, "w"))
    s.start()
    env = dict(os.environ, LEANFAST_CONFIG=s.cfg)
    failed = 0
    try:
        for name in files:
            r = subprocess.run([tc.CLIENT, name], cwd=top, env=env, capture_output=True, timeout=600)
            alive = s.p.poll() is None and s.ctl("ping").strip() == "pong"
            same = (r.returncode, r.stdout) == stock[name] or (r.returncode == stock[name][0] and same_but_position(
                stock[name][1].decode(errors="surrogateescape"), r.stdout.decode(errors="surrogateescape"), MOVABLE))
            ok = alive and r.returncode == stock[name][0] and (same or not os.environ.get("LF_LATE_STRICT"))
            failed += not ok
            print(f"{'ok  ' if ok else 'FAIL'} {name}: ours exit {r.returncode}, stock exit {stock[name][0]}"
                  f"{'' if same else ' (output differs)'}{'' if alive else ' (SERVER DOWN)'}", flush=True)
            if r.stderr:
                print("  stderr: " + r.stderr.decode(errors="replace")[-400:])
            if not same:
                print("  ours:  " + r.stdout.decode(errors="replace")[:600].replace("\n", "\n         "))
                print("  stock: " + stock[name][1].decode(errors="replace")[:600].replace("\n", "\n         "))
            if not alive:
                print(s.log_text()[-3000:])
                break
        if "invalid environment extension" in s.log_text():
            failed += 1
            print("FAIL server log has 'invalid environment extension'")
    finally:
        if s.p is not None and s.p.poll() is None:
            s.p.terminate()
            s.p.wait(timeout=30)
    if failed:
        print(f"{failed} failed; files in {top}")
        raise SystemExit(1)
    print("all ok")
    shutil.rmtree(top)


if __name__ == "__main__":
    main()
