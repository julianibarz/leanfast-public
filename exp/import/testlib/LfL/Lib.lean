import Lean
open Lean Elab Command Meta

/-! A small library that is not compiled to native code, as Mathlib is on the Mac: its macros,
elaborators, simprocs and attributes are interpreted, and it registers things in `initialize`. -/

namespace LfL

structure Vec2 where
  x : Nat
  y : Nat

instance : Add Vec2 := ⟨fun a b => ⟨a.x + b.x, a.y + b.y⟩⟩
instance : Inhabited Vec2 := ⟨⟨0, 0⟩⟩

@[simp] theorem add_x (a b : Vec2) : (a + b).x = a.x + b.x := rfl
@[simp] theorem add_y (a b : Vec2) : (a + b).y = a.y + b.y := rfl

notation "⟪" a ", " b "⟫" => Vec2.mk a b

macro "lfl_triv" : tactic => `(tactic| first | rfl | trivial)

elab "lfl_two" : term => return mkNatLit 2

elab "#lfl_count" : command => do
  logInfo m!"{(← getEnv).header.moduleNames.size} modules"

def double (n : Nat) : Nat := n + n

simproc reduceDouble (double _) := fun e => do
  let_expr double n ← e | return .continue
  let some k := n.nat? | return .continue
  return .done { expr := mkNatLit (k + k) }

initialize lflExt : SimplePersistentEnvExtension Name NameSet ←
  registerSimplePersistentEnvExtension {
    addEntryFn := NameSet.insert
    addImportedFn := fun ass => ass.foldl (fun s as => as.foldl NameSet.insert s) {}
  }

initialize registerBuiltinAttribute {
  name := `lfl_mark
  descr := "leanfast test attribute"
  add := fun decl _ _ => modifyEnv (lflExt.addEntry · decl)
}

register_simp_attr lfl_simps

register_option lfl.verbose : Bool := { defValue := false, descr := "leanfast test option" }

end LfL
