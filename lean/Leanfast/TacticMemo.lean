import Lean

/-!
# Tactic results keyed by the goal

`LEANFAST_TACTIC_LOG=FILE`: every tactic run that closes its main goal is written to FILE as one JSON line
(see `Line`), so that the hit rate and the time a memo of closing tactics would save can be read off real
runs before such a memo exists. Nothing else changes: the elaborator of every tactic of the header state
is wrapped under its own declaration name (the info trees, `[no_fallback]` and the module-use records
read that name), the wrapper runs the stock elaborator unchanged, and what it does itself is taken back
from the heartbeat count, which `maxHeartbeats` is compared with. The key is computed from the metavariable
context without changing it.

A run closes its goal when, afterwards, the goal it was started on (the first one) is assigned, its proof
has no metavariables left, and every goal that remains was one of the other goals before it. Runs shorter
than `LEANFAST_TACTIC_LOG_MS` (default 1) are not written.

## The memo (`LEANFAST_TACTIC_MEMO=1`)

A closing run of at least `LEANFAST_TACTIC_LOG_MS` is stored under its key (`Line.key`) when all it did
besides assigning the goal can be done again exactly: no messages and no info trees under it but those of
terms it elaborated before its search (see "Elaboration before the search" below), no change to
the elaborator's pending work (synthetic and pending metavariables, postponed universe constraints,
`let rec`s), and in the environment nothing but auxiliary lemmas made by `mkAuxLemma` (as `omega` and
`grind` make them: names `<decl>.<kind>_<n>...`) and the module uses that `shake` reads. Stored: the proof
over the goal's local context, those lemmas, the module uses, the heartbeats, and how far the run moved
the name and metavariable counters. Under the same key a later run is answered from the entry instead:
the lemmas are made again by `mkAuxLemma` (so they get the names stock gives them here), the proof is
the stored one over the current hypotheses, the counters move as far as they moved, and the heartbeats
are charged. Not taken: with traces, the profiler or diagnostics on; when a constant of the file that the
proof uses is gone or is another constant now (type, and value for a definition); within 10 % of
`maxHeartbeats` (where stock may stop with a timeout); for tactic kinds that never stored an entry.
The kernel checks every declaration whole: a wrong reuse can only be a kernel error, and the engine
then checks the file again without the memo (`Tag.hits?`, `Engine.check`) and stores no command result
with a kernel error while the memo is on.

At most one auxiliary lemma per stored run (the order several were made in is not recorded). At most
`LEANFAST_TACTIC_MEMO_MAX` entries (default 20,000) in the process; beyond that nothing more is stored.
At most `LEANFAST_TACTIC_MEMO_MB` (default 256) of estimated bytes (`Entry.bytes`): beyond that the
entries used longest ago are evicted (`store`).
Entries are shared by every check of the process; a command reads the table once, when it starts, and
sees what earlier commands stored (`publish`).

What the key holds of the file before the command is the engine's signature chain without the plain
theorems and definitions (`Engine.memoNeutralDecl`: no attributes, `deriving`, `unsafe` or `partial`),
and the constants of the file the run can name (`fileFp`). So inserting or changing lemmas above an
unchanged proof keeps its answers, unless the proof names them. What stock can still do differently then:
- a tactic that reaches a plain constant without a name in its syntax or goal: `exact?` and the rest of
  the search family keep the whole chain (`searches`); a library tactic that walks the environment's
  constants (not through an attribute or an extension, which the chain holds) is not known to us;
- a name in a term that elaboration builds from parts (`mkIdent` in a macro of the file, `decl_name%`) is
  not seen in the syntax, but a macro of the file is in the chain;
- a different heartbeat count: the answer charges the stored run's heartbeats (as before), and an inserted
  lemma changes nothing a tactic run counts;
- the messages a run makes, which the plan makes again (as before).
A wrong proof cannot come of it: the kernel checks every declaration whole (see above).
-/

namespace Leanfast.TacticMemo
open Lean Elab Tactic Meta

initialize logPath? : Option System.FilePath ← return (← IO.getEnv "LEANFAST_TACTIC_LOG").map (⟨·⟩)

initialize minMs : Nat ← return ((← IO.getEnv "LEANFAST_TACTIC_LOG_MS").bind (·.toNat?)).getD 1

/-- Whether tactic runs are written (`LEANFAST_TACTIC_LOG`). -/
def logging : Bool := logPath?.isSome

initialize memoOn : Bool ← return (← IO.getEnv "LEANFAST_TACTIC_MEMO") == some "1"

/-- Runs shorter than this many ms (`LEANFAST_TACTIC_MEMO_MIN_MS`, default 10) are not stored: what an
entry costs to make grows with the proof, and a short run saves little. -/
initialize memoMinMs : Nat ← return ((← IO.getEnv "LEANFAST_TACTIC_MEMO_MIN_MS").bind (·.toNat?)).getD 10

initialize memoMax : Nat ← return ((← IO.getEnv "LEANFAST_TACTIC_MEMO_MAX").bind (·.toNat?)).getD 20000

/-- The table's budget in bytes (`LEANFAST_TACTIC_MEMO_MB`, default 256; `LEANFAST_TACTIC_MEMO_BYTES`
for tests), as `Entry.bytes` counts them. -/
initialize memoBudget : Nat ← do
  if let some b := (← IO.getEnv "LEANFAST_TACTIC_MEMO_BYTES").bind (·.toNat?) then return b
  return ((← IO.getEnv "LEANFAST_TACTIC_MEMO_MB").bind (·.toNat?)).getD 256 * 1024 * 1024

/-- Whether tactic elaborators are wrapped at all. -/
def active : Bool := logging || memoOn

/-- `LEANFAST_TACTIC_MEMO_PROF=1` (or `wait`): where the wrapper's time goes, process-wide (`status`, "prof"). -/
initialize profOn : Bool ← return (← IO.getEnv "LEANFAST_TACTIC_MEMO_PROF") matches some "1" | some "wait"

/-- `profNames[i]`: counter `i` of `profRef`. -/
def profNames : Array String := #["calls", "lookupKeys", "lookupNs", "hits", "answerNs", "closing", "storeKeyNs",
  "kernelWaitNs", "entryNs", "planNs", "storeNs", "stored"]

/-- `LEANFAST_TACTIC_MEMO_PROF=wait`: also wait for the kernel after each closing run, as the wrapper once
did, and count the time (`kernelWaitNs`). -/
initialize profWait : Bool ← return (← IO.getEnv "LEANFAST_TACTIC_MEMO_PROF") == some "wait"

initialize profRef : IO.Ref (Array Nat) ← IO.mkRef (Array.replicate 12 0)

/-- Store-side ns by tactic kind: (closing runs, ns in key, wait and entry). -/
initialize profKinds : IO.Ref (Std.HashMap Name (Nat × Nat)) ← IO.mkRef {}

@[inline] def prof (i : Nat) (x : Nat) : BaseIO Unit := do
  if profOn then profRef.modify fun a => a.modify i (· + x)


private def mix (h : UInt64) (x : UInt64) : UInt64 := mixHash h x

/-- The syntax without positions: kinds, atoms and identifiers. -/
private partial def synHash : Syntax → UInt64
  | .missing => 3
  | .node _ k args => args.foldl (fun h a => mix h (synHash a)) (mix 5 (hash k))
  | .atom _ v => mix 7 (hash v)
  | .ident _ _ v _ => mix 11 (hash v)

/-- The goal `g` as it reads: its target and every hypothesis (user name, binder kind, type and value)
with the metavariables assigned in `mctx` instantiated and the free variables replaced by their position
in the context. Two hashes of one walk, as one 128-bit key with the syntax and the rest; and the
expressions it read (the types and values of the hypotheses and the target). -/
private def goalRead (mctx : MetavarContext) (g : MVarId) : Option ((UInt64 × UInt64) × Array Expr) := do
  let decl ← mctx.findDecl? g
  let inst (e : Expr) : Expr := (instantiateMVarsCore mctx e).1
  let mut fvars : Array Expr := #[]
  let mut h1 : UInt64 := 13
  let mut h2 : UInt64 := 17
  let mut read : Array Expr := #[]
  for d in decl.lctx do
    let ty := (inst d.type).abstract fvars
    if ty.hasMVar then none
    read := read.push ty
    h1 := mix (mix h1 (hash d.userName)) ty.hash
    h2 := mix (mix (mix h2 ty.hash) (hash d.userName)) (if d.isLet then 1 else 2)
    if let some v := d.value? then
      let v := (inst v).abstract fvars
      if v.hasMVar then none
      read := read.push v
      h1 := mix h1 v.hash
      h2 := mix (mix h2 v.hash) 19
    h1 := mix h1 (match d.binderInfo with
      | .default => 41 | .implicit => 43 | .strictImplicit => 47 | .instImplicit => 53)
    fvars := fvars.push d.toExpr
  let t := (inst decl.type).abstract fvars
  if t.hasMVar then none
  return ((mix h1 t.hash, mix (mix h2 23) t.hash), read.push t)

private def goalHash (mctx : MetavarContext) (g : MVarId) : Option (UInt64 × UInt64) :=
  (goalRead mctx g).map (·.1)

private def hex (n : UInt64) : String :=
  let s := String.ofList (Nat.toDigits 16 n.toNat)
  "".pushn '0' (16 - s.length) ++ s

/-- The namespace and the open declarations, which decide what names in the tactic's syntax mean. -/
private def scopeHash (ctx : Core.Context) : UInt64 :=
  ctx.openDecls.foldl (init := mix 37 (hash ctx.currNamespace)) fun h d => match d with
    | .simple ns except => except.foldl (fun h n => mix h (hash n)) (mix (mix h 1) (hash ns))
    | .explicit id decl => mix (mix (mix h 2) (hash id)) (hash decl)

/-- The options a tactic's result can depend on: all but the linters'. -/
private def optionsHash (o : Options) : UInt64 := Id.run do
  let mut h : UInt64 := 29
  for (k, v) in o do
    unless (`linter).isPrefixOf k do h := mix (mix h (hash k)) (hash (toString v))
  return h

/-- One line of the log. -/
structure Line where
  /-- 32 hex digits over the tactic's syntax without positions, the goal (`goalHash`), the options but the
  linters' and the header identity (step 0's key). -/
  key    : String
  /-- The syntax kind of the tactic. -/
  kind   : String
  /-- The elaborator that ran (its declaration name). -/
  elaborator : String
  /-- Wall time of the run, ms, and its start (ms of the process's monotonic clock). -/
  ms     : Float
  start  : Float
  /-- Heartbeats the run used (the allocation count; `maxHeartbeats` counts thousands). -/
  hb     : Nat
  /-- The environment is another object afterwards (an auxiliary declaration, or any extension state). -/
  env    : Bool
  /-- Messages were added to the log. -/
  msgs   : Bool
  check  : Nat
  decl   : String
  /-- The tactic's text, the first 120 characters on one line. -/
  text   : String
  /-- With the memo: "hit" (answered from it; `ms` is then the time of the answer, `hb` what was
  charged), "stored", "refused" (an entry under the key did not apply, `why` says why; the run that
  follows has its own line), or "". -/
  memo   : String := ""
  /-- The key the memo uses: `key` and what identifies the state before the command, the namespace and
  the open declarations. -/
  key2   : String := ""
  /-- Whether the memo would store this run (whether or not it is on), and why not (on a "refused" line:
  why the entry did not apply). -/
  store  : Bool := false
  why    : String := ""
  /-- The run ended within 10 % of `maxHeartbeats`: an answer at this point would not be taken. -/
  margin : Bool := false
  deriving ToJson

private def writeLine (l : Line) : IO Unit := do
  let some path := logPath? | return
  let h ← IO.FS.Handle.mk path .append
  -- one write per line: concurrent checks append whole lines
  h.write ((toJson l).compress ++ "\n").toUTF8


/-! ## The memo -/

open Elab Term in
local elab "private_decl% " m:ident n:ident : term => do
  Meta.mkConstWithFreshMVarLevels (mkPrivateNameCore m.getId n.getId)

private def kexts (k : Kernel.Environment) : Array EnvExtensionState :=
  (private_decl% Lean.Environment Lean.Kernel.Environment.extensions) k

/-! `Environment.toKernelEnv`, `Environment.constants` and the `getState` of a `.sync` extension wait until
the kernel has checked every declaration before (`Environment.checked`). After a tactic run the wrapper
reads only this branch's view, which is the one the run changed: the extension states of `base`, the
constants of `asyncConsts`. -/

/-- The extension states of this branch of the environment, without waiting for the kernel. -/
private def branchExts (env : Environment) : Array EnvExtensionState :=
  kexts ((private_decl% Lean.Environment Lean.VisibilityMap.private)
    ((private_decl% Lean.Environment Lean.Environment.base) env))

/-- The constants of the file that this branch knows, newest first, and how many. -/
private def branchConsts (env : Environment) : Nat × List AsyncConstantInfo :=
  let ac := (private_decl% Lean.Environment Lean.Environment.asyncConsts) env
  ((private_decl% Lean.Environment Lean.AsyncConsts.size) ac,
   ((private_decl% Lean.Environment Lean.AsyncConsts.revList) ac).map
     (private_decl% Lean.Environment Lean.AsyncConst.constInfo))

private def modUsesExt : SimplePersistentEnvExtension ExtraModUse (PHashSet ExtraModUse) :=
  private_decl% Lean.ExtraModUses Lean.extraModUses

/-- An auxiliary lemma a run made: made again by `mkAuxLemma` with `kind`. -/
structure Aux where
  name        : Name
  kind        : Name
  levelParams : List Name
  type        : Expr
  value       : Expr

/-- One step of what a run elaborates before its search, done again on an answer (`regen`). -/
inductive Step where
  /-- `mkSimpContext` on the tactic: its configuration and arguments (`simp`, `simp_all`, `dsimp`). -/
  | simp (eraseLocal : Bool) (kind : SimpKind) (ignoreStar : Bool)
  /-- `elabSimpArgs` on the bracketed argument list at this path (any tactic with simp arguments). -/
  | simpArgs (path : Array Nat)
  /-- `Tactic.elabTerm` on the term at this path, with no expected type (hint lists, `using` terms). -/
  | term (path : Array Nat)
  /-- The same, the elaborator's state put back afterwards but the info trees kept, in their own
  metavariable context (`withoutModifyingElabMetaStateWithInfo`, as `grind` elaborates its terms). -/
  | termSaved (path : Array Nat)
  deriving Inhabited

/-- Syntax kept with an entry: positions relative to the start of the tactic's syntax, substrings over
the tactic's text (`Entry.callText`). -/
abbrev RelStx := Syntax

/-- A declaration of a local context kept with an entry, after the goal's hypotheses: its expressions
over them as in `Entry.proof`. -/
abbrev RelDecl := LocalDecl

/-- An info node kept with an entry (`Entry.trees`). Every local context is the goal's hypotheses then
`extras`; expressions are over the hypotheses as in `Entry.proof`. -/
inductive SInfo where
  | term (elaborator : Name) (stx : RelStx) (extras : Array RelDecl) (expectedType? : Option Expr) (expr : Expr)
      (isBinder isDisplayable : Bool)
  | partialTerm (elaborator : Name) (stx : RelStx) (extras : Array RelDecl) (expectedType? : Option Expr)
  | macro (stx output : RelStx) (extras : Array RelDecl)
  | field (projName fieldName : Name) (stx : RelStx) (extras : Array RelDecl) (val : Expr)
  | choice (elaborator : Name) (stx : RelStx)
  /-- `CompletionInfo.id`, `.dotId`, `.fieldId` (elaborating an identifier records them in any mode). -/
  | complId (stx : RelStx) (id : Name) (danglingDot : Bool) (extras : Array RelDecl) (expectedType? : Option Expr)
  | complDotId (stx : RelStx) (id : Name) (extras : Array RelDecl) (expectedType? : Option Expr)
  | complFieldId (stx : RelStx) (id : Option Name) (extras : Array RelDecl) (structName : Name)
  deriving Inhabited

inductive STree where
  | node (i : SInfo) (cs : Array STree)
  deriving Inhabited

structure Entry where
  /-- Over the goal's local context: loose bound variable `i` is hypothesis `nhyps - 1 - i`. -/
  proof  : Expr
  nhyps  : Nat
  aux    : Array Aux
  /-- Constants of the file that the proof or the lemmas name, and `constFp` of each. -/
  consts : Array (Name × UInt64)
  uses   : Array ExtraModUse
  hb     : Nat
  /-- How far the run moved `ngen`, the macro scope, and the metavariable counters. -/
  dNgen  : Nat
  dScope : Nat
  dMVars : Nat
  dLMVars : Nat
  ms     : Float
  /-- Done again before the proof is assigned; `fp` is `treesFp` of the info trees and messages it made. -/
  plan   : Array Step := #[]
  /-- Or, instead of a plan, the info trees the run made, put back as they were (`keepTrees`). -/
  trees  : Array STree := #[]
  /-- The source text of the tactic's syntax in the run, which an answer with `trees` needs to equal. -/
  callText : String := ""
  fp     : UInt64 × UInt64 := (0, 0)
  /-- The `UnusedSimpArgsInfo` mask `simp` left after its search, pushed again after the proof. -/
  mask?  : Option (Array Bool) := none
  /-- For the `simp` family: whether `linter.unusedSimpArgs` was on (it decides whether the mask is left). -/
  lintSimp? : Option Bool := none
  /-- An estimate of what the entry holds: its expressions' distinct nodes, and the rest. -/
  bytes  : Nat := 0
  /-- The number of the last check that stored or used it: the least recently used go first. -/
  used   : IO.Ref Nat

initialize tableRef : IO.Ref (Std.HashMap (UInt64 × UInt64) Entry) ← IO.mkRef {}

/-- `synHash` of the syntax of every entry's run: only runs of such syntax are looked up. -/
initialize kindsRef : IO.Ref (Std.HashSet UInt64) ← IO.mkRef {}

/-- The sum of `Entry.bytes` over the table, and the entries evicted so far. -/
initialize bytesRef : IO.Ref (Nat × Nat) ← IO.mkRef (0, 0)

private unsafe def exprNodesImpl (es : Array Expr) : Nat := Id.run do
  let mut seen : Std.HashSet USize := {}
  let mut stack := es
  let mut n := 0
  while !stack.isEmpty do
    let e := stack.back!
    stack := stack.pop
    let p := ptrAddrUnsafe e
    if seen.contains p then continue
    seen := seen.insert p
    n := n + 1
    match e with
    | .app f a => stack := (stack.push f).push a
    | .lam _ t b _ | .forallE _ t b _ => stack := (stack.push t).push b
    | .letE _ t v b _ => stack := ((stack.push t).push v).push b
    | .mdata _ b | .proj _ _ b => stack := stack.push b
    | _ => pure ()
  return n

/-- The distinct nodes of `es`, shared ones once. -/
@[implemented_by exprNodesImpl] private opaque exprNodes (es : Array Expr) : Nat

/-- Bytes of one expression node (an application: header, two pointers, data) with the allocator's
rounding. -/
private def nodeBytes : Nat := 40

/-! ## On disk

With a store directory (`openStore`, the engine's), new entries are also written to
`DIR/tactics/seg-N.lftm`, one compacted region per batch (`flush`, at the end of a check, on a thread
of its own: one writer at a time, and only the server process writes there). A file is written under
`NAME.tmpN` and renamed. When the store is opened every segment of this toolchain and format is mapped
and its entries go into the table, read in place from the mapped file, not copied to the heap. The
keys already hold the header identity (module files and static root generations) and the state before
the command; the segment holds the format and Lean's commit. Over `LEANFAST_TACTIC_MEMO_DISK_MB`
(default 1024) the oldest segments are deleted; more than `maxSegments` are merged into one. -/

/-- `Entry` as written: without the use counter. -/
structure Stored where
  key    : UInt64 × UInt64
  syn    : UInt64
  proof  : Expr
  nhyps  : Nat
  aux    : Array Aux
  consts : Array (Name × UInt64)
  uses   : Array ExtraModUse
  hb     : Nat
  dNgen  : Nat
  dScope : Nat
  dMVars : Nat
  dLMVars : Nat
  ms     : Float
  plan   : Array Step
  trees  : Array STree
  callText : String
  fp     : UInt64 × UInt64
  mask?  : Option (Array Bool)
  lintSimp? : Option Bool
  bytes  : Nat

structure Segment where
  format    : Nat
  toolchain : String
  entries   : Array Stored

/-- Changes whenever `Stored`, `Entry`, `Step` or `Aux` changes shape: a file of another format is
deleted, never read. -/
private def segmentFormat : Nat := 2

initialize storeDirRef : IO.Ref (Option System.FilePath) ← IO.mkRef none

/-- Entries stored since the last segment was written, and whether a writer runs. -/
initialize pendingRef : IO.Ref (Array Stored × Bool) ← IO.mkRef (#[], false)

/-- Segments mapped, and their bytes on disk. -/
initialize mappedRef : IO.Ref (Nat × Nat) ← IO.mkRef (0, 0)

initialize diskBudget : Nat ←
  return ((← IO.getEnv "LEANFAST_TACTIC_MEMO_DISK_MB").bind (·.toNat?)).getD 1024 * 1024 * 1024

private def maxSegments : Nat := 64

private def Entry.toStored (e : Entry) (key : UInt64 × UInt64) (syn : UInt64) : Stored :=
  { key, syn, proof := e.proof, nhyps := e.nhyps, aux := e.aux, consts := e.consts, uses := e.uses
    hb := e.hb, dNgen := e.dNgen, dScope := e.dScope, dMVars := e.dMVars, dLMVars := e.dLMVars, ms := e.ms
    plan := e.plan, trees := e.trees, callText := e.callText, fp := e.fp, mask? := e.mask?
    lintSimp? := e.lintSimp?, bytes := e.bytes }

/-- The entry of a mapped `Stored`: it counts no heap bytes (its objects live in the mapped file). -/
private def Stored.toEntry (x : Stored) : BaseIO Entry := do
  return { proof := x.proof, nhyps := x.nhyps, aux := x.aux, consts := x.consts, uses := x.uses, hb := x.hb
           dNgen := x.dNgen, dScope := x.dScope, dMVars := x.dMVars, dLMVars := x.dLMVars, ms := x.ms
           plan := x.plan, trees := x.trees, callText := x.callText, fp := x.fp, mask? := x.mask?
           lintSimp? := x.lintSimp?, bytes := 0
           used := ← IO.mkRef 0 }

private def segmentsDir (dir : System.FilePath) : System.FilePath := dir / "tactics"

initialize segCounter : IO.Ref Nat ← IO.mkRef 0

/-- A name no other segment has. Not from `IO.rand`: the engine takes a command that moved the process's
random generator for one that drew random numbers, and does not keep its result. -/
private def freshName : IO String := do
  return s!"{← IO.monoNanosNow}{← IO.Process.getPID}{← segCounter.modifyGet fun n => (n, n + 1)}"

/-- Writes `entries` as one segment; returns its bytes. -/
private unsafe def writeSegment (dir : System.FilePath) (entries : Array Stored) : IO Nat := do
  let d := segmentsDir dir
  IO.FS.createDirAll d
  let n ← freshName
  let path := d / s!"seg-{n}.lftm"
  let tmp := d / s!"seg-{n}.lftm.tmp{n}"
  let seg : Segment := { format := segmentFormat, toolchain := Lean.githash, entries }
  -- the name decides the address the file asks to be mapped at: one per file
  discard <| CompactedRegion.save tmp (Name.mkSimple s!"_lftm_{n}") seg #[] none
  IO.FS.rename tmp path
  return (← path.metadata).byteSize.toNat

/-- Entries stored since the table was last brought up to date (`publish`). A store only appends here:
the table itself is shared with the commands that read it (`Tag.table`), and an insert into it copies it. -/
initialize newRef : IO.Ref (Array ((UInt64 × UInt64) × UInt64 × Entry)) ← IO.mkRef #[]

/-- Stores `e` under `key`, for the commands that start after the next `publish`. -/
private def store (key : UInt64 × UInt64) (syn : UInt64) (e : Entry) : IO Unit := do
  newRef.modify (·.push (key, syn, e))
  if (← storeDirRef.get).isSome then pendingRef.modify fun (p, w) => (p.push (e.toStored key syn), w)

/-- Moves the new entries into the table, one copy of it for all of them. Over the budget, the least
recently used entries go until the table holds three quarters of it. -/
def publish : BaseIO Unit := do
  let xs ← newRef.modifyGet fun a => (a, #[])
  if xs.isEmpty then return
  let mut delta : Int := 0
  for (key, _, e) in xs do
    let old := (← tableRef.get)[key]?
    delta := delta + e.bytes - ((old.map (·.bytes)).getD 0 : Nat)
    tableRef.modify (·.insert key e)
  kindsRef.modify fun ks => xs.foldl (fun ks (_, k, _) => ks.insert k) ks
  bytesRef.modify fun (b, n) => ((b + delta).toNat, n)
  if (← bytesRef.get).1 ≤ memoBudget then return
  let table ← tableRef.get
  let mut byUse := #[]
  for (k, x) in table do byUse := byUse.push (← x.used.get, k, x.bytes)
  byUse := byUse.qsort (·.1 < ·.1)
  let mut bytes := (← bytesRef.get).1
  let mut gone := #[]
  for (_, k, b) in byUse do
    if bytes ≤ memoBudget * 3 / 4 then break
    gone := gone.push k
    bytes := bytes - b
  tableRef.modify fun t => gone.foldl (·.erase ·) t
  bytesRef.modify fun (_, n) => (bytes, n + gone.size)

/-- Writes the pending entries, when there are and no writer runs; returns at once. -/
def flush : BaseIO Unit := do
  publish
  let some dir ← storeDirRef.get | return
  let start ← pendingRef.modifyGet fun (p, w) => if w || p.isEmpty then (false, (p, w)) else (true, (p, true))
  unless start do return
  discard <| IO.asTask (prio := .dedicated) do
    let batch ← pendingRef.modifyGet fun (p, w) => (p, (#[], w))
    try
      let b ← unsafe writeSegment dir batch
      mappedRef.modify fun (n, bytes) => (n + 1, bytes + b)
    finally
      pendingRef.modify fun (p, _) => (p, false)

/-- Opens the memo's files under `dir` (the engine's store): maps every segment of this format and
toolchain, deletes the others and the oldest over the budget, merges when there are many. Only the
process that writes the store calls this. -/
unsafe def openStore (dir : System.FilePath) : IO Unit := do
  if !memoOn then return
  storeDirRef.set (some dir)
  let d := segmentsDir dir
  unless ← d.isDir do return
  let mut segs := #[]
  for f in ← d.readDir do
    if f.fileName.endsWith ".lftm" then
      let md ← f.path.metadata
      segs := segs.push (f.path, md.modified.sec, md.byteSize.toNat)
  -- newest first; what is over the budget goes
  segs := segs.qsort (·.2.1 > ·.2.1)
  let mut kept := #[]
  let mut total := 0
  for (path, _, bytes) in segs do
    if total + bytes > diskBudget then
      discard <| IO.FS.removeFile path |>.toBaseIO
    else
      kept := kept.push path
      total := total + bytes
  let mut loaded := #[]
  for path in kept do
    match ← (CompactedRegion.read (α := Segment) path #[]).toBaseIO with
    | .ok (seg, _) =>
      if seg.format == segmentFormat && seg.toolchain == Lean.githash then
        loaded := loaded.push (path, seg)
      else
        discard <| IO.FS.removeFile path |>.toBaseIO
    | .error _ => discard <| IO.FS.removeFile path |>.toBaseIO
  -- older first, so that a newer entry under the same key wins
  for (_, seg) in loaded.reverse do
    for x in seg.entries do
      let e ← x.toEntry
      tableRef.modify (·.insert x.key e)
      kindsRef.modify (·.insert x.syn)
  mappedRef.set (loaded.size, total)
  if loaded.size > maxSegments then
    -- one segment of everything mapped; the old files stay mapped until the process ends
    let mut all : Std.HashMap (UInt64 × UInt64) Stored := {}
    for (_, seg) in loaded.reverse do
      for x in seg.entries do all := all.insert x.key x
    let b ← writeSegment dir (all.fold (fun a _ x => a.push x) #[])
    for (path, _) in loaded do discard <| IO.FS.removeFile path |>.toBaseIO
    mappedRef.set (loaded.size, b)

/-- The profile counters (`LEANFAST_TACTIC_MEMO_PROF`), process-wide so far; `null` without it. -/
def profJson : BaseIO Json := do
  if !profOn then return .null
  return Json.mkObj ((profNames.zip (← profRef.get)).toList.map fun (n, v) => (n, Lean.toJson v))

/-- Entries in the table, and their `Entry.bytes`. -/
def entryCount : BaseIO Nat := return (← tableRef.get).size
def entryBytes : BaseIO Nat := return (← bytesRef.get).1

/-- For the engine's status: entries, bytes (`Entry.bytes`), the budget, entries evicted. -/
def status : BaseIO Json := do
  let (bytes, evicted) ← bytesRef.get
  let (segments, diskBytes) ← mappedRef.get
  return Json.mkObj [("entries", (← tableRef.get).size), ("bytes", bytes), ("budget_bytes", memoBudget),
    ("evicted", evicted), ("segments", segments), ("disk_bytes", diskBytes),
    ("pending", (← pendingRef.get).1.size),
    ("prof", Json.mkObj ((profNames.zip (← profRef.get)).toList.map fun (n, v) => (n, toJson v))),
    ("profKinds", Json.mkObj ((← profKinds.get).toList.map fun (k, (n, ns)) => (toString k, toJson [n, ns / 1000000])))]


/-- What the memo did in one pass of a check (`Tag.counts?`), for the check's statistics. -/
structure Counts where
  /-- Runs answered, and the time the stored runs took. -/
  hits     : Nat := 0
  savedMs  : Float := 0
  /-- Runs of a kind with entries looked up: with no entry under the key, with one that did not apply. -/
  misses   : Nat := 0
  refused  : Nat := 0
  /-- Closing runs stored, not stored by reason, not looked at (they ran tactics of their own). -/
  stores   : Nat := 0
  notStored : Std.HashMap String Nat := {}
  skipped  : Nat := 0
  /-- The ten longest runs of the pass that ran no tactics of their own, longest first: ms (for an answer,
  the stored run's), the tactic's text, and what the memo did. -/
  top      : Array (Float × String × String) := #[]

def Counts.toJson (c : Counts) : Json :=
  Json.mkObj [("hits", c.hits), ("savedMs", c.savedMs.toUInt64.toNat), ("misses", c.misses),
    ("refused", c.refused), ("stores", c.stores), ("skipped", c.skipped),
    ("notStored", Json.mkObj (c.notStored.toList.map fun (k, v) => (k, Lean.toJson v))),
    ("top", Json.arr (c.top.map fun (ms, text, what) =>
      Json.mkObj [("ms", ms.toUInt64.toNat), ("text", text), ("memo", what)]))]

/-- Enters a run of `ms` into `Counts.top` when it is among the ten longest. -/
def Counts.note (r : IO.Ref Counts) (ms : Float) (stx : Syntax) (what : String) : BaseIO Unit := do
  let c ← r.get
  if c.top.size ≥ 10 && ms ≤ c.top.back!.1 then return
  let text := ((toString stx.prettyPrint).replace "\n" " " |>.take 70).toString
  r.modify fun c => { c with top := ((c.top.push (ms, text, what)).qsort (·.1 > ·.1)).extract 0 10 }

structure Tag where
  /-- The header identity, which the engine sets on the post-header state. -/
  header : String := ""
  /-- The number of the check. -/
  check  : Nat := 0
  /-- The memo is not used (a pass after a kernel error in a command that used it). -/
  off    : Bool := false
  /-- What identifies the state before the command (the engine's signature chain): the file's
  definitions, attributes, instances, notations and options so far, which a tactic may depend on. -/
  «prefix» : String := ""
  /-- `prefix` without the plain theorems and definitions (`Engine.memoNeutralDecl`): with `depsFp`, what a
  key holds of the state before the command, unless the run's syntax is of a tactic that searches the
  environment (`searches`). -/
  loose : String := ""
  /-- `deepFp` of the constants of the file, for this pass of the check (a constant does not change in it). -/
  fps? : Option (IO.Ref (Std.HashMap Name UInt64)) := none
  /-- The constants of the file by their last component, made when first needed in this command. -/
  byLast? : Option (IO.Ref (Option (Std.HashMap String (Array Name)))) := none
  /-- Runs answered from the memo in this pass. -/
  hits?  : Option (IO.Ref Counts) := none
  /-- The memo as it was when the command started (`withCheck`): read here, the shared references are
  read once per command, not once per tactic. -/
  table  : Std.HashMap (UInt64 × UInt64) Entry := {}
  kinds  : Std.HashSet UInt64 := {}
  deriving Inhabited

initialize tagExt : EnvExtension Tag ← registerEnvExtension (pure {})

private def constFp (c : ConstantInfo) : UInt64 :=
  match c with
  | .defnInfo d => mix (mix 61 c.type.hash) d.value.hash
  | .thmInfo _ => mix 67 c.type.hash
  | _ => mix (mix 71 c.type.hash) (hash c.levelParams)

/-- `constFp` of `n` in `env`; for a theorem from its statement, without waiting for its proof. -/
private def constFpOf (env : Environment) (n : Name) : Option UInt64 := do
  let c ← env.findAsync? n
  if c.kind == .thm then return mix 67 c.sig.get.type.hash
  return constFp c.toConstantInfo

/-- `_proof_1_2` → `_proof`. -/
private def auxKind (n : Name) : Option Name := do
  let .str _ s := n | none
  let parts := s.splitOn "_"
  -- "" :: kind :: indices
  let kind := parts.drop 1 |>.takeWhile (·.toNat?.isNone)
  let idx := parts.drop (1 + kind.length)
  guard (!kind.isEmpty && !idx.isEmpty && idx.all (·.toNat?.isSome))
  return Name.mkSimple ("_" ++ "_".intercalate kind)

private def isFileConst (env : Environment) (n : Name) : Bool :=
  (env.getModuleIdxFor? n).isNone

/-! ## Elaboration before the search

A run may elaborate terms of its syntax before it searches (hint lists, simp arguments, `using` terms):
that adds info trees under the tactic, which linters read (`linter.unusedVariables` with
`analyzeTactics`, `linter.constructorNameAsVariable`, the coercion linter), and may log messages
(deprecations). An answer elaborates them again in the current context (`Entry.plan`) before it
assigns the proof. The plan is taken when, done from the state before the run, it makes info trees and
messages with the same `treesFp` as the run made (but `simp`'s mask of used arguments, made after its
search, which is stored and pushed again); on an answer, when it makes them again. -/

private def simpFamily (k : SyntaxNodeKind) : Option Step :=
  if k == ``Lean.Parser.Tactic.simp then some (.simp false .simp false)
  else if k == ``Lean.Parser.Tactic.simpAll then some (.simp true .simpAll true)
  else if k == ``Lean.Parser.Tactic.dsimp then some (.simp false .dsimp false)
  else none

private def stxAt (stx : Syntax) (path : Array Nat) : Syntax :=
  path.foldl (fun s i => s.getArg i) stx

/-- The path in `stx` of a node of `t`'s kind and range. -/
private partial def pathOf (stx t : Syntax) : Option (Array Nat) := do
  let r ← t.getRange?
  let rec go (s : Syntax) (p : Array Nat) : Option (Array Nat) := Id.run do
    if s.getKind == t.getKind && s.getRange? == some r then return some p
    let some rs := s.getRange? | return none
    if r.start < rs.start || rs.stop < r.stop then return none
    for i in [0:s.getNumArgs] do
      if let some q := go (s.getArg i) (p.push i) then return some q
    return none
  go stx #[]

private def simpArgKinds : List SyntaxNodeKind :=
  [``Lean.Parser.Tactic.simpLemma, ``Lean.Parser.Tactic.simpErase, ``Lean.Parser.Tactic.simpStar]

/-- The step that makes the tree whose root syntax is at `p`: the whole argument list for a simp
argument (`[` args `]`: the node two above the argument), else the term. -/
private def stepFor (stx : Syntax) (p : Array Nat) (saved : Bool) : Step := Id.run do
  for k in [0:p.size] do
    if simpArgKinds.contains (stxAt stx (p.extract 0 (k + 1))).getKind && k ≥ 1 then
      return .simpArgs (p.extract 0 (k - 1))
  return if saved then .termSaved p else .term p

private def runStep (stx : Syntax) : Step → TacticM Unit
  | .simp el k ig => withMainContext do discard <| mkSimpContext stx el k ig
  | .simpArgs p => withMainContext do
    let ctx ← Simp.mkContext (simpTheorems := #[← getSimpTheorems]) (congrTheorems := ← getSimpCongrTheorems)
    discard <| elabSimpArgs (stxAt stx p) ctx #[← Simp.getSimprocs] false .simp
  | .term p => withMainContext do discard <| Tactic.elabTerm (stxAt stx p) none
  | .termSaved p => withMainContext do
    let t := stxAt stx p
    Term.withoutModifyingElabMetaStateWithInfo <| withRef t do
      discard <| Term.elabTerm t none
      Term.synthesizeSyntheticMVars (postpone := .no) (ignoreStuckTC := true)

private def stxFp (s : Syntax) : UInt64 :=
  mix (mix (hash s.getKind) (match s.getHeadInfo with | .original .. => 1 | .synthetic .. => 2 | .none => 3))
    (if s.getRange?.isSome then 5 else 7)

/-- A user name without its macro scopes, whose numbers depend on what ran before. -/
private def userFp (n : Name) : UInt64 := mix (hash n.eraseMacroScopes) (hash n.hasMacroScopes)

/-- What a linter can tell apart in an expression's head: constants by name, the goal's hypotheses by
position, other free variables by user name. -/
private partial def headFp (hyps : Std.HashMap FVarId Nat) (lctx : LocalContext) : Expr → UInt64
  | .const n _ => mix 1 (hash n)
  | .fvar id => match hyps[id]? with
    | some i => mix 2 (hash i)
    | none => mix 3 (((lctx.find? id).map fun d => userFp d.userName).getD 0)
  | .mvar _ => 4
  | .sort _ => 5
  | .lit l => mix 6 (hash l)
  | e@(.app ..) => mix (mix 7 (headFp hyps lctx e.getAppFn)) (hash e.getAppNumArgs)
  | .lam .. => 8
  | .forallE .. => 9
  | .mdata _ e => headFp hyps lctx e
  | _ => 10

private def infoFp (hyps : Std.HashMap FVarId Nat) (mctx : MetavarContext) : Info → Except String UInt64
  | .ofTermInfo ti =>
    let e := (instantiateMVarsCore mctx ti.expr).1
    return mix (mix (mix (mix 11 (hash ti.elaborator)) (hash ti.isBinder)) (stxFp ti.stx))
      (mix (headFp hyps ti.lctx e) (hash ti.expectedType?.isSome))
  | .ofPartialTermInfo ti => return mix (mix 13 (hash ti.elaborator)) (stxFp ti.stx)
  | .ofCustomInfo ci => return mix (mix 17 (hash ci.value.typeName)) (stxFp ci.stx)
  | .ofMacroExpansionInfo mi => return mix (mix 19 (stxFp mi.stx)) (stxFp mi.output)
  | .ofFVarAliasInfo a => return mix 23 (userFp a.userName)
  | .ofFieldInfo f => return mix (mix (mix 29 (hash f.projName)) (hash f.fieldName)) (stxFp f.stx)
  | .ofTacticInfo ti => return mix (mix (mix 31 (stxFp ti.stx)) (hash ti.goalsBefore.length)) (hash ti.goalsAfter.length)
  | .ofCompletionInfo c => return mix 37 (stxFp c.stx)
  | .ofChoiceInfo c => return mix 41 (stxFp c.stx)
  | .ofDelabTermInfo _ => return 43
  | i => throw s!"info {i.stx.getKind}"

private partial def treeFp (hyps : Std.HashMap FVarId Nat) (mctx : MetavarContext) : InfoTree → Except String UInt64
  | .context ci t => return mix 47 (← treeFp hyps (match ci with | .commandCtx c => c.mctx | _ => mctx) t)
  | .hole _ => throw "hole"
  | .node i cs => do
    let mut h ← infoFp hyps mctx i
    for c in cs do h := mix h (← treeFp hyps mctx c)
    return mix h (hash cs.size)

/-- `UnusedSimpArgsInfo` leaf for `stx`: its mask. -/
private def maskOf (stx : Syntax) : InfoTree → Option (Array Bool)
  | .node (.ofCustomInfo ci) cs => do
    guard (cs.isEmpty && ci.stx.getKind == stx.getKind && ci.stx.getRange? == stx.getRange?)
    return (← ci.value.get? UnusedSimpArgsInfo).mask
  | _ => none

/-- Pending elaboration work, compared by what it holds (elaboration inserts and removes entries). -/
private def pendingSame (a b : Term.State) : Bool :=
  a.syntheticMVars.toList.map (·.1) == b.syntheticMVars.toList.map (·.1) && a.pendingMVars == b.pendingMVars &&
    a.letRecsToLift.length == b.letRecsToLift.length

/-- The info trees from `n0` on and the messages from `m0` on, as a linter or the output can tell them
apart, over the hypotheses of `g`. -/
private def treesFp (g : MVarId) (n0 m0 : Nat) (upTo? : Option Nat := none) :
    TacticM (Except String (UInt64 × UInt64)) := do
  let mctx ← getMCtx
  let some decl := mctx.findDecl? g | return .error "mvars"
  let hyps := Prod.fst <| decl.lctx.foldl (init := ({}, 0)) fun (m, i) d => (m.insert d.fvarId i, i + 1)
  let trees := (← getInfoState).trees
  let mut h : UInt64 := 53
  for i in [n0:upTo?.getD trees.size] do
    match treeFp hyps mctx trees[i]! with
    | .ok x => h := mix h x
    | .error w => return .error w
  let msgs := (← Core.getMessageLog).unreported
  let mut hm : UInt64 := 59
  for i in [m0:msgs.size] do
    let m := msgs[i]!
    let sev : UInt64 := match m.severity with | .information => 1 | .warning => 2 | .error => 3
    hm := mix (mix hm sev) (hash (← m.data.toString))
  return .ok (h, hm)

private partial def isTacticTree : InfoTree → Bool
  | .context _ t => isTacticTree t
  | .node (.ofTacticInfo _) _ => true
  | _ => false

/-- Whether a tree from `n0` on has a tactic at its root. -/
private def ranTactics (trees : PersistentArray InfoTree) (n0 : Nat) : Bool := Id.run do
  for i in [n0:trees.size] do
    if isTacticTree trees[i]! then return true
  return false

private def rootStx : InfoTree → Syntax
  | .context _ t => rootStx t
  | .node i _ => i.stx
  | .hole _ => .missing

private def simpLint : TacticM Bool := do
  return Linter.getLinterValue Lean.Elab.Tactic.linter.unusedSimpArgs (← Linter.getLinterOptions)

/-! ## Info trees kept with an entry

A run whose terms a plan cannot elaborate again the same way (a tactic that elaborates them in a context of
its own, or makes terms of its own syntax) keeps the info trees it made instead (`Entry.trees`), when they
hold only term, partial term, macro expansion, field and choice nodes whose local contexts begin with the
goal's hypotheses and whose expressions have no metavariables left. An answer puts them back over the
current hypotheses, with the positions moved to where the tactic is now; it is taken only when the
tactic's source text is the run's (`Entry.callText`) and the trees then have the run's `treesFp`. The
hypotheses a hint names are then used for `linter.unusedVariables` as in stock. -/

private def relPos (start stop : Nat) (p : String.Pos.Raw) : Option String.Pos.Raw :=
  if start ≤ p.byteIdx && p.byteIdx ≤ stop then some ⟨p.byteIdx - start⟩ else none

/-- A substring of the file, as one of `text` (the tactic's text, from `start`), cut to the tactic. -/
private def relSub (start stop : Nat) (text : String) (ss : Substring.Raw) : Substring.Raw :=
  let a := max start (min stop ss.startPos.byteIdx)
  let b := max a (min stop ss.stopPos.byteIdx)
  { str := text, startPos := ⟨a - start⟩, stopPos := ⟨b - start⟩ }

private def relInfo (start stop : Nat) (text : String) : SourceInfo → Option SourceInfo
  | .original l p t e => do
    return .original (relSub start stop text l) (← relPos start stop p) (relSub start stop text t) (← relPos start stop e)
  | .synthetic p e c => do return .synthetic (← relPos start stop p) (← relPos start stop e) c
  | .none => some .none

/-- `s` relative to the tactic's syntax at `start`..`stop`; `none` when a position lies outside it. -/
private partial def relStx (start stop : Nat) (text : String) : Syntax → Option Syntax
  | .missing => some .missing
  | .node i k args => do
    return .node (← relInfo start stop text i) k (← args.mapM (relStx start stop text))
  | .atom i v => do return .atom (← relInfo start stop text i) v
  | .ident i raw v pre => do return .ident (← relInfo start stop text i) (relSub start stop text raw) v pre

private def absSub (base : Nat) (src : String) (ss : Substring.Raw) : Substring.Raw :=
  { str := src, startPos := ⟨ss.startPos.byteIdx + base⟩, stopPos := ⟨ss.stopPos.byteIdx + base⟩ }

private def absInfo (base : Nat) (src : String) : SourceInfo → SourceInfo
  | .original l p t e => .original (absSub base src l) ⟨p.byteIdx + base⟩ (absSub base src t) ⟨e.byteIdx + base⟩
  | .synthetic p e c => .synthetic ⟨p.byteIdx + base⟩ ⟨e.byteIdx + base⟩ c
  | .none => .none

/-- `relStx` undone, for the tactic's syntax now at `base` in `src`. -/
private partial def absStx (base : Nat) (src : String) : Syntax → Syntax
  | .missing => .missing
  | .node i k args => .node (absInfo base src i) k (args.map (absStx base src))
  | .atom i v => .atom (absInfo base src i) v
  | .ident i raw v pre => .ident (absInfo base src i) (absSub base src raw) v pre

/-- `e` with the metavariables of `mctx` instantiated (none may be left) and over the goal's hypotheses. -/
private def relExpr (mctx : MetavarContext) (fvars : Array Expr) (e : Expr) : Option Expr :=
  let e := (instantiateMVarsCore mctx e).1
  if e.hasMVar then none else some (e.abstract fvars)

/-- The declarations of `lctx` after the goal's hypotheses (`lctx` must begin with them). -/
private def extrasOf (mctx : MetavarContext) (goal : LocalContext) (fvars : Array Expr) (lctx : LocalContext) :
    Option (Array LocalDecl) := do
  if unsafe ptrAddrUnsafe lctx == ptrAddrUnsafe goal then return #[]
  let ds := lctx.decls.toArray.filterMap id
  guard (ds.size ≥ fvars.size)
  for i in [0:fvars.size] do
    guard (ds[i]!.fvarId == fvars[i]!.fvarId!)
  let mut out := #[]
  for d in ds.extract fvars.size ds.size do
    let t ← relExpr mctx fvars d.type
    match d with
    | .cdecl i id n _ bi k => out := out.push (.cdecl i id n t bi k)
    | .ldecl i id n _ v nd k => out := out.push (.ldecl i id n t (← relExpr mctx fvars v) nd k)
  return out

private def absLctx (goal : LocalContext) (fvars : Array Expr) (extras : Array LocalDecl) : LocalContext :=
  extras.foldl (init := goal) fun lctx d => match d with
    | .cdecl _ id n t bi k => lctx.mkLocalDecl id n (t.instantiateRev fvars) bi k
    | .ldecl _ id n t v nd k => lctx.mkLetDecl id n (t.instantiateRev fvars) (v.instantiateRev fvars) nd k

private partial def keepTree (mctx : MetavarContext) (goal : LocalContext) (fvars : Array Expr)
    (start stop : Nat) (text : String) : InfoTree → Except String STree
  | .node i cs => do
    let rs (x : Syntax) : Except String Syntax := (relStx start stop text x).elim (.error "position") .ok
    let re (e : Expr) : Except String Expr := (relExpr mctx fvars e).elim (.error "mvars") .ok
    let ex (l : LocalContext) : Except String (Array LocalDecl) := (extrasOf mctx goal fvars l).elim (.error "lctx") .ok
    let si ← match i with
      | .ofTermInfo ti =>
        pure (.term ti.elaborator (← rs ti.stx) (← ex ti.lctx) (← ti.expectedType?.mapM re) (← re ti.expr)
          ti.isBinder ti.isDisplayableTerm)
      | .ofPartialTermInfo ti =>
        pure (.partialTerm ti.elaborator (← rs ti.stx) (← ex ti.lctx) (← ti.expectedType?.mapM re))
      | .ofMacroExpansionInfo mi => pure (.macro (← rs mi.stx) (← rs mi.output) (← ex mi.lctx))
      | .ofFieldInfo fi => pure (.field fi.projName fi.fieldName (← rs fi.stx) (← ex fi.lctx) (← re fi.val))
      | .ofChoiceInfo ci => pure (.choice ci.elaborator (← rs ci.stx))
      | .ofCompletionInfo (.id stx id dd lctx et) =>
        pure (.complId (← rs stx) id dd (← ex lctx) (← et.mapM re))
      | .ofCompletionInfo (.dotId stx id lctx et) => pure (.complDotId (← rs stx) id (← ex lctx) (← et.mapM re))
      | .ofCompletionInfo (.fieldId stx id lctx sn) => pure (.complFieldId (← rs stx) id (← ex lctx) sn)
      | i => throw s!"info {i.stx.getKind}"
    return .node si (← cs.toArray.mapM (keepTree mctx goal fvars start stop text))
  | .context .. => throw "context"
  | .hole .. => throw "hole"

private partial def putTree (goal : LocalContext) (fvars : Array Expr) (base : Nat) (src : String) :
    STree → InfoTree
  | .node i cs =>
    let st := absStx base src
    let ie (e : Expr) := e.instantiateRev fvars
    let lc := absLctx goal fvars
    let info : Info := match i with
      | .term el stx ex et e b d => .ofTermInfo
        { elaborator := el, stx := st stx, lctx := lc ex, expectedType? := et.map ie, expr := ie e, isBinder := b
          isDisplayableTerm := d }
      | .partialTerm el stx ex et => .ofPartialTermInfo
        { elaborator := el, stx := st stx, lctx := lc ex, expectedType? := et.map ie }
      | .macro stx out ex => .ofMacroExpansionInfo { lctx := lc ex, stx := st stx, output := st out }
      | .field pn fn stx ex v => .ofFieldInfo { projName := pn, fieldName := fn, lctx := lc ex, val := ie v, stx := st stx }
      | .choice el stx => .ofChoiceInfo { elaborator := el, stx := st stx }
      | .complId stx id dd ex et => .ofCompletionInfo (.id (st stx) id dd (lc ex) (et.map ie))
      | .complDotId stx id ex et => .ofCompletionInfo (.dotId (st stx) id (lc ex) (et.map ie))
      | .complFieldId stx id ex sn => .ofCompletionInfo (.fieldId (st stx) id (lc ex) sn)
    .node info (cs.foldl (fun a c => a.push (putTree goal fvars base src c)) {})

/-- The source text of `stx`, and where it starts. -/
private def callSource (stx : Syntax) : TacticM (Option (String × Nat × Nat)) := do
  let some r := stx.getRange? | return none
  let src := (← getFileMap).source
  return some ((Substring.Raw.mk src r.start r.stop).toString, r.start.byteIdx, r.stop.byteIdx)

/-- `Entry.trees`, `Entry.callText`, `Entry.fp` and `Entry.mask?` for a run of `stx` on `g` that made info
trees and no messages, when its trees can be kept (see above). -/
private def keepTreesOf (stx : Syntax) (g : MVarId) (core0 : Core.State) :
    TacticM (Option (Array STree × String × (UInt64 × UInt64) × Option (Array Bool))) := do
  let core1 ← getThe Core.State
  let n0 := core0.infoState.trees.size
  let trees1 := core1.infoState.trees
  let mask? := if trees1.size > n0 then maskOf stx trees1[trees1.size - 1]! else none
  let nReal := if mask?.isSome then trees1.size - 1 else trees1.size
  let .ok real ← treesFp g n0 core0.messages.unreported.size nReal | return none
  let some (text, start, stop) ← callSource stx | return none
  let mctx ← getMCtx
  let some decl := mctx.findDecl? g | return none
  let fvars := decl.lctx.getFVars
  let mut out := #[]
  for i in [n0:nReal] do
    match keepTree mctx decl.lctx fvars start stop text trees1[i]! with
    | .ok t => out := out.push t
    | .error _ => return none
  return some (out, text, real, mask?)

/-- Puts back the trees of `e` for its run of `stx` on `g`: "" when they are the run's, else why not. -/
private def putTrees (e : Entry) (stx : Syntax) (g : MVarId) (n0 m0 : Nat) : TacticM String := do
  let some (text, start, _) ← callSource stx | return "info trees"
  if text != e.callText then return "text"
  let some decl := (← getMCtx).findDecl? g | return "mvars"
  let fvars := decl.lctx.getFVars
  if fvars.size != e.nhyps then return "fvars"
  let src := (← getFileMap).source
  for t in e.trees do pushInfoTree (putTree decl.lctx fvars start src t)
  let .ok h ← treesFp g n0 m0 | return "info trees"
  if h != e.fp then return "info trees"
  return ""

/-- `Entry.plan`, `Entry.fp` and `Entry.mask?` for a run of `stx` on `g` that made info trees or logged
messages, found by elaborating again from the state before the run (`core0`, `meta0`, `term0`, goals
`gs`); the state after the run is put back. -/
private def planOf (stx : Syntax) (g : MVarId) (gs : List MVarId) (core0 : Core.State) (meta0 : Meta.State)
    (term0 : Term.State) : TacticM (Except String (Array Step × (UInt64 × UInt64) × Option (Array Bool))) := do
  let core1 ← getThe Core.State
  let n0 := core0.infoState.trees.size
  let m0 := core0.messages.unreported.size
  let trees1 := core1.infoState.trees
  let mask? := if trees1.size > n0 then maskOf stx trees1[trees1.size - 1]! else none
  let nReal := if mask?.isSome then trees1.size - 1 else trees1.size
  let .ok real ← treesFp g n0 m0 nReal | return .error "info trees"
  let meta1 ← getThe Meta.State
  let term1 ← getThe Term.State
  let tac1 ← get
  set core0; set meta0; set term0; set { tac1 with goals := gs }
  let r ← tryCatchRuntimeEx (withTheReader Core.Context ({ · with maxHeartbeats := 0 }) do
      let mut plan := #[]
      if let some b := simpFamily stx.getKind then
        runStep stx b
        plan := plan.push b
      repeat
        let n := (← getInfoState).trees.size
        if n ≥ nReal then break
        let some p := pathOf stx (rootStx trees1[n]!) | return Except.error "info trees"
        let st := stepFor stx p (trees1[n]! matches .context ..)
        runStep stx st
        plan := plan.push st
        if (← getInfoState).trees.size == n then return .error "info trees"
      if (← getInfoState).trees.size != nReal then return .error "info trees"
      unless pendingSame term0 (← getThe Term.State) && (← getThe Meta.State).postponed.size == meta0.postponed.size do
        return .error "pending state"
      let .ok h ← treesFp g n0 m0 | return .error "info trees"
      if h.1 != real.1 then return .error "info trees"
      if h.2 != real.2 then return .error "messages"
      return .ok (plan, h, mask?))
    (fun _ => pure (.error "info trees"))
  set core1; set meta1; set term1; set tac1
  return r


/-- The entry for a closing run of `g`, or why not when it did more than can be done again (see the
module doc). `s0`: the states before it. -/
private def entryOf (stx : Syntax) (gs : List MVarId) (env0 : Environment) (term0 : Term.State)
    (meta0 : Meta.State) (core0 : Core.State) (g : MVarId) (hb : Nat) (ms : Float) :
    TacticM (Except String Entry) := do
  let core1 ← getThe Core.State
  let meta1 ← getThe Meta.State
  let term1 ← getThe Term.State
  if meta1.postponed.size != meta0.postponed.size then return .error "pending state"
  unless (unsafe ptrAddrUnsafe term1.syntheticMVars == ptrAddrUnsafe term0.syntheticMVars &&
    ptrAddrUnsafe term1.pendingMVars == ptrAddrUnsafe term0.pendingMVars &&
    ptrAddrUnsafe term1.letRecsToLift == ptrAddrUnsafe term0.letRecsToLift) || pendingSame term0 term1 do
    return .error "pending state"
  if core1.ngen.namePrefix != core0.ngen.namePrefix || core1.ngen.idx < core0.ngen.idx then return .error "name generator"
  let env1 := core1.env
  -- the extensions that may change: the module uses, and `mkAuxLemma`'s cache
  let x0 := branchExts env0
  let x1 := branchExts env1
  if x0.size != x1.size then return .error "env extension"
  for i in [0:x0.size] do
    unless unsafe ptrAddrUnsafe x0[i]! == ptrAddrUnsafe x1[i]! do
      unless i == modUsesExt.toEnvExtension.idx || i == auxLemmasExt.idx do return .error "env extension"
  let mctx := meta1.mctx
  let some decl := mctx.findDecl? g | return .error "mvars"
  let proof := (instantiateMVarsCore mctx (mkMVar g)).1
  if proof.hasMVar then return .error "mvars"
  -- the constants the run added: each a lemma the proof needs, made by `mkAuxLemma`
  let (n0, _) := branchConsts env0
  let (n1, cs1) := branchConsts env1
  if n1 < n0 then return .error "constants"
  let mut added := []
  for c in cs1.take (n1 - n0) do
    let some ci := env1.find? c.name | return .error "constants"
    added := (c.name, ci) :: added
  -- one at most: the order several were made in is not kept here
  if added.length > 1 then return .error "constants"
  let mut aux := #[]
  for (n, c) in added do
    let some kind := auxKind n | return .error "constants"
    match c with
    | .thmInfo t => aux := aux.push { name := n, kind, levelParams := t.levelParams, type := t.type, value := t.value }
    | _ => return .error "constants"
  let fvars := decl.lctx.foldl (init := #[]) fun a d => a.push d.toExpr
  let abs := proof.abstract fvars
  if abs.hasFVar then return .error "fvars"
  let mut names : Std.HashSet Name := {}
  for c in abs.getUsedConstants ++ aux.flatMap (fun a => a.type.getUsedConstants ++ a.value.getUsedConstants) do
    names := names.insert c
  let auxNames := aux.map (·.name)
  let mut consts := #[]
  for c in names.toArray do
    if auxNames.contains c || !isFileConst env1 c then continue
    let some fp := constFpOf env0 c | return .error "constants"
    consts := consts.push (c, fp)
  let s0 := modUsesExt.getState (asyncMode := .local) env0
  let uses := (modUsesExt.getState (asyncMode := .local) env1).toList.filter (!s0.contains ·) |>.toArray
  let mut plan := #[]
  let mut fp := (0, 0)
  let mut mask? := none
  let mut trees := #[]
  let mut callText := ""
  if core1.infoState.trees.size != core0.infoState.trees.size ||
      core1.messages.unreported.size != core0.messages.unreported.size then
    let tp ← IO.monoNanosNow
    let kept ← if core1.messages.unreported.size == core0.messages.unreported.size then
        keepTreesOf stx g core0 else pure none
    let r ← match kept with
      | some (ts, text, h, m?) =>
        trees := ts
        callText := text
        pure (.ok (#[], h, m?))
      | none => planOf stx g gs core0 meta0 term0
    prof 9 ((← IO.monoNanosNow) - tp)
    match r with
    | .ok r => plan := r.1; fp := r.2.1; mask? := r.2.2
    | .error w => return .error w
  let lintSimp? ← if (simpFamily stx.getKind).isSome then some <$> simpLint else pure none
  let nodes := exprNodes (#[abs] ++ aux.flatMap fun a => #[a.type, a.value])
  let bytes := nodeBytes * nodes + 256 + 64 * (consts.size + uses.size + aux.size) + 32 * plan.size
  return .ok {
    proof := abs, nhyps := fvars.size, aux, consts, uses, hb, ms, plan, trees, callText, fp, mask?, lintSimp?, bytes
    used := ← IO.mkRef (tagExt.getState env1).check
    dNgen := core1.ngen.idx - core0.ngen.idx, dScope := core1.nextMacroScope - core0.nextMacroScope
    dMVars := mctx.mvarCounter - meta0.mctx.mvarCounter, dLMVars := mctx.lmvarCounter - meta0.mctx.lmvarCounter }

/-- Answers the run of `g` from `e`, the goals after it being `rest`: "" when done, else why it does not
apply here. -/
private def answer (e : Entry) (g : MVarId) (rest : List MVarId) (h0 : Nat) (base : Nat × Nat × Nat × Nat) :
    TacticM String := do
  let env ← getEnv
  for (c, fp) in e.consts do
    if constFpOf env c != some fp then return "constants"
  let ctx ← readThe Core.Context
  if ctx.maxHeartbeats != 0 && (h0 - ctx.initHeartbeats + e.hb) * 10 > ctx.maxHeartbeats * 9 then return "heartbeats"
  let some decl := (← getMCtx).findDecl? g | return "mvars"
  let fvars := decl.lctx.foldl (init := #[]) fun a d => a.push d.toExpr
  if fvars.size != e.nhyps then return "fvars"
  let mut subst : Std.HashMap Name Name := {}
  let rn (subst : Std.HashMap Name Name) (x : Expr) : Expr :=
    if subst.isEmpty then x else x.replace fun
      | .const n us => (subst[n]?).map (mkConst · us)
      | _ => none
  for a in e.aux do
    let n ← g.withContext <| mkAuxLemma (kind? := some a.kind) a.levelParams (rn subst a.type) (rn subst a.value)
    if n != a.name then subst := subst.insert a.name n
  g.assign (rn subst (e.proof.instantiateRev fvars))
  setGoals rest
  for u in e.uses do modifyEnv (modUsesExt.addEntry · u)
  let (n0, s0, m0, l0) := base
  let core ← getThe Core.State
  let mctx ← getMCtx
  if core.ngen.idx > n0 + e.dNgen || core.nextMacroScope > s0 + e.dScope || mctx.mvarCounter > m0 + e.dMVars ||
      mctx.lmvarCounter > l0 + e.dLMVars then return "counters"
  modifyThe Core.State fun s => { s with
    ngen := { s.ngen with idx := n0 + e.dNgen }, nextMacroScope := s0 + e.dScope }
  modifyMCtx fun m => { m with mvarCounter := m0 + e.dMVars, lmvarCounter := l0 + e.dLMVars }
  return ""

/-! ## What a key holds of the file

A plain theorem or definition of the file (`Engine.memoNeutralDecl`) is not in the key's chain
(`Tag.loose`): a tactic finds such a constant only through a name, in its syntax or in the goal. The key
holds instead `deepFp` of every constant of the file that the goal names, and of every one whose last name
component is a name component of the syntax (which covers what a name resolves to under the namespace and
the open declarations, dot notation on a hypothesis, and a new constant that shadows another). Tactics
that search the environment by themselves (`searches`) keep the whole chain. -/

/-- Atoms of tactics that search the environment or name what they found, or add declarations. -/
private def searchAtoms : List String := ["says", "hint", "native_decide", "native", "library_search"]

/-- Whether the syntax holds a tactic of the search family (`exact?`, `apply?`, `rw?`, `simp?`, …). -/
private partial def searches : Syntax → Bool
  | .node _ _ args => args.any searches
  | .atom _ v => v.endsWith "?" || searchAtoms.contains v
  | _ => false

/-- The name components of the identifiers of the syntax. -/
private partial def synNames (stx : Syntax) (acc : Array String := #[]) : Array String :=
  match stx with
  | .node _ _ args => args.foldl (fun acc a => synNames a acc) acc
  | .ident _ _ n _ => n.eraseMacroScopes.components.foldl (fun acc c => match c with
      | .str _ s => acc.push s
      | _ => acc) acc
  | .atom _ v => if v.length > 1 && v.front.isAlpha then acc.push v else acc
  | _ => acc

/-- The constant, with its type, its value unless it is a theorem, and for an inductive type its
constructors, and so on through the constants of the file these name. -/
private partial def deepFp (env : Environment) (fps : IO.Ref (Std.HashMap Name UInt64)) (n : Name)
    (stack : List Name := []) : BaseIO UInt64 := do
  if let some h := (← fps.get)[n]? then return h
  let some c := env.findAsync? n | return mix 97 (hash n)
  let (base, es, more) : UInt64 × Array Expr × List Name :=
    if c.kind == .thm then
      let t := c.sig.get.type
      (mix 67 t.hash, #[t], [])
    else
      let ci := c.toConstantInfo
      let more := match ci with
        | .inductInfo v => v.ctors
        | _ => []
      (constFp ci, #[ci.type] ++ ci.value?.toArray, more)
  let mut names : Std.HashSet Name := {}
  for e in es do
    for m in e.getUsedConstants do names := names.insert m
  for m in more do names := names.insert m
  let mut h := base
  for m in names do
    if m == n || !isFileConst env m then continue
    -- under mutual recursion the name alone: the fingerprint must not depend on where the walk began
    let x ← if stack.contains m then pure (mix 89 (hash m)) else do pure (mix (hash m) (← deepFp env fps m (n :: stack)))
    h := h + x
  unless stack.any (names.contains ·) do fps.modify (·.insert n h)
  return h

/-- `deepFp` of the constants of the file that `env1` has and `env0` does not. -/
def addedFp (env0 env1 : Environment) : BaseIO UInt64 := do
  let (n0, _) := branchConsts env0
  let (n1, cs) := branchConsts env1
  let fps ← IO.mkRef {}
  let mut h : UInt64 := 0
  for c in cs.take (n1 - n0) do h := h + mix (hash c.name) (← deepFp env1 fps c.name)
  return h

/-- What the key holds of the file for a run of `stx` on a goal that reads `read` (see above). -/
private def fileFp (tag : Tag) (env : Environment) (stx : Syntax) (read : Array Expr) : BaseIO UInt64 := do
  let (some fps, some byLast) := (tag.fps?, tag.byLast?) | return hash tag.prefix
  if searches stx then return mix 3 (hash tag.prefix)
  let idx ← match ← byLast.get with
    | some m => pure m
    | none =>
      let m := (branchConsts env).2.foldl (init := ({} : Std.HashMap String (Array Name))) fun m c =>
        match c.name.eraseMacroScopes with
        | .str _ s => m.alter s fun a => some ((a.getD #[]).push c.name)
        | _ => m
      byLast.set (some m)
      pure m
  let mut names : Std.HashSet Name := {}
  for e in read do
    for m in e.getUsedConstants do
      if isFileConst env m then names := names.insert m
  for s in synNames stx do
    for m in idx.getD s #[] do names := names.insert m
  let mut h : UInt64 := 0
  for n in names do h := h + mix (hash n) (← deepFp env fps n)
  return mix (mix 5 (hash tag.loose)) h

private def memoUsable (opts : Options) : Bool :=
  !opts.hasTrace && !profiler.get opts && !diagnostics.get opts

/-- `f`, the elaborator `declName`: its closing runs logged (`LEANFAST_TACTIC_LOG`), stored and answered
(`LEANFAST_TACTIC_MEMO=1`). -/
def wrap (declName : Name) (f : Tactic) : Tactic := fun stx => do
  let h0 ← IO.getNumHeartbeats
  let gs ← getGoals
  let some g := gs.head? | f stx
  let tag := tagExt.getState (← getEnv)
  let memo := memoOn && !tag.off && memoUsable (← getOptions)

  prof 0 1
  let mut looked := ""
  let tl ← IO.monoNanosNow
  let key? : Option ((UInt64 × UInt64) × UInt64 × UInt64) ← if memo && tag.kinds.contains (synHash stx) then
      match goalRead (← getMCtx) g with
      | some ((a, b), read) =>
        let opts ← getOptions
        let sc := scopeHash (← readThe Core.Context)
        let r0 := mix (mix (synHash stx) (optionsHash opts)) (hash tag.header)
        let r := mix r0 (mix (← fileFp tag (← getEnv) stx read) sc)
        pure (some ((mix a r0, mix b (mix r0 31)), mix a r, mix b (mix r 31)))
      | none => pure none
    else pure none
  if key?.isSome then prof 1 1; prof 2 ((← IO.monoNanosNow) - tl)
  if let some (key0, key) := key? then
    if tag.table[key]?.isNone then
      looked := "miss, "
      if let some r := tag.hits? then r.modify fun c => { c with misses := c.misses + 1 }
    if let some e := tag.table[key]? then
      let t0 ← IO.monoNanosNow
      let s ← saveState
      let cs ← getThe Core.State
      let why ← tryCatchRuntimeEx (do
          let mctx ← getMCtx
          let base := (cs.ngen.idx, cs.nextMacroScope, mctx.mvarCounter, mctx.lmvarCounter)
          if let some l := e.lintSimp? then
            if l != (← simpLint) then return "linter"
          unless e.plan.isEmpty do
            let term0 ← getThe Term.State
            let np := (← getThe Meta.State).postponed.size
            let n0 := cs.infoState.trees.size
            let m0 := cs.messages.unreported.size
            for st in e.plan do runStep stx st
            unless pendingSame term0 (← getThe Term.State) && (← getThe Meta.State).postponed.size == np do
              return "pending state"
            let .ok h ← treesFp g n0 m0 | return "info trees"
            if h.1 != e.fp.1 then return "info trees"
            if h.2 != e.fp.2 then return "messages"
          unless e.trees.isEmpty do
            let w ← putTrees e stx g cs.infoState.trees.size cs.messages.unreported.size
            unless w.isEmpty do return w
          let w ← answer e g gs.tail h0 base
          if w.isEmpty then
            if let some m := e.mask? then pushUnusedSimpArgsInfo stx m
          return w)
        (fun _ => pure "exception")
      let line (memo why : String) : TacticM Unit := do
        writeLine { key := hex key0.1 ++ hex key0.2, key2 := hex key.1 ++ hex key.2, kind := toString stx.getKind
                    elaborator := toString declName, ms := ((← IO.monoNanosNow) - t0).toFloat / 1e6
                    start := t0.toFloat / 1e6, hb := e.hb, env := !e.aux.isEmpty
                    msgs := (← Core.getMessageLog).unreported.size != cs.messages.unreported.size
                    check := tag.check, memo, why, decl := toString ((← Term.getDeclName?).getD .anonymous)
                    text := ((toString stx.prettyPrint).replace "\n" " " |>.take 120).toString }
      prof 4 ((← IO.monoNanosNow) - t0)
      if why.isEmpty then
        prof 3 1
        if let some r := tag.hits? then
          r.modify fun c => { c with hits := c.hits + 1, savedMs := c.savedMs + e.ms }
          Counts.note r e.ms stx "hit"
        e.used.set tag.check
        if logging then line "hit" ""
        IO.setNumHeartbeats (h0 + e.hb)
        return
      looked := s!"refused ({why}), "
      if let some r := tag.hits? then r.modify fun c => { c with refused := c.refused + 1 }
      if logging then line "refused" why
      s.restore (restoreInfo := true)
      set cs
  let env0 ← getEnv
  let core0 ← getThe Core.State
  let meta0 ← getThe Meta.State
  let term0 ← getThe Term.State
  let t0 ← IO.monoNanosNow
  IO.setNumHeartbeats h0
  f stx
  let h1 ← IO.getNumHeartbeats
  let t1 ← IO.monoNanosNow
  try
    let ms := (t1 - t0).toFloat / 1e6
    -- a run that ran tactics of its own (a sequence, `case`, `·`, parentheses) leaves their info trees,
    -- which no plan makes again (`planOf`): with the memo alone, nothing below is worth doing
    let skip := !logging && ranTactics (← getInfoState).trees core0.infoState.trees.size
    let note (what : String) : TacticM Unit := do
      if memo then if let some r := tag.hits? then Counts.note r ms stx (looked ++ what)
    if skip && memo then
      if let some r := tag.hits? then r.modify fun c => { c with skipped := c.skipped + 1 }
    if !skip && ms < (if logging then minMs else memoMinMs).toFloat then note "short"
    if ms ≥ (if logging then minMs else memoMinMs).toFloat && !skip then
      let mctx ← getMCtx
      let after ← getGoals
      let rest := gs.tail
      let closes := (mctx.eAssignment.contains g || mctx.dAssignment.contains g) && after.all (rest.contains ·) &&
          !(instantiateMVarsCore mctx (mkMVar g)).1.hasMVar
      unless closes do note "does not close its goal"
      if closes then
        prof 5 1
        let tk0 ← IO.monoNanosNow
        let gh := goalRead meta0.mctx g
        let tk1 ← IO.monoNanosNow
        prof 6 (tk1 - tk0)
        if profOn && profWait then
          -- how long `Environment.toKernelEnv` would wait here
          discard <| IO.wait (← getEnv).checked
          prof 7 ((← IO.monoNanosNow) - tk1)
        if let some ((a, b), read) := gh then
          let env ← getEnv
          let r0 := mix (mix (synHash stx) (optionsHash (← getOptions))) (hash tag.header)
          let r := mix r0 (mix (← fileFp tag env0 stx read) (scopeHash (← readThe Core.Context)))
          let key := (mix a r, mix b (mix r 31))
          let mut stored := ""
          let verdict ← if !memo && !logging then pure (.error "") else if after != rest then pure (.error "goals")
            else entryOf stx gs env0 term0 meta0 core0 g (h1 - h0) ms
          let te ← IO.monoNanosNow
          prof 8 (te - tk1)
          if profOn then
            profKinds.modify fun m => m.alter stx.getKind fun
              | some (n, ns) => some (n + 1, ns + (te - tk0))
              | none => some (1, te - tk0)
          if memo then
            if let some r := tag.hits? then
              r.modify fun c => match verdict with
                | .ok _ => { c with stores := c.stores + 1 }
                | .error w => { c with notStored := c.notStored.alter w fun n => some (n.getD 0 + 1) }
            note (match verdict with | .ok _ => "stored" | .error w => s!"not stored: {w}")
            if let .ok e := verdict then
              if (← tableRef.get).size < memoMax then
                let e ← Runtime.markMultiThreaded e
                store key (synHash stx) e
                stored := "stored"
                prof 11 1
                prof 10 ((← IO.monoNanosNow) - te)
          if logging then
            let text := (toString stx.prettyPrint).replace "\n" " "
            let n1 := (← Core.getMessageLog).unreported.size
            let ctx ← readThe Core.Context
            writeLine {
              key := hex (mix a r0) ++ hex (mix b (mix r0 31)), key2 := hex key.1 ++ hex key.2
              kind := toString stx.getKind
              elaborator := toString declName, ms, start := t0.toFloat / 1e6, hb := h1 - h0
              env := !(unsafe ptrAddrUnsafe env == ptrAddrUnsafe env0)
              msgs := n1 != core0.messages.unreported.size, check := tag.check, memo := stored
              store := verdict matches .ok _, why := (match verdict with | .error w => w | .ok _ => "")
              margin := ctx.maxHeartbeats != 0 && (h1 - ctx.initHeartbeats) * 10 > ctx.maxHeartbeats * 9
              decl := toString ((← Term.getDeclName?).getD .anonymous), text := (text.take 120).toString }
  catch _ => pure ()
  IO.setNumHeartbeats h1

/-- `env` (a header state of identity `ident`) with every tactic elaborator wrapped by `wrap`, when
`LEANFAST_TACTIC_LOG` or `LEANFAST_TACTIC_MEMO=1` is set. -/
def withHeader (env : Environment) (ident : String) : Environment :=
  if !active then env else
  let env := tagExt.modifyState env ({ · with header := ident })
  tacticElabAttribute.ext.modifyState env fun st =>
    { st with table := st.table.fold (init := st.table) fun t k es =>
        t.insert k (es.map fun e => { e with value := wrap e.declName e.value }) }

/-- `env` for a command of check number `check`; `off`: without the memo; `hits`: counts its answers. -/
def withCheck (env : Environment) (check : Nat) (off : Bool := false) (hits? : Option (IO.Ref Counts) := none)
    («prefix» : String := "") (loose : String := "") (fps? : Option (IO.Ref (Std.HashMap Name UInt64)) := none) :
    BaseIO Environment := do
  if !active then return env
  if memoOn && !off then publish
  let (table, kinds) ← if memoOn && !off then pure (← tableRef.get, ← kindsRef.get) else pure ({}, {})
  let fps? ← if !memoOn || off then pure none else match fps? with
    | some r => pure (some r)
    | none => some <$> IO.mkRef {}
  let byLast? ← if memoOn && !off then some <$> IO.mkRef none else pure none
  return tagExt.modifyState env ({ · with check, off, hits?, table, kinds, «prefix», loose, fps?, byLast? })

end Leanfast.TacticMemo
