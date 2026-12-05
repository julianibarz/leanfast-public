import Lean

/-! A statement module with propositions and theorem statements only. -/

def IsGood (n : Nat) : Prop := ∃ k, n = k * k + 1

theorem helper : IsGood 2 := ⟨1, rfl⟩

theorem problem (n : Nat) (h : IsGood n) : 0 < n := by sorry
