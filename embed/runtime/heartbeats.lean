-- verdict.py heartbeat step: heartbeat counts around commands that spawn, map and wait on tasks. A
-- count that stock gives the same in its 3 runs must be equal on the dynamic and static builds; the
-- sync map (#6) runs on whichever thread finishes the task, so it varies on stock too.
import Lean
open Lean Elab Command
set_option Elab.async false
elab "hb " c:command : command => do
  let h0 ← IO.getNumHeartbeats
  elabCommand c
  logInfo m!"heartbeats {(← IO.getNumHeartbeats) - h0}"
def work (n : Nat) : Nat := (List.range n).foldl (· + ·) 0
hb theorem t1 (xs ys : List Nat) : (xs ++ ys).length = xs.length + ys.length := by simp
hb theorem t2 (a b : Nat) (h : a ≤ b) : a < b + 1 := by omega
hb example : work 100 = 4950 := by decide
hb #eval ((List.range 8).map fun i => Task.spawn fun _ => work (1000 * i)).map Task.get |>.foldl (· + ·) 0
hb #eval show IO Nat from do
  let ts ← (List.range 8).mapM fun i => IO.asTask (pure (work (500 * i)))
  let rs ← ts.mapM fun t => IO.ofExcept t.get
  return rs.foldl (· + ·) 0
hb #eval ((List.range 8).map fun i => (Task.spawn fun _ => work (300 * i)).map (sync := true) (· + 1)).map Task.get |>.foldl (· + ·) 0
hb #eval show IO Nat from do
  let p ← IO.Promise.new (α := Nat)
  let t := p.result?.map (sync := true) fun o => o.getD 0 + 1
  p.resolve 41
  return t.get
set_option maxHeartbeats 1 in
hb theorem t4 (xs : List Nat) : (xs ++ []).reverse.length = xs.length := by simp
-- tests/scen/decide_spec.txt heartbeats-boundary: stock fails at maxHeartbeats 856, passes at 857
hb theorem hbb : ∀ a < 20, ∀ b < 20, (a * b) % 7 = (b * a) % 7 := by decide
hb theorem hbc : ∀ a < 40, ∀ b < 40, (a * b) % 7 = (b * a) % 7 := by decide
