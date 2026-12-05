import TL
import TN
open TL
-- Ten commands that end in an ordinary error: none is elaborated twice.
example : ⟪1, 2⟫ = 6 := by tl_trivial
example (p q : Prop) : (p ∨ q) → p := by tl_tauto
example : sum_sq% [1, true] = 14 := by decide
example : (1 : Nat) = 2 := rfl
example : Nat := "x"
example : True := by exact noSuchName
theorem e7 (p q : Prop) (h : p) : q := by
  tl_burn_meta 200
  exact h
example : sq 12 = 145 := by simp
example (a b : Nat) : a + b = b + a + 1 := by tl_trivial
def e10 : Nat := e10missing + 1
