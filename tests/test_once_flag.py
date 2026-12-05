#!/usr/bin/env python3
"""A library linter that warns once per file through a process-wide table of file names.

`lean` is one process per file, so a library can keep "already warned" in a table created by `initialize`,
keyed by the file name. In an engine process the table outlives the check, files of the same name share an
entry, and a replayed command does not touch it. The engine therefore owns the decision for the linters it
knows by name (`onceLinters` in Engine.lean). This test builds a library with a linter of the same shape as
`ModuleDocstringLinter.moduleDocstringLinter` of the formal-conjectures project and checks, in one engine
process: a first check, edits behind a replayed prefix, files of the same name in other directories, files
with one and with two module docstrings, and a file that is only a header.

Stock decides by a race between linter tasks at which command the warning lands (and, rarely, gives it
twice), so a case passes when the output equals stock's or differs only in that position
(`same_but_position`); a missing or doubled warning fails. On a failure stock is run twice more.
"""
import os, re, shutil, subprocess, sys, tempfile
from lfharness import LEAN, Engine, _run_stock, same_but_position

NONE = "This file has no module docstring."
MANY = "This file has more than one module docstring."
LIB = f"""module

public import Lean

public section

open Lean Elab Command Linter

register_option linter.style.moduleDocstring : Bool := {{
  defValue := true
  descr := "enable the module docstring linter"
}}

namespace ModuleDocstringLinter

private initialize checkedForDoc : IO.Ref (Std.HashSet String) ← IO.mkRef {{}}

def moduleDocstringLinter : Linter where run := withSetOptionIn fun stx ↦ do
  let fileName ← getFileName
  let env ← getEnv
  if stx.getKind == ``Lean.Parser.Command.moduleDoc then
    let numDocs := (getMainModuleDoc env).size + (getMainVersoModuleDocs env).snippets.size
    if numDocs > 1 then
      Lean.Linter.logLintIf linter.style.moduleDocstring stx "{MANY}"
  else
    let checked ← checkedForDoc.get
    unless checked.contains fileName do
      checkedForDoc.modify (·.insert fileName)
      let hasDoc := !(getMainModuleDoc env).isEmpty || !(getMainVersoModuleDocs env).snippets.isEmpty
      unless hasDoc do
        Lean.Linter.logLintIf linter.style.moduleDocstring stx "{NONE}"

initialize addLinter moduleDocstringLinter

end ModuleDocstringLinter
"""
HEAD = "import OnceLint\n\n"
BASE = HEAD + "open Nat\n#check 1\ntheorem t : 1 + 1 = 2 := rfl\nexample : True := trivial\n"
CASES = [  # label, directory, file, text
    ("first check", "a", "t.lean", BASE),
    ("same file again (all replayed)", "a", "t.lean", BASE),
    ("one proof edited behind a replayed prefix", "a", "t.lean", BASE.replace(":= rfl", ":= by decide")),
    ("several commands edited", "a", "t.lean",
     HEAD + "open Nat\n#check 2\ntheorem t : 2 + 1 = 3 := rfl\ntheorem u : True := trivial\nexample : True := trivial\n"),
    ("same text under another name", "a", "u.lean", BASE),
    ("same name in another directory, new first command", "b", "t.lean",
     HEAD + "namespace Foo\ntheorem t : True := trivial\nend Foo\n"),
    ("theorem first: stock warns at the end of the file", "b", "t.lean", HEAD + "theorem t : 2 + 2 = 4 := by decide\n"),
    ("theorem first, then a quick command", "c", "t.lean",
     HEAD + "theorem t : 2 + 2 = 4 := by decide\nopen Nat\ntheorem u : True := trivial\n"),
    ("header only", "c", "t.lean", "import OnceLint\n"),
    ("module docstring first", "c", "t.lean", HEAD + "/-! About this file. -/\n\nopen Nat\ntheorem t : True := trivial\n"),
    ("two module docstrings", "c", "t.lean", HEAD + "/-! One. -/\nopen Nat\n/-! Two. -/\ntheorem t : True := trivial\n"),
    ("linter switched off by the first command", "c", "t.lean",
     HEAD + "set_option linter.style.moduleDocstring false\ntheorem t : True := trivial\n"),
    ("first check once more, long after", "a", "t.lean", BASE),
]


def where(out):
    return ",".join(m.group(1) for m in re.finditer(r":(\d+:\d+): warning: This file has", out)) or "-"


def main():
    top = tempfile.mkdtemp(prefix="lfonce-")
    src, lib = os.path.join(top, "src"), os.path.join(top, "lib")
    for d in (src, lib): os.makedirs(d)
    open(os.path.join(src, "OnceLint.lean"), "w").write(LIB)
    subprocess.run([LEAN, "-o", os.path.join(lib, "OnceLint.olean"), "OnceLint.lean"], cwd=src, check=True)
    eng = Engine(os.path.join(top, "store"))
    failures = []
    for label, d, name, text in CASES:
        work = os.path.join(top, d)
        os.makedirs(work, exist_ok=True)
        open(os.path.join(work, name), "w").write(text)
        got = eng.check(name, cwd=work, leanPath=lib)
        st = got.get("stats", {})
        ok, exact, tries = False, False, 0
        while not ok and tries < 3:
            exp = _run_stock(name, work, lean_path=lib)
            tries += 1
            exact = "decline" not in got and got["code"] == exp["code"] and got["out"] == exp["out"]
            ok = exact or ("decline" not in got and got["code"] == exp["code"]
                           and same_but_position(exp["out"], got["out"], [NONE, MANY]))
        print(f"{'ok  ' if ok else 'FAIL'} {label}: warning at stock {where(exp['out'])}, engine "
              f"{where(got.get('out', ''))}{'' if exact else ' (position differs)' if ok else ''}; "
              f"replayed={st.get('replayed')}/{st.get('cmds')}"
              + (f" decline={got['decline']}" if "decline" in got else "") + (f" stock runs={tries}" if tries > 1 else ""))
        if not ok:
            failures.append(label)
            print("--- stock\n" + exp["out"] + "--- engine\n" + got.get("out", ""))
    eng.close()
    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
