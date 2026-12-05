module

public import TB

/-! Object-level definitions that the tactics of this package talk about. -/

@[expose] public section

namespace TL

def sq (n : Nat) : Nat := n * n

def parity (n : Nat) : Bool := n % 2 == 0

theorem sq_zero : sq 0 = 0 := rfl

theorem add_sq (a b : Nat) : sq (a + b) = sq a + 2 * a * b + sq b := by
  simp only [sq, Nat.add_mul, Nat.mul_add, Nat.two_mul, Nat.mul_comm b a]; omega

end TL
