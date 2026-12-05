set_option fam.flag3 true in
theorem mine (n : Nat) : Fam.U5.h n = Fam.U5.h n := rfl

@[fam_mark1] theorem tagged : 1 = 1 := rfl

#eval fam_count1
#eval fam_count0
#eval fam_count11

example (n : Nat) : Fam.U0.h n = Big.M0.f n + Big.M1.g n 1 := by simp only [fam_simps0]

example (n : Nat) : Fam.U12.h n = Big.M36.f n + Big.M85.g n 1 := by simp

set_option linter.famTest true

theorem lintme : 2 = 2 := rfl

set_option linter.famTest false

#check @Fam.U3.t
#print axioms Fam.U7.h_pos

example : (2 : Nat) = 2 := by fam_triv3

example : (default : Fam.U9.W).k = 9 := by decide

example : Big.X3.d 4 = 8 := by simp only [Big.X3.reduceD]
