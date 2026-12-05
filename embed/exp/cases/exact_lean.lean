import Lean
example (xs ys : List Nat) : (xs ++ ys).length = xs.length + ys.length := by exact?
example (n : Nat) : Lean.Name.anonymous.isAnonymous = true := by exact?
