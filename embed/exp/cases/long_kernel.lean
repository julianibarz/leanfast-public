-- a long kernel type-check: `decide +kernel` leaves the whole evaluation to the kernel
set_option maxHeartbeats 0 in
set_option maxRecDepth 100000 in
theorem comm_mod : ∀ a < 3000, ∀ b < 3000, (a * b) % 7 = (b * a) % 7 := by decide +kernel
