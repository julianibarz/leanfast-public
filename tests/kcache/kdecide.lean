-- Kernel-heavy `decide` proofs (no Mathlib), for the kernel replace-cache A/B (docs/kernel-cache.md).
set_option maxRecDepth 100000

def isPrime (n : Nat) : Bool := n ≥ 2 && (List.range (n - 2)).all (fun i => n % (i + 2) != 0)

def twin (n : Nat) : Bool := isPrime n && isPrime (n + 2)

theorem primes_below : ((List.range 120).filter isPrime).length = 30 := by decide

theorem twins_below : ∀ m < 100, twin m = true → m % 6 = 5 ∨ m = 3 := by decide

theorem sums : ∀ a < 12, ∀ b < 12, (a + b) * (a + b) = a * a + 2 * a * b + b * b := by decide

theorem twins_kernel : ∀ m < 350, twin m = true → m % 6 = 5 ∨ m = 3 := by decide +kernel
