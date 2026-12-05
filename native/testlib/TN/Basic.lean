import Lean
import TB

/-! The same kinds of declarations in a file that does not use the module system. -/

open Lean Meta Elab Tactic

namespace TN

def weight (n : Nat) : UInt64 := TB.mix 3 n.toUInt64

initialize seenGoals : IO.Ref Nat ← IO.mkRef 0

initialize noteExt : SimplePersistentEnvExtension String (Array String) ←
  registerSimplePersistentEnvExtension {
    addEntryFn := Array.push
    addImportedFn := fun ess => ess.foldl (· ++ ·) #[]
  }

/-- Swaps the sides of an equation goal. -/
elab "tn_symm" : tactic => do
  let g ← getMainGoal
  let t ← whnfR (← g.getType)
  let some (_, lhs, rhs) := t.eq? | throwError "tn_symm: not an equation{indentExpr t}"
  let g' ← mkFreshExprSyntheticOpaqueMVar (← mkEq rhs lhs)
  g.assign (← mkEqSymm g')
  replaceMainGoal [g'.mvarId!]

elab "tn_weight " n:num : tactic => do
  logInfo m!"tn_weight: {weight n.getNat}"

elab "#tn_note " s:str : command => do
  modifyEnv (noteExt.addEntry · s.getString)
  logInfo m!"notes: {noteExt.getState (← getEnv)}"

macro "tn_done" : tactic => `(tactic| first | rfl | simp)

end TN
