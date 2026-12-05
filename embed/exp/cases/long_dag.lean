-- compiled elaborator code that does not poll: `simp` builds a term that is small as a graph and
-- 2^40 as a tree, and something then walks it as a tree
def dbl : Nat → Nat
  | 0 => 1
  | n + 1 => dbl n + dbl n

set_option maxHeartbeats 0 in
set_option maxRecDepth 100000 in
example : dbl 40 = 2 ^ 40 := by
  simp (config := { maxSteps := 4000000000, decide := false }) only [dbl]
