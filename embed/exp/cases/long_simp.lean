-- a long `simp`: a rewrite rule that never stops applying, on the elaboration thread
-- (`example` is not asynchronous)
opaque g : Nat → Nat
axiom g_step (n : Nat) : g n = g (n + 1)

set_option maxHeartbeats 0 in
set_option maxRecDepth 100000 in
example : g 0 = 0 := by
  simp (config := { maxSteps := 4000000000 }) only [g_step]
