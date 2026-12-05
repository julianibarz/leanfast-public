module

public meta import Lean.Elab.Tactic
public import TL.Defs

/-! A hand-written decision procedure: propositional tautologies by case analysis on the atoms,
with a proof term built at every leaf. Exponential in the number of atoms by design. -/

public meta section

open Lean Meta Elab Tactic

namespace TL.Tauto

inductive Form where
  | atom (i : Nat)
  | tt | ff
  | and (a b : Form)
  | or (a b : Form)
  | imp (a b : Form)
  | not (a : Form)
  | iff (a b : Form)
  deriving Inhabited, Repr

structure ParseState where
  atoms : Array Expr := #[]

/-- Reads a proposition; subterms it does not understand become atoms, up to syntactic equality. -/
partial def parse (e : Expr) : StateT ParseState MetaM Form := do
  match_expr e with
  | True => return .tt
  | False => return .ff
  | And a b => return .and (← parse a) (← parse b)
  | Or a b => return .or (← parse a) (← parse b)
  | Not a => return .not (← parse a)
  | Iff a b => return .iff (← parse a) (← parse b)
  | _ =>
    if e.isArrow then
      let a := e.bindingDomain!
      let b := e.bindingBody!
      if (← isProp a) && (← isProp b) then
        return .imp (← parse a) (← parse b)
    let s ← get
    match s.atoms.findIdx? (· == e) with
    | some i => return .atom i
    | none =>
      set { s with atoms := s.atoms.push e }
      return .atom s.atoms.size

def Form.toExpr (atoms : Array Expr) : Form → Expr
  | .atom i => atoms[i]!
  | .tt => mkConst ``True
  | .ff => mkConst ``False
  | .and a b => mkApp2 (mkConst ``And) (a.toExpr atoms) (b.toExpr atoms)
  | .or a b => mkApp2 (mkConst ``Or) (a.toExpr atoms) (b.toExpr atoms)
  | .imp a b => mkForall `h .default (a.toExpr atoms) (b.toExpr atoms)
  | .not a => mkApp (mkConst ``Not) (a.toExpr atoms)
  | .iff a b => mkApp2 (mkConst ``Iff) (a.toExpr atoms) (b.toExpr atoms)

def Form.eval (v : Array Bool) : Form → Bool
  | .atom i => v[i]!
  | .tt => true
  | .ff => false
  | .and a b => a.eval v && b.eval v
  | .or a b => a.eval v || b.eval v
  | .imp a b => !a.eval v || b.eval v
  | .not a => !a.eval v
  | .iff a b => a.eval v == b.eval v

def mkNot (p : Expr) : Expr := mkApp (mkConst ``Not) p

/-- Given, for every atom, a proof of it or of its negation (`hyps`), returns the truth value of
`f` and a proof of `f` or of `¬ f`. -/
def prove (atoms : Array Expr) (vals : Array Bool) (hyps : Array Expr) : Form → Bool × Expr
  | .atom i => (vals[i]!, hyps[i]!)
  | .tt => (true, mkConst ``True.intro)
  | .ff => (false, mkLambda `h .default (mkConst ``False) (mkBVar 0))
  | .and a b =>
    let (va, pa) := prove atoms vals hyps a
    let (vb, pb) := prove atoms vals hyps b
    let ea := a.toExpr atoms
    let eb := b.toExpr atoms
    let conj := mkApp2 (mkConst ``And) ea eb
    if va && vb then (true, mkApp4 (mkConst ``And.intro) ea eb pa pb)
    else if !va then (false, mkLambda `h .default conj (mkApp pa (mkApp3 (mkConst ``And.left) ea eb (mkBVar 0))))
    else (false, mkLambda `h .default conj (mkApp pb (mkApp3 (mkConst ``And.right) ea eb (mkBVar 0))))
  | .or a b =>
    let (va, pa) := prove atoms vals hyps a
    let (vb, pb) := prove atoms vals hyps b
    let ea := a.toExpr atoms
    let eb := b.toExpr atoms
    if va then (true, mkApp3 (mkConst ``Or.inl) ea eb pa)
    else if vb then (true, mkApp3 (mkConst ``Or.inr) ea eb pb)
    else (false, mkApp5 (mkConst ``Or.rec) ea eb (mkLambda `t .default (mkApp2 (mkConst ``Or) ea eb) (mkConst ``False)) pa pb)
  | .imp a b =>
    let (va, pa) := prove atoms vals hyps a
    let (vb, pb) := prove atoms vals hyps b
    let ea := a.toExpr atoms
    let eb := b.toExpr atoms
    if vb then (true, mkLambda `h .default ea pb)
    else if !va then (true, mkLambda `h .default ea (mkApp4 (mkConst ``absurd [Level.zero]) ea eb (mkBVar 0) pa))
    else (false, mkLambda `h .default (mkForall `h .default ea eb) (mkApp pb (mkApp (mkBVar 0) pa)))
  | .not a =>
    let (va, pa) := prove atoms vals hyps a
    let ea := a.toExpr atoms
    if va then (false, mkLambda `h .default (mkNot ea) (mkApp (mkBVar 0) pa))
    else (true, pa)
  | .iff a b =>
    let (va, pa) := prove atoms vals hyps a
    let (vb, pb) := prove atoms vals hyps b
    let ea := a.toExpr atoms
    let eb := b.toExpr atoms
    let iff := mkApp2 (mkConst ``Iff) ea eb
    if va && vb then
      (true, mkApp4 (mkConst ``Iff.intro) ea eb (mkLambda `h .default ea pb) (mkLambda `h .default eb pa))
    else if !va && !vb then
      (true, mkApp4 (mkConst ``Iff.intro) ea eb
        (mkLambda `h .default ea (mkApp4 (mkConst ``absurd [Level.zero]) ea eb (mkBVar 0) pa))
        (mkLambda `h .default eb (mkApp4 (mkConst ``absurd [Level.zero]) eb ea (mkBVar 0) pb)))
    else if va then
      (false, mkLambda `h .default iff (mkApp pb (mkApp (mkApp3 (mkConst ``Iff.mp) ea eb (mkBVar 0)) pa)))
    else
      (false, mkLambda `h .default iff (mkApp pa (mkApp (mkApp3 (mkConst ``Iff.mpr) ea eb (mkBVar 0)) pb)))

structure Result where
  leaves : Nat := 0
  counterexample? : Option (Array Bool) := none

/-- Case analysis on atom `i` and the ones after it. -/
partial def split (atoms : Array Expr) (f : Form) (goal : Expr) (i : Nat) (vals : Array Bool)
    (hyps : Array Expr) : StateT Result MetaM Expr := do
  if (← get).counterexample?.isSome then return mkConst ``True.intro
  if h : i < atoms.size then
    let p := atoms[i]
    let pos ← withLocalDeclD `hp p fun hp => do
      mkLambdaFVars #[hp] (← split atoms f goal (i + 1) (vals.push true) (hyps.push hp))
    let neg ← withLocalDeclD `hn (mkNot p) fun hn => do
      mkLambdaFVars #[hn] (← split atoms f goal (i + 1) (vals.push false) (hyps.push hn))
    return mkApp6 (mkConst ``Or.elim) p (mkNot p) goal (mkApp (mkConst ``Classical.em) p) pos neg
  else
    modify fun r => { r with leaves := r.leaves + 1 }
    let (v, proof) := prove atoms vals hyps f
    unless v do
      modify fun r => { r with counterexample? := some vals }
    return proof

/-- Decides the goal and, if it is a tautology, closes it. Returns the number of cases. -/
def run (g : MVarId) (close : Bool) : MetaM Nat := g.withContext do
  let goal ← instantiateMVars (← g.getType)
  let (f, ps) ← (parse goal).run {}
  let atoms := ps.atoms
  if close then
    let (proof, r) ← (split atoms f goal 0 #[] #[]).run {}
    if let some vals := r.counterexample? then
      let cex := (atoms.zip vals).map fun (a, v) => m!"{a} := {v}"
      throwError "tl_tauto: not a tautology, for example when {cex}"
    g.assign proof
    return r.leaves
  else
    -- truth table only
    let mut count := 0
    for bits in [0:2 ^ atoms.size] do
      let vals := (Array.range atoms.size).map fun i => bits.testBit i
      if f.eval vals then count := count + 1
    return count

end TL.Tauto

namespace TL

/-- Proves a propositional tautology. -/
elab "tl_tauto" : tactic => do
  let n ← Tauto.run (← getMainGoal) true
  replaceMainGoal []
  logInfo m!"tl_tauto: {n} cases"

/-- Counts the satisfying assignments of the goal and leaves it alone. -/
elab "tl_count_models" : tactic => do
  let n ← Tauto.run (← getMainGoal) false
  logInfo m!"tl_count_models: {n}"

end TL
