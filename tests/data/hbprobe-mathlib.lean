import Mathlib
open Lean Elab Tactic in
elab "hb" : tactic => do logInfo m!"hb {← IO.getNumHeartbeats}"
set_option maxHeartbeats 0 in
example (a b : Nat) : a + b = b + a := by
  hb
  apply?
  hb
set_option maxHeartbeats 0 in
example (a b : Nat) : a * b = b * a := by
  hb
  apply?
  hb
set_option maxHeartbeats 0 in
theorem t3 (a b : Nat) (h : a ≤ b) : a < b + 1 := by
  hb
  exact?
  hb
set_option maxHeartbeats 0 in
example (a b c : Nat) : a + b + c = a + (b + c) := by
  hb
  rw?
  hb
