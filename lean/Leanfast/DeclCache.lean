import Lean

/-!
# Kernel-accept cache

A declaration the kernel accepted once is not checked again when the same declaration comes in the same
environment: `LEANFAST_DECL_CACHE=1`. The hook in `declhook.c` sends every `lean_elab_add_decl` (the
elaborator's kernel entry, `Lean.addDecl`) to `declAdd`.

The key is SHA-256 over: the toolchain; the header identity (`Tag.header`, which the engine sets on the
post-header state); `maxRecDepth`; the module flag and `quotInit`; the declaration (kind, universe
parameters, type, value, reducibility hints, safety, `all`); and, for every constant of the file the
declaration mentions, transitively, its name and its whole `ConstantInfo`. Constants of the header are
covered by the header identity.

The top-level name of a single declaration is left out, so a theorem accepted under one name is accepted
under another. That is sound because the kernel's only use of that name is the test that it is not
declared yet, and a declaration whose name is already in the kernel environment is never looked up; a
reference to the name itself (an unsafe definition calling itself) is a constant missing from the
environment, which leaves the declaration out of the cache too.

A hit adds the declaration as `lean_elab_add_decl_without_checking` does (the same constant as a checked
add) and charges both heartbeat counters what the first check used (declhook.c): the allocation count,
which Lean code after it may compare with `maxHeartbeats`, and the kernel's own count, which runs from the
start of the pool task and which the kernel compares with `maxHeartbeats` * 1000. A hit is taken only when
the kernel's count at the start plus the stored count stays within `hitShare` of the limit; nearer the
limit the kernel runs, and times out where stock does. Only acceptances are stored: a kernel error always
comes from a real check.

Constants of the file enter the key by the position they were first named at, without their names: the
kernel decides by names only for the constants in `specialNames`, and nothing is cached when one of those
is a constant of the file. Nothing is cached either when `Lean.reduceBool` or `Lean.reduceNat` is named:
the kernel then runs compiled code, which depends on more than the constants (`implemented_by`, `extern`).
-/

namespace Leanfast.DeclCache
open Lean

opaque CellPointed : NonemptyType
/-- Counters of one check, written by its kernel tasks: hits, misses, saved ms, waited ms. -/
def Cell : Type := CellPointed.type
instance : Nonempty Cell := CellPointed.property

@[extern "lf_dc_install"] opaque install : BaseIO UInt32
@[extern "lf_dc_mode_get"] opaque mode : BaseIO UInt32
@[extern "lf_dc_enable"] opaque enable (on : Bool) : BaseIO Unit
@[extern "lf_dc_sha256"] opaque sha256 (b : @& ByteArray) : ByteArray
@[extern "lf_dc_begin"] private opaque beginKey (key : @& ByteArray) (now stale : UInt64) : BaseIO USize
@[extern "lf_dc_done"] private opaque isDone (e : USize) : BaseIO Bool
@[extern "lf_dc_k"] private opaque entryK (e : USize) : BaseIO UInt64
@[extern "lf_dc_a"] private opaque entryA (e : USize) : BaseIO UInt64
@[extern "lf_dc_ms"] private opaque entryMs (e : USize) : BaseIO UInt64
@[extern "lf_dc_wait"] private opaque waitEntry (e : USize) (ns : UInt64) : BaseIO Unit
@[extern "lf_dc_publish"] private opaque publish (e : USize) (k a ms : UInt64) : BaseIO Unit
@[extern "lf_dc_fail"] private opaque fail (e : USize) : BaseIO Unit
@[extern "lf_dc_cell_new"] opaque Cell.new : BaseIO Cell
@[extern "lf_dc_cell_add"] opaque Cell.add (c : @& Cell) (i : UInt32) (v : UInt64) : BaseIO Unit
@[extern "lf_dc_cell_get"] opaque Cell.get (c : @& Cell) (i : UInt32) : BaseIO UInt64
/-- The stock kernel entry with the thread's heartbeat counters set to `a0` (allocations) and `k0` (the
kernel's) first; and the counters after it. -/
@[extern "lf_dc_real_io"] private opaque realIO (env : Environment) (hb rd : USize) (decl : @& Declaration)
  (tk : @& Option IO.CancelToken) (a0 k0 : UInt64) : BaseIO (Except Kernel.Exception Environment × UInt64 × UInt64)
/-- `Kernel.Environment.addDeclCore`: whether the kernel accepted, and the kernel and allocation heartbeats it
used. -/
@[extern "lf_dc_kernel_io"] private opaque kernelIO (kenv : Kernel.Environment) (hb rd : USize)
  (decl : @& Declaration) (tk : @& Option IO.CancelToken) : BaseIO (Bool × UInt64 × UInt64)
@[extern "lf_dc_kb_get"] private opaque kernelBeatsGet : BaseIO UInt64
@[extern "lf_dc_kb_set"] private opaque kernelBeatsSet (v : UInt64) : BaseIO Unit
@[extern "lean_elab_add_decl_without_checking"] private opaque addUnchecked (env : Environment)
  (decl : @& Declaration) : Except Kernel.Exception Environment

/-- A hit is taken only while the heartbeats at the kernel's start plus the stored count stay within this
share of `maxHeartbeats`: a structurally equal term of another file can be shared differently and
allocate a little more. -/
def hitShare : Nat × Nat := (9, 10)

/-- The longest a check waits for another check of the same declaration before checking it itself; also
the age after which a check that started on a key is no longer waited for. -/
def waitBoundNs : UInt64 := 500000000

/-- What the hook reads from the environment: the header identity (empty: no caching) and the counters
of the check whose command is being elaborated. -/
structure Ctx where
  cell : Cell
  /-- Keys of the file's constants already computed in this check, kernel and `decide` kinds, each with the
  object it was computed from (kept alive here, so that a pointer comparison identifies it). -/
  memo : IO.Ref (Std.HashMap (Name × UInt8) (NonScalar × ByteArray))

def Ctx.new : BaseIO Ctx := return { cell := ← Cell.new, memo := ← IO.mkRef {} }

structure Tag where
  header : String := ""
  ctx? : Option Ctx := none
  /-- The kernel environment of the header (`withHeader`, with `parEnabled`): its imports, all checked. Not
  taken later: `Environment.toKernelEnv` waits for the kernel checks of every earlier declaration. -/
  kenv0? : Option Kernel.Environment := none

instance : Inhabited Tag := ⟨{}⟩

initialize tagExt : EnvExtension Tag ← registerEnvExtension (pure {})

initialize enabled : Bool ← do
  if (← IO.getEnv "LEANFAST_DECL_CACHE") != some "1" then return false
  let r ← install
  if r != 0 then
    IO.eprintln s!"leanfast: declaration cache off: the kernel entry could not be hooked ({r})"
    return false
  enable true
  return true


/-- `env` for elaborating a command of the check `ctx`. -/
def withCtx (env : Environment) (ctx : Ctx) : Environment :=
  if enabled then tagExt.modifyState env ({ · with ctx? := some ctx }) else env

/-! ## The key -/

/-- An expression compared exactly (`Expr.equal`: binder information too), for the serialiser's memo. -/
private structure ExactExpr where
  e : Expr

private instance : BEq ExactExpr := ⟨fun a b => a.e.equal b.e⟩
private instance : Hashable ExactExpr := ⟨fun a => a.e.hash⟩

/-- The memo is by value, not by address: a key must not depend on how a term happens to be shared (the
kernel's copy of a declaration is shared differently from the proof `decide` built). -/
private structure Ser where
  out   : ByteArray := .empty
  exprs : Std.HashMap ExactExpr Nat := {}
  lvls  : Std.HashMap Level Nat := {}
  nms   : Std.HashMap Name Nat := {}
  n     : Nat := 0
  bad   : Bool := false

/-- What a key is computed over: the environment, the kernel's (kind 0) or the elaborator's view of the
file's constants with what `whnf` reads of them (kind 1, `decide`), and the constants being keyed. -/
private structure KCtx where
  env   : Environment
  kenv? : Option Kernel.Environment
  kind  : UInt8
  ctx   : Ctx
  stack : List Name := []

private abbrev SerM := ReaderT KCtx (StateT Ser BaseIO)

private def u8 (b : UInt8) : SerM Unit := modify fun s => { s with out := s.out.push b }

private partial def nat (n : Nat) : SerM Unit :=
  if n < 128 then u8 n.toUInt8 else do u8 (n % 128 + 128).toUInt8; nat (n / 128)

private def bool (b : Bool) : SerM Unit := u8 (if b then 1 else 0)

private def bytes (b : ByteArray) : SerM Unit := modify fun s => { s with out := s.out ++ b }

private def str (x : String) : SerM Unit := do
  nat x.utf8ByteSize
  bytes x.toUTF8

private def setBad : SerM Unit := modify ({ · with bad := true })

/-- Repeated subterms are written once and then referred to by their position. -/
@[inline] private def memoBy (get? : Ser → Option Nat)
    (ins : Ser → Nat → Ser) (k : SerM Unit) : SerM Unit := do
  if let some i := get? (← get) then
    u8 0; nat i
  else
    k
    modify fun s => { ins s s.n with n := s.n + 1 }

private unsafe def name (n : Name) : SerM Unit :=
  memoBy (·.nms[n]?) (fun s i => { s with nms := s.nms.insert n i }) do
  match n with
  | .anonymous => u8 1
  | .str p s => u8 2; name p; str s
  | .num p i => u8 3; name p; nat i

/-- Constants the kernel treats by name (kernel/type_checker.cpp, inductive.cpp, quot.cpp). -/
private def specialNames : Std.HashSet Name := Std.HashSet.ofList
  [``Nat, ``Nat.zero, ``Nat.succ, ``Nat.add, ``Nat.sub, ``Nat.mul, ``Nat.pow, ``Nat.gcd, ``Nat.mod, ``Nat.div,
   ``Nat.beq, ``Nat.ble, ``Nat.land, ``Nat.lor, ``Nat.xor, ``Nat.shiftLeft, ``Nat.shiftRight, ``Nat.log2,
   ``Bool, ``Bool.true, ``Bool.false, ``Char, ``Char.ofNat, ``String, ``String.mk, ``String.ofList, ``List,
   ``List.nil, ``List.cons, ``Quot, ``Quot.mk, ``Quot.lift, ``Quot.ind, ``Eq, ``eagerReduce,
   ``Lean.reduceBool, ``Lean.reduceNat]

private unsafe def level (l : Level) : SerM Unit :=
  memoBy (·.lvls[l]?) (fun s i => { s with lvls := s.lvls.insert l i }) do
  match l with
  | .zero => u8 4
  | .succ l => u8 5; level l
  | .max a b => u8 6; level a; level b
  | .imax a b => u8 7; level a; level b
  | .param n => u8 8; name n
  | .mvar m => u8 9; name m.name

private unsafe def names (ns : List Name) : SerM Unit := do
  nat ns.length
  for n in ns do name n

private def binfo (b : BinderInfo) : SerM Unit :=
  u8 (match b with | .default => 0 | .implicit => 1 | .strictImplicit => 2 | .instImplicit => 3)

private def hints : ReducibilityHints → SerM Unit
  | .opaque => u8 0
  | .abbrev => u8 1
  | .regular h => do u8 2; nat h.toNat

private def safety : DefinitionSafety → SerM Unit
  | .unsafe => u8 0
  | .safe => u8 1
  | .partial => u8 2

/-- The serialisation of one constant of the file for its key (`subkey`), and of a reference to a
constant: one of the header by its name, one of the file by its key. A constant of the file names
itself through its inductive block (an inductive and its constructors and recursor): such a reference
back into the constants being keyed is written by name. -/
private unsafe def cinfoKey (n : Name) : SerM Unit := do
  let k ← read
  if k.kind == 1 then
    let some ac := k.env.findAsync? n | setBad
    -- `whnf` unfolds no theorem below transparency `all` (which `decide` is never cached under)
    if ac.kind == .thm then
      u8 70; exprK ac.sig.get.type
    else
      let some c := k.env.find? n | setBad
      u8 71; cinfo c
      u8 (match getReducibilityStatusCore k.env n with
        | .reducible => 0 | .semireducible => 1 | .irreducible => 2 | _ => 3)
      match Meta.Match.Extension.getMatcherInfo? k.env n with
      | some mi => u8 1; str (reprStr mi)
      | none => u8 0
      match k.env.getProjectionFnInfo? n with
      | some pi => u8 1; cname pi.ctorName; nat pi.numParams; nat pi.i; bool pi.fromClass
      | none => u8 0
      let sn := Meta.mkSmartUnfoldingNameFor n
      if (k.env.find? sn).isSome then u8 1; cname sn else u8 0
  else
    let some c := k.kenv?.bind (·.find? n) | setBad
    u8 72; cinfo c
where
  cname (n : Name) : SerM Unit := do
    let k ← read
    if (k.env.getModuleIdxFor? n).isSome then
      if n == ``Lean.reduceBool || n == ``Lean.reduceNat then setBad
      u8 60; name n
    else if specialNames.contains n then
      setBad
    else if k.stack.head? == some n then
      u8 63
    else if k.stack.contains n then
      u8 62; name (privateToUserName n)
    else
      match ← subkey n with
      | some h => u8 61; bytes h
      | none => setBad
  subkey (n : Name) : SerM (Option ByteArray) := do
    let k ← read
    -- the memo is checked against an object the environment keeps (`findAsync?` builds a new one per call):
    -- the stored type of a theorem, else the `ConstantInfo`
    let obj? : Option NonScalar :=
      if k.kind == 1 then
        match k.env.findAsync? n with
        | some ac => if ac.kind == .thm then some (unsafeCast ac.sig.get.type) else (k.env.find? n).map (unsafeCast ·)
        | none => none
      else (k.kenv?.bind (·.find? n)).map (unsafeCast ·)
    let some obj := obj? | return none
    let mk := (n, k.kind)
    if let some (o, h) := (← k.ctx.memo.get)[mk]? then
      if ptrAddrUnsafe o == ptrAddrUnsafe obj then return some h
    let (_, s) ← ((cinfoKey n).run { k with stack := n :: k.stack }).run {}
    if s.bad then return none
    let h := sha256 s.out
    k.ctx.memo.modify (·.insert mk (obj, h))
    return some h
  exprK (e : Expr) : SerM Unit :=
    memoBy (·.exprs[ExactExpr.mk e]?) (fun s i => { s with exprs := s.exprs.insert ⟨e⟩ i }) do
    match e with
    | .bvar i => u8 10; nat i
    | .fvar f => u8 11; name f.name
    | .mvar m => u8 12; name m.name
    | .sort l => u8 13; level l
    | .const n ls => u8 14; cname n; nat ls.length; for l in ls do level l
    | .app f a => u8 15; exprK f; exprK a
    -- binder names are left out: the kernel never decides by them, and hygiene puts the module name in them
    | .lam _ t b bi => u8 16; exprK t; exprK b; binfo bi
    | .forallE _ t b bi => u8 17; exprK t; exprK b; binfo bi
    | .letE _ t v b nd => u8 18; exprK t; exprK v; exprK b; bool nd
    | .lit (.natVal n) => u8 19; nat n
    | .lit (.strVal s) => u8 20; str s
    | .mdata m b =>
      -- the kernel looks through metadata; the keys are written, the values only by kind
      u8 21; nat m.entries.length
      for (k, v) in m.entries do
        name k
        u8 (match v with
          | .ofString _ => 0 | .ofBool _ => 1 | .ofName _ => 2 | .ofNat _ => 3 | .ofInt _ => 4 | .ofSyntax _ => 5)
      exprK b
    | .proj s i b => u8 22; cname s; nat i; exprK b
  cnames (ns : List Name) : SerM Unit := do
    nat ns.length
    for n in ns do cname n
  cval (v : ConstantVal) : SerM Unit := do
    names v.levelParams; exprK v.type
  cinfo (c : ConstantInfo) : SerM Unit := do
    match c with
    | .axiomInfo v => u8 30; cval v.toConstantVal; bool v.isUnsafe
    | .defnInfo v => u8 31; cval v.toConstantVal; exprK v.value; hints v.hints; safety v.safety; cnames v.all
    | .thmInfo v => u8 32; cval v.toConstantVal; exprK v.value; cnames v.all
    | .opaqueInfo v => u8 33; cval v.toConstantVal; exprK v.value; bool v.isUnsafe; cnames v.all
    | .quotInfo v =>
      u8 34; cval v.toConstantVal
      u8 (match v.kind with | .type => 0 | .ctor => 1 | .lift => 2 | .ind => 3)
    | .inductInfo v =>
      u8 35; cval v.toConstantVal; nat v.numParams; nat v.numIndices; cnames v.all; cnames v.ctors
      nat v.numNested; bool v.isRec; bool v.isUnsafe; bool v.isReflexive
    | .ctorInfo v =>
      u8 36; cval v.toConstantVal; cname v.induct; nat v.cidx; nat v.numParams; nat v.numFields; bool v.isUnsafe
    | .recInfo v =>
      u8 37; cval v.toConstantVal; cnames v.all; nat v.numParams; nat v.numIndices; nat v.numMotives
      nat v.numMinors; nat v.rules.length
      for r in v.rules do cname r.ctor; nat r.nfields; exprK r.rhs
      bool v.k; bool v.isUnsafe

/-- `all` of the declaration, its own name written as a marker. -/
private unsafe def allOf (own : Name) (all : List Name) : SerM Unit := do
  nat all.length
  for n in all do
    if n == own then u8 0 else do u8 1; cinfoKey.cname n

private unsafe def declSer (d : Declaration) : SerM Unit := do
  let e := cinfoKey.exprK
  match d with
  | .thmDecl v => u8 40; names v.levelParams; e v.type; e v.value; allOf v.name v.all
  | .defnDecl v =>
    u8 41; names v.levelParams; e v.type; e v.value; hints v.hints; safety v.safety; allOf v.name v.all
  | .opaqueDecl v => u8 42; names v.levelParams; e v.type; e v.value; bool v.isUnsafe; allOf v.name v.all
  | _ => u8 255

/-- A mutual block names its other members, which are not in the environment yet: never cached. -/
private def eligible : Declaration → Bool
  | .thmDecl _ | .defnDecl _ | .opaqueDecl _ => true
  | _ => false

/-- Whether a constant the kernel treats by name is one of the file (the kernel makes some of them from
literals, without a reference in a term): then nothing is cached. -/
private def specialInFile (env : Environment) (find : Name → Bool) : Bool :=
  specialNames.toList.any fun n => find n && (env.getModuleIdxFor? n).isNone

/-- The key of `decl` over `env`, or `none` when it is not cached: a constant it names (transitively) is
missing from the kernel environment, as its own name is when it refers to itself. -/
@[noinline] private unsafe def keyOf (env : Environment) (kenv : Kernel.Environment) (ctx : Ctx)
    (header : String) (rd : USize) (decl : Declaration) : BaseIO (Option ByteArray) := do
  if decl.getNames.any (kenv.find? · |>.isSome) then return none
  if specialInFile env (kenv.find? · |>.isSome) then return none
  let go : SerM Unit := do
    str s!"leanfast-decl2|{Lean.githash}"; str header; nat rd.toNat
    bool env.header.isModule; bool kenv.quotInit
    declSer decl
  let (_, s) ← (go.run { env, kenv? := some kenv, kind := 0, ctx, stack := decl.getNames }).run {}
  return if s.bad then none else some (sha256 s.out)

/-- `LEANFAST_DECIDE_PAR=1`, with the declaration cache on: kernel splitting and pieces checked beside `decide`.
`test-reject` (tests only) checks every piece with a limit of one heartbeat, so that the kernel rejects it. -/
initialize parEnabled : Bool ← do
  let v ← IO.getEnv "LEANFAST_DECIDE_PAR"
  return enabled && (v == some "1" || v == some "test-reject")

initialize parTestReject : Bool ← return parEnabled && (← IO.getEnv "LEANFAST_DECIDE_PAR") == some "test-reject"

/-- The kernel's heartbeat limit for a piece. -/
def pieceHb (hb : USize) : USize := if parTestReject then 1 else hb

/-! ## Kernel splitting (`LEANFAST_DECIDE_PAR=1`)

A closed subterm `of_decide_eq_true p inst h` of a declaration's value is a proof of `p` that needs nothing
from around it. Such pieces are checked by the kernel as theorems of their own (in parallel, and as soon
as `decide` has built them: `Engine.launchPiece`), and the rest as one declaration in which every piece is
a hypothesis: `fun (h₁ : p₁) … (hₖ : pₖ) => value[hᵢ/pieceᵢ] : ∀ h₁ … hₖ, type`. If the kernel accepts
the pieces and the rest, the value with the pieces put back has the type (substitution: the pieces are closed
and the type does not mention them), so the declaration is added without a check of its own. The kernel
heartbeats of the pieces and the rest are summed and held to the margin of a cache hit; anything else, and
any rejection, checks the declaration whole, as stock does. -/

/-- The name of a piece: `Engine.launchPiece` and the hook must give equal declarations, and so equal keys. -/
def pieceName : Name := `_leanfast_decide_spec

/-- How long a check of a piece that another thread has claimed is waited for before it may be claimed again. -/
def pieceStaleNs : UInt64 := 600000000000

/-- The declaration of a piece `pf : p`, as `Engine.launchPiece` makes it. -/
def pieceDecl (p pf : Expr) : Declaration :=
  .thmDecl { name := pieceName, levelParams := (collectLevelParams (collectLevelParams {} p) pf).params.toList
             type := p, value := pf }

@[extern "lean_environment_add"] private opaque kernelAdd (env : Kernel.Environment) (c : ConstantInfo) :
  Kernel.Environment

/-- A kernel environment for checking `e` now, while the kernel checks of the file's earlier declarations may
still run (`Environment.toKernelEnv` would wait for all of them): the header's kernel environment
(`Tag.kenv0?`) and the constants of the file `e` uses, transitively, as elaborated. A piece accepted over it
is accepted over any kernel environment whose constants have the same content, which its key states.
`none` when a constant is not found. -/
def pieceKernelEnv (env : Environment) (e : Expr) : Option Kernel.Environment := Id.run do
  let some k0 := (tagExt.getState env).kenv0? | return none
  let mut k := k0
  let mut seen : Std.HashSet Name := {}
  let mut todo := e.getUsedConstants.toList
  while true do
    match todo with
    | [] => break
    | n :: rest =>
      todo := rest
      if seen.contains n || (k0.find? n).isSome then continue
      seen := seen.insert n
      let some c := env.find? n | return none
      let mut used := c.type.getUsedConstants
      if let some v := c.value? (allowOpaque := true) then used := used ++ v.getUsedConstants
      match c with
      | .inductInfo v => used := used ++ v.all.toArray ++ v.ctors.toArray
      | .ctorInfo v => used := used.push v.induct
      | .recInfo v => used := used ++ v.all.toArray ++ (v.rules.toArray.flatMap (·.rhs.getUsedConstants))
      | .defnInfo v => used := used ++ v.all.toArray
      | .thmInfo v => used := used ++ v.all.toArray
      | _ => pure ()
      todo := used.toList ++ todo
      k := kernelAdd k c
  return some k

/-- The distinct closed `of_decide_eq_true` subterms of `e`, outermost first. -/
private unsafe def collectPieces (e : Expr) : Array Expr :=
  (go e |>.run ({}, #[])).2.2
where
  go (e : Expr) : StateM (Std.HashSet USize × Array Expr) Unit := do
    let a := ptrAddrUnsafe e
    if (← get).1.contains a then return
    modify fun (v, ps) => (v.insert a, ps)
    if e.isAppOfArity ``of_decide_eq_true 3 && !e.hasLooseBVars && !e.hasFVar && !e.hasMVar then
      modify fun (v, ps) => (v, if ps.contains e then ps else ps.push e)
      return
    match e with
    | .app f x => go f; go x
    | .lam _ t b _ | .forallE _ t b _ => go t; go b
    | .letE _ t v b _ => go t; go v; go b
    | .mdata _ b | .proj _ _ b => go b
    | _ => pure ()

/-- The kernel heartbeats of the accepted piece `key`, waiting for a check another thread runs; `none` when
the kernel rejected it. -/
private partial def awaitPiece (ctx : Ctx) (kenv : Kernel.Environment) (hb rd : USize) (d : Declaration)
    (tk : Option IO.CancelToken) (key : ByteArray) : BaseIO (Option UInt64) := do
  let t0 ← IO.monoNanosNow
  let ent ← beginKey key t0.toUInt64 pieceStaleNs
  if ent != 0 && (← isDone ent) then return some (← entryK ent)
  if ent == 0 || ent % 2 == 1 then
    let (ok, k, a) ← kernelIO kenv (pieceHb hb) rd d tk
    ctx.cell.add 11 1
    if ent != 0 then
      if ok then publish ent k a (((← IO.monoNanosNow) - t0) / 1000000).toUInt64 else fail ent
    return if ok then some k else none
  waitEntry ent waitBoundNs
  ctx.cell.add 12 (((← IO.monoNanosNow) - t0) / 1000000).toUInt64
  awaitPiece ctx kenv hb rd d tk key

/-- `decl` checked as its pieces and the rest: the kernel heartbeats and allocations it took, or `none` when
it was not split or not accepted that way. `k0` is the kernel's count at the start, for the margin. -/
private unsafe def splitCheck (env : Environment) (kenv : Kernel.Environment) (ctx : Ctx) (header : String)
    (hb rd : USize) (decl : Declaration) (tk : Option IO.CancelToken) (k0 : UInt64) (whole : ByteArray) :
    BaseIO (Option (UInt64 × UInt64)) := do
  let some (name, lps, type, value) := match decl with
      | .thmDecl v => some (v.name, v.levelParams, v.type, v.value)
      | .defnDecl v => if v.safety == DefinitionSafety.safe then some (v.name, v.levelParams, v.type, v.value) else none
      | _ => none
    | return none
  let pieces := collectPieces value
  if pieces.isEmpty then return none
  let mut work := #[]
  for pf in pieces do
    let d := pieceDecl (Expr.appArg! (Expr.appFn! (Expr.appFn! pf))) pf
    let some key ← keyOf env kenv ctx header rd d | return none
    -- the declaration is this piece: its entry is the one the hook holds
    if key == whole then return none
    work := work.push (d, key)
  let tasks ← work.mapM fun (d, key) => BaseIO.asTask (prio := .dedicated) (awaitPiece ctx kenv hb rd d tk key)
  let mut kp : UInt64 := 0
  for t in tasks do
    let some k ← IO.wait t | return none
    kp := kp + k
  let idx : Std.HashMap Expr Nat := pieces.foldl (init := {}) fun m pf => m.insert pf m.size
  let hs := pieces.mapIdx fun i _ => Expr.fvar ⟨.num `_leanfast_piece i⟩
  let body := (value.replace fun e => (idx[e]?).map (hs[·]!)).abstract hs
  let ps := pieces.toList.map fun (pf : Expr) => pf.appFn!.appFn!.appArg!
  let rest : Declaration := .defnDecl {
    name, levelParams := lps, hints := .opaque, safety := .safe, all := [name]
    type := ps.foldr (fun p b => .forallE `h p b .default) type
    value := ps.foldr (fun p b => .lam `h p b .default) body }
  let t0 ← IO.monoNanosNow
  let (ok, kr, ar) ← kernelIO kenv hb rd rest tk
  ctx.cell.add 13 (((← IO.monoNanosNow) - t0) / 1000000).toUInt64
  unless ok do return none
  let k := kp + kr
  unless hb == 0 || (k0 + k).toNat * hitShare.2 ≤ hb.toNat * hitShare.1 do return none
  ctx.cell.add 10 1
  return some (k, ar)


/-- The fingerprint of a closed term as the elaborator sees it: imported constants by name, constants of
the file by the key of their content, transitively (for a theorem its statement; for anything else its
`ConstantInfo` with reducibility, matcher, projection and smart-unfolding information), under the header's
identity (`Tag.header`). Two terms with equal fingerprints mean the same thing to `whnf`, `isDefEq` and
instance search in any check of that header, provided options, transparency and local context agree (they
are not part of it). `none` for a term with free variables or metavariables (abstract the local context
first), or when the file defines a constant the kernel treats by name. Uses the check's memo when the
environment carries one (`withCtx`). -/
unsafe def exprKeyImpl (env : Environment) (e : Expr) : BaseIO (Option ByteArray) := do
  if e.hasFVar || e.hasMVar then return none
  let tag := tagExt.getState env
  let ctx ← match tag.ctx? with
    | some c => pure c
    | none => Ctx.new
  if specialInFile env (env.contains ·) then return none
  let go : SerM Unit := do
    str s!"leanfast-expr1|{Lean.githash}"; str tag.header; bool env.header.isModule
    cinfoKey.exprK e
  let (_, s) ← (go.run { env, kenv? := none, kind := 1, ctx }).run {}
  return if s.bad then none else some (sha256 s.out)

@[implemented_by exprKeyImpl]
opaque exprKey (env : Environment) (e : Expr) : BaseIO (Option ByteArray)

/-! ## The hook -/

/-- Test only (`LEANFAST_TEST_EXPRKEY=1`): the hook writes `exprKey` of the value of each definition named
`exprKeyProbe` to standard error, which the check's output carries, as `exprKey <hex>` or `exprKey none`
(tests/test_exprkey.py). -/
initialize testExprKey : Bool ← return (← IO.getEnv "LEANFAST_TEST_EXPRKEY") == some "1"

@[export lf_decl_add]
private unsafe def declAddImpl (env : Environment) (hb rd : USize) (decl : Declaration)
    (tk : Option IO.CancelToken) (a0 k0 : UInt64) : Except Kernel.Exception Environment × UInt64 × UInt64 :=
  unsafeBaseIO do
    let real := realIO env hb rd decl tk a0 k0
    if testExprKey then
      if let .defnDecl { name := .str _ "exprKeyProbe", value, .. } := decl then
        let hex (b : ByteArray) : String :=
          b.foldl (fun acc x => acc ++ (if x < 16 then "0" else "") ++ String.ofList (Nat.toDigits 16 x.toNat)) ""
        let k ← exprKey env value
        discard <| (IO.eprintln s!"exprKey {(k.map hex).getD "none"}").toBaseIO
    let tag := tagExt.getState env
    let some ctx := tag.ctx? | real
    let cell := ctx.cell
    if tag.header.isEmpty || !eligible decl then return ← real
    let kenv := env.toKernelEnv
    if kenv.isDiagnosticsEnabled then return ← real
    let ka ← IO.getNumHeartbeats
    let tk0 ← IO.monoNanosNow
    let key? ← keyOf env kenv ctx tag.header rd decl
    let tk1 ← IO.monoNanosNow
    cell.add 7 ((tk1 - tk0) / 1000).toUInt64
    cell.add 8 ((← IO.getNumHeartbeats) - ka).toUInt64
    let some key := key? | real
    let t0 ← IO.monoNanosNow
    -- with pieces checked beside `decide`, a long pending check is the one this declaration needs, not a stale one
    let ent ← beginKey key t0.toUInt64 (if parEnabled then pieceStaleNs else waitBoundNs)
    if ent == 0 then return ← real
    let mut ent := ent
    let mut claimed := ent % 2 == 1
    if parEnabled then
      -- a declaration that is a single piece is being checked beside its `decide` (`Engine.launchPiece`)
      while !claimed && !(← isDone ent) do
        waitEntry ent waitBoundNs
        let e2 ← beginKey key (← IO.monoNanosNow).toUInt64 pieceStaleNs
        if e2 == 0 then break
        ent := e2
        claimed := e2 % 2 == 1
      cell.add 3 (((← IO.monoNanosNow) - t0) / 1000000).toUInt64
    if !claimed && !(← isDone ent) then
      waitEntry ent waitBoundNs
      cell.add 3 (((← IO.monoNanosNow) - t0) / 1000000).toUInt64
    if ← isDone ent then
      let k ← entryK ent
      if hb == 0 || (k0 + k).toNat * hitShare.2 ≤ hb.toNat * hitShare.1 then
        if let .ok env' := addUnchecked env decl then
          cell.add 0 1
          cell.add 2 (← entryMs ent)
          return (.ok env', a0 + (← entryA ent), k0 + k)
    let t1 ← IO.monoNanosNow
    if parEnabled then
      if let some (k, a) ← splitCheck env kenv ctx tag.header hb rd decl tk k0 key then
        if let .ok env' := addUnchecked env decl then
          cell.add 1 1
          publish ent k a (((← IO.monoNanosNow) - t1) / 1000000).toUInt64
          return (.ok env', a0 + a, k0 + k)
    let (r, a1, k1) ← real
    let ms := ((← IO.monoNanosNow) - t1) / 1000000
    cell.add 1 1
    match r with
    | .ok _ => publish ent (k1 - k0) (a1 - a0) ms.toUInt64
    | .error _ => if claimed then fail ent
    return (r, a1, k1)

/-- Whether the kernel accepts `decl` over `kenv`, which is `env.toKernelEnv` (`Kernel.Environment.addDeclCore`
with `hb`, `rd`, `tk`), answered from the cache under the rules of `declAddImpl` and counted with it. For
the kernel checks the engine runs itself (`decide` beside the evaluation, `Engine.launchSpec`). -/
unsafe def kernelAcceptsImpl (env : Environment) (kenv : Kernel.Environment) (hb rd : USize) (decl : Declaration)
    (tk : Option IO.CancelToken) : BaseIO Bool := do
  let real := kernelIO kenv hb rd decl tk
  let tag := tagExt.getState env
  let some ctx := tag.ctx? | return (← real).1
  if tag.header.isEmpty || !eligible decl || kenv.isDiagnosticsEnabled then return (← real).1
  let cell := ctx.cell
  let ka ← IO.getNumHeartbeats
  let tk0 ← IO.monoNanosNow
  let key? ← keyOf env kenv ctx tag.header rd decl
  cell.add 7 (((← IO.monoNanosNow) - tk0) / 1000).toUInt64
  cell.add 8 ((← IO.getNumHeartbeats) - ka).toUInt64
  let some key := key? | return (← real).1
  let t0 ← IO.monoNanosNow
  let ent ← beginKey key t0.toUInt64 waitBoundNs
  if ent == 0 then return (← real).1
  let claimed := ent % 2 == 1
  if !claimed && !(← isDone ent) then
    waitEntry ent waitBoundNs
    cell.add 3 (((← IO.monoNanosNow) - t0) / 1000000).toUInt64
  if ← isDone ent then
    let k ← entryK ent
    let k0 ← kernelBeatsGet
    if hb == 0 || (k0 + k).toNat * hitShare.2 ≤ hb.toNat * hitShare.1 then
      cell.add 0 1
      cell.add 2 (← entryMs ent)
      kernelBeatsSet (k0 + k)
      return true
  let t1 ← IO.monoNanosNow
  let (ok, k, a) ← real
  cell.add 1 1
  if ok then publish ent k a (((← IO.monoNanosNow) - t1) / 1000000).toUInt64
  else if claimed then fail ent
  return ok

@[implemented_by kernelAcceptsImpl]
opaque kernelAccepts (env : Environment) (kenv : Kernel.Environment) (hb rd : USize) (decl : Declaration)
  (tk : Option IO.CancelToken) : BaseIO Bool

/-- The counters of `cell`: hits, misses, saved ms, waited ms. -/
def Cell.read (c : Cell) : BaseIO (Nat × Nat × Nat × Nat) :=
  return ((← c.get 0).toNat, (← c.get 1).toNat, (← c.get 2).toNat, (← c.get 3).toNat)

/-- Time (µs) and allocations spent on declaration keys. -/
def Cell.readKey (c : Cell) : BaseIO (Nat × Nat) :=
  return ((← c.get 7).toNat, (← c.get 8).toNat)

/-- Kernel splitting: declarations accepted as pieces and rest, pieces this check ran, ms waited for pieces
other threads ran, ms of the rests. -/
def Cell.readSplit (c : Cell) : BaseIO (Nat × Nat × Nat × Nat) :=
  return ((← c.get 10).toNat, (← c.get 11).toNat, (← c.get 12).toNat, (← c.get 13).toNat)

/-- The counters of `decide`'s evaluation: hits, misses, saved ms, key µs. -/
def Cell.readDecide (c : Cell) : BaseIO (Nat × Nat × Nat × Nat) :=
  return ((← c.get 4).toNat, (← c.get 5).toNat, (← c.get 6).toNat, (← c.get 9).toNat)

/-! ## `decide`'s evaluation

Stock `decide` (Lean/Elab/Tactic/Decide.lean, `doElab`) builds the proof `of_decide_eq_true p inst rfl`
with instance synthesis, then reduces the instance with `whnf` at default transparency and accepts when
it reaches `isTrue`. `evalDecideCached` does the same, except that an instance it has seen reduce to
`isTrue` before is not reduced again; the heartbeats that reduction used are charged instead, and it is
taken only within `hitShare` of `maxHeartbeats`. Only successes are stored, so every failure message is
stock's; the kernel still checks the proof (through the cache above).

What `whnf` can depend on besides the term, and how the key covers it: the header (its identity); the
constants of the file (their `ConstantInfo`, with `_sunfold` versions, reducibility status, matcher and
projection information; theorems by their type, as `whnf` does not unfold them below transparency
`all`); options (but `maxHeartbeats`, which the heartbeat rule covers), the `Meta` configuration and
transparency, written whole. Nothing is cached when the file
changed the reducibility of an imported constant or activated scoped reducibility (the second stage of
`reducibilityExtraExt` is not empty), under transparency `all`, with a `canUnfold?` hook, or with traces,
diagnostics or the profiler on. -/

open Elab Term in
/-- The private declaration `n` of module `m`, as an ordinary type-checked constant. -/
local elab "private_decl% " m:ident n:ident : term => do
  Meta.mkConstWithFreshMVarLevels (mkPrivateNameCore m.getId n.getId)

open Meta in
@[noinline] private unsafe def decideKey (ctx : Ctx) (inst : Expr) : MetaM (Option ByteArray) := do
  let env ← getEnv
  let tag := tagExt.getState env
  if tag.header.isEmpty || inst.hasFVar || inst.hasMVar then return none
  let t ← getTransparency
  if t == .all || (← read).canUnfold?.isSome then return none
  unless (reducibilityExtraExt.getState env).map₂.toList.isEmpty do return none
  if specialInFile env (env.find? · |>.isSome) then return none
  let opts ← getOptions
  let cfg ← getConfig
  let go : SerM Unit := do
    str s!"leanfast-decide2|{Lean.githash}"; str tag.header; str (toString (opts.erase `maxHeartbeats)); str (reprStr cfg)
    u8 (match t with | .all => 0 | .default => 1 | .reducible => 2 | .instances => 3 | _ => 4)
    bool env.header.isModule
    cinfoKey.exprK inst
  let (_, s) ← (go.run { env, kenv? := none, kind := 1, ctx }).run {}
  return if s.bad then none else some (sha256 s.out)

open Elab Tactic Meta in
/-- `decide`, as stock's `evalDecide`, with the evaluation cached (see above). -/
unsafe def evalDecideCachedImpl : Tactic := fun stx => do
  let cfg ← elabDecideConfig stx[1]
  let opts ← getOptions
  let some ctx := (tagExt.getState (← getEnv)).ctx? | evalDecide stx
  let cell := ctx.cell
  if cfg.kernel || cfg.native || cfg.revert || diagnostics.get opts || profiler.get opts || opts.hasTrace then
    return ← evalDecide stx
  closeMainGoalUsing `decide fun expectedType _ => do
    let expectedType ← (private_decl% Lean.Elab.Tactic.Decide Lean.Elab.Tactic.preprocessPropToDecide :
      Expr → TermElabM Expr) expectedType
    let pf ← mkDecideProof expectedType
    let s := pf.appFn!.appArg!
    -- what the cache allocates is not charged: the count is set back before `whnf` and after it
    let a0 ← IO.getNumHeartbeats
    let tk ← IO.monoNanosNow
    let key? ← decideKey ctx s
    cell.add 9 (((← IO.monoNanosNow) - tk) / 1000).toUInt64
    let ctx ← readThe Core.Context
    let mut ent : USize := 0
    if let some key := key? then
      let t0 ← IO.monoNanosNow
      ent ← beginKey key t0.toUInt64 waitBoundNs
      if ent != 0 && ent % 2 == 0 && !(← isDone ent) then waitEntry ent waitBoundNs
      if ent != 0 && (← isDone ent) then
        let k := (← entryK ent).toNat
        let used := (← IO.getNumHeartbeats) - ctx.initHeartbeats
        if ctx.maxHeartbeats == 0 || (used + k) * hitShare.2 ≤ ctx.maxHeartbeats * hitShare.1 then
          cell.add 4 1
          cell.add 6 (← entryMs ent)
          IO.setNumHeartbeats (a0 + k)
          return pf
    let t1 ← IO.monoNanosNow
    IO.setNumHeartbeats a0
    let r ← try withAtLeastTransparency .default <| whnf s
      catch ex => do
        let a1 ← IO.getNumHeartbeats
        if ent % 2 == 1 then fail ent
        IO.setNumHeartbeats a1
        throw ex
    let a1 ← IO.getNumHeartbeats
    if key?.isSome then cell.add 5 1
    if r.isAppOf ``isTrue then
      if ent != 0 then publish ent (a1 - a0).toUInt64 0 (((← IO.monoNanosNow) - t1) / 1000000).toUInt64
      IO.setNumHeartbeats a1
      return pf
    else
      if ent % 2 == 1 then fail ent
      IO.setNumHeartbeats a1
      throwError MessageData.ofLazyM (es := #[expectedType]) do
        (private_decl% Lean.Elab.Tactic.Decide Lean.Elab.Tactic.evalDecideCore.diagnose :
          Name → Expr → Expr → Expr → MetaM MessageData) `decide expectedType s r

@[implemented_by evalDecideCachedImpl]
opaque evalDecideCached : Elab.Tactic.Tactic

/-- `env` with `evalDecideCached` as the only elaborator of `decide`, under stock's name. -/
def withCachedDecide (env : Environment) : Environment :=
  let entry : KeyedDeclsAttribute.AttributeEntry Elab.Tactic.Tactic :=
    { key := ``Lean.Parser.Tactic.decide, declName := ``Lean.Elab.Tactic.evalDecide, value := evalDecideCached
      isBuiltin := true }
  Elab.Tactic.tacticElabAttribute.ext.modifyState env fun st =>
    { st with table := st.table.insert entry.key [entry] }

/-- `LEANFAST_DECIDE_CACHE=1`, with the declaration cache on: `decide`'s evaluation is cached too. -/
initialize decideEnabled : Bool ← return enabled && (← IO.getEnv "LEANFAST_DECIDE_CACHE") == some "1"

/-- `env` for a header state of identity `ident`. -/
def withHeader (env : Environment) (ident : String) : Environment :=
  if !enabled then env else
  let env := tagExt.modifyState env fun t =>
    { t with header := ident, kenv0? := if parEnabled then some env.toKernelEnv else none }
  if decideEnabled then withCachedDecide env else env

end Leanfast.DeclCache
