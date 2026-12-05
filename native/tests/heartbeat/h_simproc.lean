import TL
import TN
open TL
example : sq 1 + sq 2 + sq 3 + sq 4 + sq 5 + sq 6 + sq 7 + sq 8 + sq 9 + sq 10 + sq 11 + sq 12 = 650 := by
  tl_heartbeats simp only [sqEval]
example : parity 2 = true ∧ parity 4 = true ∧ parity 6 = true ∧ parity 8 = true ∧ parity 10 = true := by
  tl_heartbeats simp only [parityEval, and_self]
