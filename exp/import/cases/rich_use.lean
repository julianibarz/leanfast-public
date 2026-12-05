open Rich in
example (a b : Pt) : (a + b).x = a.x + b.x := by simp
example : True := by rich_triv
#check (‖(⟨1, 2⟩ : Rich.Pt)‖₁)
open Rich in
#check (𝟘)
example : Rich.Color := .red
