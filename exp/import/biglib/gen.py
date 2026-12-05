#!/usr/bin/env python3
"""gen.py OUT N K T: sources of a synthetic library of Mathlib's shape, for import measurements.

  Big/M<i>.lean, i < N   `module` files on Init alone: T theorems, 4 simp lemmas, 2 instances, a structure,
                         an inductive type, 2 definitions, and a notation in every second file
  Big/X<j>.lean, j < K   plain files on Lean that stay interpreted: an `initialize`d environment extension
                         with its attribute, an option, a simp attribute, a macro, an elaborator, a simproc
  Big.lean               imports all of them
  BigStmt/S<s>.lean      statement modules on `Big` (s < 4): 0 plain, 1 with a structure and an instance,
                         2 with simp lemmas, a notation and a macro, 3 a second version of 0
"""
import os, sys

out, N, K, T = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
os.makedirs(f"{out}/Big", exist_ok=True)
os.makedirs(f"{out}/BigStmt", exist_ok=True)


def bulk(i):
    L = ["module", "public import Init", "@[expose] public section", f"namespace Big.M{i}",
         "def f (n : Nat) : Nat := n + %d" % (i % 97),
         "def g (n m : Nat) : Nat := f n + m",
         "structure S where\n  a : Nat\n  b : Nat",
         "inductive C where\n  | x | y (n : Nat) | z (c : C)",
         "instance : Inhabited S := ⟨⟨0, 0⟩⟩",
         "instance : Add S := ⟨fun p q => ⟨p.a + q.a, p.b + q.b⟩⟩",
         "@[simp] theorem f_eq (n : Nat) : f n = n + %d := rfl" % (i % 97),
         "@[simp] theorem g_eq (n m : Nat) : g n m = f n + m := rfl",
         "@[simp] theorem add_a (p q : S) : (p + q).a = p.a + q.a := rfl",
         "@[simp] theorem add_b (p q : S) : (p + q).b = p.b + q.b := rfl"]
    for k in range(T):
        L.append(f"theorem t{k} (a b : Nat) (h : a = b) : a + {k} = b + {k} := congrArg (· + {k}) h")
    if i % 2 == 0:
        L.append(f'notation "⟪M{i}|" x "⟫" => f x')
    L.append(f"end Big.M{i}")
    return "\n".join(L) + "\n"


def meta(j):
    return f"""import Lean
open Lean Elab Command Meta

namespace Big.X{j}

initialize ext : SimplePersistentEnvExtension Name NameSet ←
  registerSimplePersistentEnvExtension {{
    addEntryFn := NameSet.insert
    addImportedFn := fun ass => ass.foldl (fun s as => as.foldl NameSet.insert s) {{}}
  }}

initialize registerBuiltinAttribute {{
  name := `big_mark{j}
  descr := "synthetic attribute"
  add := fun decl _ _ => modifyEnv (ext.addEntry · decl)
}}

register_simp_attr big_simps{j}

register_option big.flag{j} : Bool := {{ defValue := false, descr := "synthetic option" }}

def d (n : Nat) : Nat := n + n

macro "big_triv{j}" : tactic => `(tactic| first | rfl | trivial)

elab "big_two{j}" : term => return mkNatLit 2

simproc reduceD (d _) := fun e => do
  let_expr d n ← e | return .continue
  let some k := n.nat? | return .continue
  return .done {{ expr := mkNatLit (k + k) }}

theorem d_eq (n : Nat) : d n = 2 * n := by unfold d; omega

end Big.X{j}
"""


for i in range(N):
    open(f"{out}/Big/M{i}.lean", "w").write(bulk(i))
for j in range(K):
    open(f"{out}/Big/X{j}.lean", "w").write(meta(j))
open(f"{out}/Big.lean", "w").write("".join(f"import Big.M{i}\n" for i in range(N)) + "".join(f"import Big.X{j}\n" for j in range(K)))

stmt = {
    0: "import Big\n\ndef IsGood (n : Nat) : Prop := ∃ k, n = Big.M0.f k\n\ntheorem helper : IsGood 5 := ⟨5, rfl⟩\n\n"
       "theorem problem (n : Nat) (h : IsGood n) : 0 ≤ n := by sorry\n",
    1: "import Big\n\nstructure Cfg where\n  p : Big.M1.S\n  w : Nat\n\ninstance : Inhabited Cfg := ⟨⟨default, 0⟩⟩\n\n"
       "def weight (c : Cfg) : Nat := c.w + Big.M1.f 1\n\ntheorem weight_pos (c : Cfg) : 0 < weight c := by unfold weight; simp\n",
    2: "import Big\n\nnamespace St\n\ndef h (n : Nat) : Nat := Big.M2.f n + 1\n\n@[simp] theorem h_eq (n : Nat) : h n = Big.M2.f n + 1 := rfl\n\n"
       'notation "⟦" n "⟧" => h n\n\nmacro "st_triv" : tactic => `(tactic| big_triv0)\n\n'
       "theorem h_two : ⟦0⟧ = 3 := by simp\n\nend St\n",
    3: "import Big\n\ndef IsGood (n : Nat) : Prop := ∃ k, n = Big.M0.f k + 1\n\ntheorem helper : IsGood 6 := ⟨5, rfl⟩\n\n"
       "theorem problem (n : Nat) (h : IsGood n) : 0 ≤ n := by sorry\n",
}
for s, text in stmt.items():
    open(f"{out}/BigStmt/S{s}.lean", "w").write(text)
