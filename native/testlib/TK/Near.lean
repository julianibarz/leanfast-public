import TK.UsesLake

/-! Imports a module that calls Lake and uses nothing of it. -/

namespace TK

def collatz (n : Nat) : Nat := Id.run do
  let mut x := n.toUInt64
  let mut steps := 0
  while x != 1 do
    x := if x % 2 == 0 then x / 2 else 3 * x + 1
    steps := steps + 1
  return steps

end TK
