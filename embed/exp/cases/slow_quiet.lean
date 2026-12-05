import Lean
open Lean Meta
#eval show MetaM Unit from do
  let mut n := 0
  for i in [0:3000] do
    let e ← mkAppM ``Nat.add #[mkNatLit i, mkNatLit 1]
    let t ← inferType e
    if (← isDefEq t (mkConst ``Nat)) then n := n + 1
    IO.sleep 1
  logInfo m!"{n}"
