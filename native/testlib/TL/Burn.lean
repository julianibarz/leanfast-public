module

public meta import Lean.Elab.Tactic
public meta import TB.Data
public meta import TB.Impl
public meta import TB.Ext
public import TL.Defs

/-! Tactics whose cost is in library code: `Expr` construction, traversal and hashing, `MetaM`
state, hash maps, scalar arithmetic. Each prints a digest of what it computed. -/

public meta section

open Lean Meta Elab Tactic

namespace TL

/-- `n` rounds of building, beta-reducing, abstracting and hashing terms. -/
def burnExprs (n : Nat) : MetaM UInt64 := do
  let nat := mkConst ``Nat
  let mut e := mkNatLit 0
  let mut acc : UInt64 := 7
  let mut seen : Std.HashMap UInt64 Nat := {}
  for i in [0:n] do
    let x := mkApp2 (mkConst ``Nat.add) e (mkNatLit (i % 7))
    let lam := mkLambda `x .default nat (mkApp2 (mkConst ``Nat.mul) (mkBVar 0) x)
    let y := (mkApp lam (mkNatLit i)).headBeta
    e := if i % 32 == 31 then mkNatLit i else y
    let size := y.foldConsts 0 fun _ k => k + 1
    acc := TB.mix acc (y.hash + size.toUInt64)
    seen := seen.insert (acc % 4096) i
  return acc + seen.size.toUInt64

/-- `n` rounds of `MetaM` work: metavariables, assignments, `instantiateMVars`, `inferType`. -/
def burnMeta (n : Nat) : MetaM UInt64 := do
  let nat := mkConst ``Nat
  let mut acc : UInt64 := 11
  for i in [0:n] do
    let m ← mkFreshExprMVar nat
    let e := mkApp2 (mkConst ``Nat.add) m (mkNatLit i)
    m.mvarId!.assign (mkNatLit (i % 5))
    let e ← instantiateMVars e
    let t ← inferType e
    acc := TB.mix acc (e.hash ^^^ t.hash)
  return acc

/-- Pure data work: no `Expr`, no monad. -/
def burnData (n : Nat) : UInt64 := Id.run do
  let mut xs : Array Nat := Array.emptyWithCapacity n
  for i in [0:n] do
    xs := xs.push ((i * 7919 + 13) % 10007)
  let sorted := xs.qsort (· < ·)
  let m := TB.tally sorted
  let mut s : TB.Stats := {}
  for x in sorted do s := s.add x
  return TB.hashNats sorted + m.size.toUInt64 + s.sum + s.ratio.toUInt64 + TB.triangular[7]!.toUInt64

elab "tl_burn_expr " n:num : tactic => do
  let d ← burnExprs n.getNat
  logInfo m!"tl_burn_expr {n.getNat}: {d}"

elab "tl_burn_meta " n:num : tactic => do
  let d ← burnMeta n.getNat
  logInfo m!"tl_burn_meta {n.getNat}: {d}"

elab "tl_burn_data " n:num : tactic => do
  logInfo m!"tl_burn_data {n.getNat}: {burnData n.getNat}"

/-- Reports the heartbeats this thread spent in `tac`. -/
elab "tl_heartbeats " tac:tacticSeq : tactic => do
  let start ← IO.getNumHeartbeats
  evalTactic tac
  logInfo m!"heartbeats: {(← IO.getNumHeartbeats) - start}"

/-- Calls `TB.sumTo`, whose compiled code is `TB.sumToFast`. -/
elab "tl_sum " n:num : tactic => do
  logInfo m!"tl_sum {n.getNat}: {TB.sumTo n.getNat}"

/-- Calls a function declared `@[extern]` outside the toolchain. -/
elab "tl_gcd " a:num b:num : tactic => do
  logInfo m!"tl_gcd: {TB.gcdUser a.getNat b.getNat}"

elab "#tb_facts" : command => do
  let fs := TB.facts (← getEnv)
  logInfo m!"facts: {fs.map fun (n, w) => m!"{n}:{w}"}"

elab "#tb_initlog" : command => do
  logInfo m!"init log: {← TB.initLog.get}"

elab "tl_trace" : tactic => do
  trace[tb.step] "goal: {← getMainGoal}"
  if tb.verbose.get (← getOptions) then
    logInfo m!"verbose: {(← getMainTarget)}"

end TL
