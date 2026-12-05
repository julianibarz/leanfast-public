import Lean

/-! A per-problem statement module: one small module on top of a large library. -/

def stmtBound (n : Nat) : Nat := n * n + 1

theorem stmt_pos (n : Nat) : 0 < stmtBound n := by unfold stmtBound; omega

structure StmtCfg where
  a : Nat
  b : Nat
