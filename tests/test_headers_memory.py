#!/usr/bin/env python3
"""Several import sets in one engine process: what each new header state costs in memory and time.

Four headers are checked in one process: all of `Lean`; `Lean` plus a small module `Dep` (shares almost every
module with the first); the same with `Dep` under another directory (same content, another path); and `Std`.
Every output must equal stock's. For every check the growth of the process's anonymous memory (heap: what
no other process can share), of its resident set, and the import time are printed; the first check under a
header pays for the header, the second shows what a check alone costs.

Fails when an output differs, when the header with the same content under another path is imported again, or
when the second header that shares its modules with the first grows the heap by more than LF_MAX_SHARED_MB
(default 400; stock's import copies every module file that is already mapped: about 1000 MB for `Lean`).
"""
import os, shutil, subprocess, sys, tempfile
from lfharness import LEAN, Engine, _run_stock

BODY = "\ntheorem t (n : Nat) : n + 0 = n := by simp\n#print axioms t\n"
DEP = "import Lean\ndef depVal : Nat := 1\n"


def memory_mb(pid):
    """(anonymous, resident) of the process, in MB."""
    vals = {}
    for line in open(f"/proc/{pid}/smaps_rollup"):
        k, _, rest = line.partition(":")
        if k in ("Anonymous", "Rss"):
            vals[k] = int(rest.split()[0]) / 1024
    return vals["Anonymous"], vals["Rss"]


def main():
    top = tempfile.mkdtemp(prefix="lfmem-")
    src, work = os.path.join(top, "src"), os.path.join(top, "work")
    d1, d2 = os.path.join(top, "one"), os.path.join(top, "two")
    for d in (src, work, d1, d2): os.makedirs(d)
    open(os.path.join(src, "Dep.lean"), "w").write(DEP)
    subprocess.run([LEAN, "-o", os.path.join(d1, "Dep.olean"), "Dep.lean"], cwd=src, check=True)
    shutil.copy(os.path.join(d1, "Dep.olean"), d2)
    files = {"A.lean": "import Lean" + BODY, "B.lean": "import Lean\nimport Dep\n#eval depVal" + BODY,
             "C.lean": "import Std" + BODY}
    for name, text in files.items():
        open(os.path.join(work, name), "w").write(text)
    eng = Engine(os.path.join(top, "store"))
    failures, rows = [], {}

    def check(label, name, root):
        exp = _run_stock(name, work, lean_path=root)
        a0, r0 = memory_mb(eng.p.pid)
        got = eng.check(name, cwd=work, leanPath=root)
        a1, r1 = memory_mb(eng.p.pid)
        st = got.get("stats", {})
        same = "decline" not in got and got["out"] == exp["out"] and got["code"] == exp["code"]
        rows[label] = dict(anon=a1 - a0, rss=r1 - r0, importMs=st.get("importMs", 0))
        print(f"{'ok  ' if same else 'FAIL'} {label:42} heap {a1 - a0:+8.1f} MB  resident {r1 - r0:+8.1f} MB  "
              f"import {st.get('importMs')} ms ({st.get('headerSrc')})  total {st.get('totalMs')} ms  "
              f"newInits={st.get('newInits')} foreignInits={st.get('foreignInits')}"
              + ("" if same else f"\n--- stock ({exp['code']})\n{exp['out']}--- fast\n{got}"))
        if not same: failures.append(label + ": output")

    a0, r0 = memory_mb(eng.p.pid)
    print(f"engine started: heap {a0:.1f} MB, resident {r0:.1f} MB")
    check("import Lean, first check", "A.lean", d1)
    check("import Lean, second check", "A.lean", d1)
    check("import Lean + Dep, first check", "B.lean", d1)
    check("import Lean + Dep, second check", "B.lean", d1)
    check("import Lean + Dep under another path", "B.lean", d2)
    check("import Std, first check", "C.lean", d1)
    check("import Std, second check", "C.lean", d1)
    a1, r1 = memory_mb(eng.p.pid)
    print(f"engine at the end: heap {a1:.1f} MB, resident {r1:.1f} MB")
    limit = float(os.environ.get("LF_MAX_SHARED_MB", "400"))
    if rows["import Lean + Dep, first check"]["anon"] > limit:
        failures.append(f"second header grew the heap by more than {limit:.0f} MB")
    if rows["import Lean + Dep under another path"]["importMs"] > 0:
        failures.append("same content under another path was imported again")
    eng.close()
    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
