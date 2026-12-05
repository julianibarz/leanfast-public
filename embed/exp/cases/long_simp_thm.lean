-- the same inside a `theorem`: the proof is elaborated by a task on Lean's pool
opaque g : Nat → Nat
axiom g_step (n : Nat) : g n = g (n + 1)

set_option maxHeartbeats 0 in
set_option maxRecDepth 100000 in
theorem g_zero : g 0 = 0 := by
  simp (config := { maxSteps := 4000000000 }) only [g_step]
