import Lean

/-! A statement module that adds to the big scoped extensions: instances, simp lemmas, notation, a macro. -/

namespace Rich

structure Pt where
  x : Nat
  y : Nat

inductive Color where
  | red | green

instance : Add Pt := ⟨fun a b => ⟨a.x + b.x, a.y + b.y⟩⟩

@[simp] theorem add_x (a b : Pt) : (a + b).x = a.x + b.x := rfl

notation "‖" p "‖₁" => Pt.x p + Pt.y p

macro "rich_triv" : tactic => `(tactic| trivial)

scoped notation "𝟘" => (⟨0, 0⟩ : Pt)

theorem norm_zero : ‖𝟘‖₁ = 0 := rfl

end Rich
