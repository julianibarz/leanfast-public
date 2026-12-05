lf_add 7
lf_show
lf_show
def bar := lftFoo + 1
#eval bar
set_option lft.flag true in
lf_show
theorem t (a b : Nat) : a + b = b + a := by simp [Nat.add_comm]
example : (List.range 5).length = 5 := by decide
#check @lftFoo
