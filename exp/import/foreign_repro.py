#!/usr/bin/env python3
"""Two differences from stock that come from what another header's initializers registered process-wide,
in tables that do not say which module an entry belongs to.

  1. A header state built before an extension was registered has no slot for it. An equations function
     registered later (`registerGetEqnsFn`, as Mathlib.Tactic.Eqns does) reads that extension in every
     check: on the older state Lean prints a panic into the check's output.
     Cure: `Image.padExtensions` on a kept header state before a check uses it.
  2. A deriving handler registered by a module the header does not import, for a class it does import:
     stock has no handler, this process has one, so `deriving C` is accepted here and rejected by stock.
     `Image.foreignRegistrations` names such classes.

Order of checks: `import Lean` file, a file importing the library (its initializers run), another
`import Lean` file (kept state), a file importing the class but not the handler.
Exit status 1 when an output differs from stock's. LF_ENGINE selects the engine binary.
"""
import os, shutil, subprocess, sys, tempfile
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../tests"))
from lfharness import LEAN, Engine, _run_stock

LIB_E = """import Lean
open Lean

initialize eExt : SimplePersistentEnvExtension Name NameSet ←
  registerSimplePersistentEnvExtension {
    addEntryFn := NameSet.insert
    addImportedFn := fun es => mkStateFromImportedEntries NameSet.insert {} es }

initialize Lean.Meta.registerGetEqnsFn fun n => do
  if (eExt.getState (← getEnv)).contains n then pure (some #[]) else pure none

class Tagged (α : Type) where
  tag : Nat

open Lean Elab Command in
def mkTagged (declNames : Array Name) : CommandElabM Bool := do
  for n in declNames do
    elabCommand (← `(instance : Tagged $(mkIdent n) := ⟨7⟩))
  return true
"""
LIB_H = """import LfE.E
open Lean Elab
initialize registerDerivingHandler ``Tagged mkTagged
"""
FILES = [
    ("before.lean", "import Lean\ndef f (n : Nat) : Nat := n + 1\nexample : f 1 = 2 := by simp [f]\n"),
    ("with_library.lean", "import LfE.H\nstructure P where\n  x : Nat\n  deriving Tagged\n#eval (Tagged.tag P)\n"),
    ("kept_state.lean", "import Lean\ndef f (n : Nat) : Nat := n + 2\nexample : f 1 = 3 := by simp [f]\n"
                        "example : f 1 = 3 := by unfold f; rfl\n"),
    ("class_without_handler.lean", "import LfE.E\nstructure P where\n  x : Nat\n  deriving Tagged\n"
                                   "#eval (Tagged.tag P)\n"),
]

def main():
    top = tempfile.mkdtemp(prefix="lfforeign-")
    src, lib, work = (os.path.join(top, d) for d in ("src", "lib", "work"))
    os.makedirs(os.path.join(src, "LfE")); os.makedirs(os.path.join(lib, "LfE")); os.makedirs(work)
    for name, text in (("E", LIB_E), ("H", LIB_H)):
        open(os.path.join(src, "LfE", name + ".lean"), "w").write(text)
        subprocess.run([LEAN, "--root=.", "-o", os.path.join(lib, "LfE", name + ".olean"), f"LfE/{name}.lean"],
                       cwd=src, check=True, env=dict(os.environ, LEAN_PATH=lib))
    eng = Engine("-")
    bad = 0
    for name, text in FILES:
        open(os.path.join(work, name), "w").write(text)
        exp = _run_stock(name, work, lean_path=lib)
        got = eng.check(name, cwd=work, leanPath=lib)
        st = got.get("stats", {})
        if "decline" in got:
            print(f"declined  {name}: {got['decline']}")
            continue
        same = got["out"] == exp["out"] and got["code"] == exp["code"]
        bad += not same
        print(f"{'identical' if same else 'DIFFERENT'} {name}: header {st.get('headerSrc')}, "
              f"foreignInits {st.get('foreignInits')}")
        if not same:
            first = lambda s: "\n".join(s.splitlines()[:2]) or "(nothing)"
            print(f"  stock  (exit {exp['code']}): {first(exp['out'])}\n  engine (exit {got['code']}): {first(got['out'])}")
    eng.close()
    shutil.rmtree(top, ignore_errors=True)
    sys.exit(1 if bad else 0)

main()
