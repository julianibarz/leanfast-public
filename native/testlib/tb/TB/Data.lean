module

public import Std.Data.HashMap

/-! Plain (non-`meta`) code of a base package: scalar-heavy functions, a structure, a constant. -/

public section

namespace TB

/-- One FNV-1a step. `UInt64` arguments are boxed when interpreted code calls compiled code. -/
def mix (h x : UInt64) : UInt64 := (h ^^^ x) * 1099511628211

def hashNats (xs : Array Nat) : UInt64 :=
  xs.foldl (fun h x => mix h x.toUInt64) 14695981039346656037

/-- A constant that is computed (not static data): the first 64 triangular numbers. -/
def triangular : Array Nat := (Array.range 64).map fun i => i * (i + 1) / 2

def collatzSteps (n : Nat) : Nat := go n 0 10000
where
  go (n acc : Nat) : Nat → Nat
    | 0 => acc
    | fuel + 1 => if n ≤ 1 then acc else go (if n % 2 == 0 then n / 2 else 3 * n + 1) (acc + 1) fuel

structure Stats where
  count : Nat := 0
  sum   : UInt64 := 0
  ratio : Float := 0.0
  deriving Repr, Inhabited

def Stats.add (s : Stats) (x : Nat) : Stats :=
  let count := s.count + 1
  let sum := s.sum + x.toUInt64
  { count, sum, ratio := sum.toFloat / count.toFloat }

def tally (xs : Array Nat) : Std.HashMap Nat Nat :=
  xs.foldl (fun m x => m.insert (x % 17) (m.getD (x % 17) 0 + 1)) {}

end TB
