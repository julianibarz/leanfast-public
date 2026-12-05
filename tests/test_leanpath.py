#!/usr/bin/env python3
"""Per-check search path: the identity of imported modules is their content, not their path.

Builds two versions of a module `Dep` into separate directories, checks one file under each `leanPath`, under
a third directory holding a copy of the first version, and after `Dep` is rebuilt in place. Every output must
equal stock's (run with the same LEAN_PATH); equal content must reuse the header state and the stored
results, different content must not.
"""
import os, shutil, subprocess, sys, tempfile, time
from lfharness import LEAN, Engine, _run_stock

DEP = {1: "def depVal : Nat := 1\ntheorem dep_thm : depVal = 1 := rfl\n",
       2: "def depVal : Nat := 2\ntheorem dep_thm : depVal = 2 := rfl\n"}
MAIN = """import Dep
import Lean

#eval depVal
theorem t : depVal + 0 = depVal := by simp
example : depVal = 1 := by decide
#check dep_thm
#print axioms t
"""

def build_dep(root, version, src):
    os.makedirs(root, exist_ok=True)
    open(os.path.join(src, "Dep.lean"), "w").write(DEP[version])
    subprocess.run([LEAN, "-o", os.path.join(root, "Dep.olean"), "Dep.lean"], cwd=src, check=True)

def main():
    top = tempfile.mkdtemp(prefix="lfpath-")
    src, work = os.path.join(top, "src"), os.path.join(top, "work")
    os.makedirs(src); os.makedirs(work)
    d1, d2, d3 = (os.path.join(top, n) for n in ("one", "two", "three"))
    build_dep(d1, 1, src); build_dep(d2, 2, src)
    os.makedirs(d3); shutil.copy(os.path.join(d1, "Dep.olean"), d3)
    open(os.path.join(work, "Main.lean"), "w").write(MAIN)
    eng = Engine(os.path.join(top, "store"))
    failures = []

    def check(label, root, fresh_header, replayed):
        exp = _run_stock("Main.lean", work, lean_path=root)
        got = eng.check("Main.lean", cwd=work, leanPath=root)
        st = got.get("stats", {})
        same = "decline" not in got and got["out"] == exp["out"] and got["code"] == exp["code"]
        ok = same and (st["importMs"] > 0) == fresh_header and st["replayed"] == replayed
        print(f"{'ok  ' if ok else 'FAIL'} {label}: identical={same} importMs={st.get('importMs')} "
              f"replayed={st.get('replayed')}/{st.get('cmds')} depsUs={st.get('depsUs')}"
              + ("" if same else f"\n--- stock ({exp['code']})\n{exp['out']}--- fast\n{got}"))
        if not ok: failures.append(label)
        return exp

    cmds = 6            # five commands and the end of input; `#print axioms` is always answered afresh
    a = check("version 1", d1, True, 0)
    b = check("version 2 (other content, same import line)", d2, True, 0)
    if a["out"] == b["out"]: failures.append("the two versions do not differ in stock")
    check("copy of version 1 under a third path", d3, False, cmds - 1)
    check("version 1 again", d1, False, cmds - 1)
    build_dep(d1, 2, src)       # rebuilt in place: same path, new content
    check("first path after an in-place rebuild to version 2", d1, False, cmds - 1)
    build_dep(d1, 1, src)
    check("first path rebuilt back to version 1", d1, False, cmds - 1)
    time.sleep(2.5)             # past the settle time: identities now come from the stamp cache
    t = [check("version 1, settled", d1, False, cmds - 1), check("version 1, settled again", d1, False, cmds - 1)]
    eng.close()
    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + ", ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)

main()
