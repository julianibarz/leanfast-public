module

public import TB.Data

/-! `@[implemented_by]` and `@[extern]` in a library. -/

public section

namespace TB

def sumToFast (n : Nat) : Nat := Id.run do
  let mut s := 0
  for i in [0:n+1] do s := s + i
  return s

/-- Compiled code runs `sumToFast`. -/
@[implemented_by sumToFast]
def sumTo : Nat → Nat
  | 0 => 0
  | n + 1 => (n + 1) + sumTo n

/-- The symbol exists in the Lean runtime, but the stock interpreter looks for `lp_tb_TB_gcdExt`
and reports that the function has no native implementation. Compiled code must not change that. -/
@[extern "lean_nat_gcd"]
def gcdExt (a b : @& Nat) : Nat := Nat.gcd a b

def gcdUser (a b : Nat) : Nat := gcdExt a b + 1

end TB
