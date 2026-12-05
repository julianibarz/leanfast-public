import LfL.Top

/-! A statement module on the interpreted library: propositions and theorem statements only. -/

open LfL

def IsSum (v : Vec2) (n : Nat) : Prop := v.x + v.y = n

theorem helper : IsSum ⟪1, 2⟫ 3 := rfl

theorem problem (v w : Vec2) (n m : Nat) (h : IsSum v n) (h' : IsSum w m) : IsSum (v + w) (n + m) := by sorry
