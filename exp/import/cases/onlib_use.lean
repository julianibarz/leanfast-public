open LfL
example : (⟪1, 2⟫ + ⟪3, 4⟫).x = 4 := by simp
example : double 3 = 6 := by simp
example : (lfl_two : Nat) = 2 := by lfl_triv
example (n : Nat) : double n = 2 * n := by simp only [lfl_simps]
#lfl_count
set_option lfl.verbose true in
theorem t : IsSum ⟪1, 2⟫ 3 := helper
#print axioms t
