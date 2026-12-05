module

public meta import Lean.Elab.Tactic
public meta import Lean.Meta.Tactic.Simp.BuiltinSimprocs
public meta import TL.SimpAttr
public import TL.Defs

/-! Simprocs, as a library package declares them. -/

public section

namespace TL

@[tl_simps] theorem sq_one : sq 1 = 1 := rfl

@[tl_simps] theorem parity_add_two (n : Nat) : parity (n + 2) = parity n := by
  simp [parity]

end TL

public meta section

open Lean Meta Simp

namespace TL

/-- Evaluates `TL.sq` on a literal; the kernel checks the result by `rfl`. -/
dsimproc sqEval (sq _) := fun e => do
  let_expr sq n ← e | return .continue
  let some v ← Nat.fromExpr? n | return .continue
  return .done (mkNatLit (v * v))

/-- Decides `TL.parity` of a literal, with a proof. -/
simproc parityEval (parity _) := fun e => do
  let_expr parity n ← e | return .continue
  let some v ← Nat.fromExpr? n | return .continue
  let b := v % 2 == 0
  let rhs := toExpr b
  let proof := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) rhs
  return .done { expr := rhs, proof? := some (← mkExpectedTypeHint proof (← mkEq e rhs)) }

/-- Not in the default simproc set: used by name. -/
simproc_decl addSqExpand (sq (_ + _)) := fun e => do
  let_expr sq s ← e | return .continue
  let_expr HAdd.hAdd _ _ _ _ a b ← s | return .continue
  let two := mkNatLit 2
  let rhs ← mkAdd (← mkAdd (mkApp (mkConst ``sq) a) (← mkMul (← mkMul two a) b)) (mkApp (mkConst ``sq) b)
  return .visit { expr := rhs, proof? := some (mkApp2 (mkConst ``add_sq) a b) }

end TL
