import Lean
open Lean Meta

-- interpreted work on the check thread that keeps entering the runtime: tasks (task manager mutex and
-- condition variables), allocation, libc calls
def work (n : Nat) : MetaM Nat := do
  let mut acc := 0
  for i in [0:n] do
    let e ← mkAppM ``Nat.add #[mkNatLit i, mkNatLit 1]
    let t ← inferType e
    if (← isDefEq t (mkConst ``Nat)) then acc := acc + 1
    let ts ← (List.range 4).mapM fun k => IO.asTask (pure (k + i))
    for t in ts do
      match ← IO.wait t with
      | .ok v => acc := acc + v
      | .error _ => pure ()
    acc := acc + ((List.range 200).map (· * i)).foldl (· + ·) 0 % 7
    if i % 50 == 0 then
      let _ ← IO.getEnv "HOME"
      let _ ← (System.FilePath.mk "/tmp").pathExists
  return acc

#eval work 100000000
