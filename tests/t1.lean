import Lean

def f (n : Nat) : Nat := n + 1

theorem f_pos (n : Nat) : 0 < f n := by
  unfold f
  omega

theorem bad (n : Nat) : f n = n := by
  simp [f]

example : f 2 = 3 := rfl

#check f_pos
#eval f 41
#print axioms f_pos

theorem uses (n : Nat) : 0 < f (f n) := f_pos _
