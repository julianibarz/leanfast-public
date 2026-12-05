#!/usr/bin/env python3
"""gen.py OUT N J P: sources of a package of FormalConjectures' shape on top of the synthetic `Big`.

  Fam/I<j>.lean, j < J   plain files on Lean that stay interpreted: an `initialize`d extension with its
                         attribute, a simp attribute, an option, a macro, an elaborator; I0 also adds a
                         linter (`initialize addLinter`), as the package's linters do
  Fam/U<i>.lean, i < N   plain files on two `Big.M` modules and one `Fam.I`: definitions, a structure, an
                         instance, simp lemmas, theorems tagged with the `Fam.I` attribute
  FamUtil.lean           `import Big` first, then every Fam module (as FormalConjecturesUtil imports Mathlib)
  FamP/P<k>.lean, k < P  leaf modules on FamUtil (as the problem files): one header per leaf
"""
import os, sys

out, N, J, P = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
for d in ("Fam", "FamP"):
    os.makedirs(f"{out}/{d}", exist_ok=True)


def init_mod(j):
    linter = ""
    if j == 0:
        linter = """
register_option linter.famTest : Bool := { defValue := false, descr := "synthetic linter" }

def famLinter : Lean.Elab.Command.Linter where
  run := fun stx => do
    if (← getOptions).getBool `linter.famTest false then
      if stx.getKind == ``Lean.Parser.Command.declaration then
        logInfo "fam linter saw a declaration"

initialize Lean.Elab.Command.addLinter famLinter
"""
    return f"""import Lean
open Lean Elab Command Meta

namespace Fam.I{j}

initialize ext : SimplePersistentEnvExtension Name NameSet ←
  registerSimplePersistentEnvExtension {{
    addEntryFn := NameSet.insert
    addImportedFn := fun ass => ass.foldl (fun s as => as.foldl NameSet.insert s) {{}}
  }}

initialize registerBuiltinAttribute {{
  name := `fam_mark{j}
  descr := "synthetic attribute"
  add := fun decl _ _ => modifyEnv (ext.addEntry · decl)
}}

register_simp_attr fam_simps{j}

register_option fam.flag{j} : Bool := {{ defValue := false, descr := "synthetic option" }}

macro "fam_triv{j}" : tactic => `(tactic| first | rfl | trivial)

elab "fam_count{j}" : term => do
  return mkNatLit (ext.getState (← getEnv)).toList.length

def marked (env : Environment) : Nat := (ext.getState env).toList.length
{linter}
end Fam.I{j}
"""


def util_mod(i):
    j = i % J
    a, b = (3 * i) % 4000, (7 * i + 1) % 4000
    return f"""import Big.M{a}
import Big.M{b}
import Fam.I{j}

namespace Fam.U{i}

def h (n : Nat) : Nat := Big.M{a}.f n + Big.M{b}.g n 1

structure W where
  p : Big.M{a}.S
  k : Nat

instance : Inhabited W := ⟨⟨default, {i}⟩⟩

@[simp, fam_simps{j}] theorem h_eq (n : Nat) : h n = Big.M{a}.f n + Big.M{b}.g n 1 := rfl

@[fam_mark{j}] theorem h_pos (n : Nat) : 0 < h n + 1 := Nat.succ_pos _

@[fam_mark{j}] theorem k_def : (default : W).k = {i} := rfl

theorem t (a b : Nat) (e : a = b) : h a = h b := congrArg h e

end Fam.U{i}
"""


for j in range(J):
    open(f"{out}/Fam/I{j}.lean", "w").write(init_mod(j))
for i in range(N):
    open(f"{out}/Fam/U{i}.lean", "w").write(util_mod(i))
open(f"{out}/FamUtil.lean", "w").write("import Big\n" + "".join(f"import Fam.I{j}\n" for j in range(J))
                                       + "".join(f"import Fam.U{i}\n" for i in range(N)))
for k in range(P):
    open(f"{out}/FamP/P{k}.lean", "w").write(f"""import FamUtil

namespace FamP.P{k}

/-- leaf statement {k} -/
@[fam_mark0] theorem problem (n : Nat) : Fam.U{k}.h n = Big.M{(3 * k) % 4000}.f n + Big.M{(7 * k + 1) % 4000}.g n 1 := by
  simp

def answer : Nat := {k} + 1

end FamP.P{k}
""")
