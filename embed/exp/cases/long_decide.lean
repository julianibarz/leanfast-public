-- a long `decide`: the instance is evaluated by the elaborator (`whnf` with default transparency)
set_option maxHeartbeats 0 in
set_option maxRecDepth 100000 in
example : ∀ a < 600, ∀ b < 600, (a * b) % 7 = (b * a) % 7 := by decide
