import Lean
example (xs ys : List Nat) : (xs ++ ys).length = ys.length + xs.length := by rw?
