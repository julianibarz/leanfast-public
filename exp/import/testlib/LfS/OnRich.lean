import LfL.Top

/-! A statement module on the interpreted library that adds to the big extensions itself. -/

open LfL

namespace OnRich

structure Box where
  v : Vec2
  w : Nat

instance : Inhabited Box := ⟨⟨default, 0⟩⟩

@[simp, lfl_simps] theorem box_w (v : Vec2) (n : Nat) : (Box.mk v n).w = n := rfl

@[lfl_mark] def weight (b : Box) : Nat := b.w + double 2

notation "⟦" b "⟧" => weight b

macro "onrich_triv" : tactic => `(tactic| lfl_triv)

theorem weight_mk (v : Vec2) : ⟦Box.mk v 3⟧ = 7 := by simp [weight]

end OnRich
