import LfL.Lib

/-! Uses what `LfL.Lib` registers. -/

namespace LfL

@[lfl_simps] theorem double_eq (n : Nat) : double n = 2 * n := by unfold double; omega

@[lfl_mark] def marked : Nat := 1

theorem two_eq : (lfl_two : Nat) = 2 := by lfl_triv

end LfL
