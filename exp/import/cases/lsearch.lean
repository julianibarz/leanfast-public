example (xs ys : List Nat) : (xs ++ ys).length = xs.length + ys.length := by exact?
example (a b : Nat) (h : a ≤ b) : a < b + 1 := by exact?
example (a b : Nat) (h : a < b) : a ≤ b := by apply?
example (xs : List Nat) : (xs ++ []).length = xs.length := by rw?
theorem mine (p : Nat → Prop) (h : ∀ n, p n) : p 3 := by exact?
