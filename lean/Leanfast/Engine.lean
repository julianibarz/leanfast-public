/-
leanfast check engine (step 1a).

Drives Lean's own parser and elaborator command by command, exactly like `Lean.Language.Lean.process`
does for the command line, but with three kinds of reuse:

* the state after the header is kept in memory, so `import` is paid once per import set;
* the state after every command is kept in memory under a signature chain that ignores theorem proofs;
* the messages of every command are stored under a hash of (chain before, counters, full command text).
-/
import Lean
import Std.Sync.Mutex
import Leanfast.Image
import Leanfast.Native
import Leanfast.DeclCache
import Leanfast.TacticMemo

open Lean Elab

namespace Leanfast

/-- The decoder of `Lean.Shell` (not exported from there): invalid UTF-8 becomes U+FFFD. -/
@[extern "lean_decode_lossy_utf8"]
opaque decodeLossyUTF8 (a : @& ByteArray) : String

/-- The source text exactly as `lean FILE` reads it (`Lean.shellMain`): lossy UTF-8, `#lang lean4` line dropped.
`none` for an unknown `#lang`, which stock rejects before elaboration: nothing on stdout, exit code 1. -/
def sourceOf (bytes : ByteArray) : Option String :=
  let contents := decodeLossyUTF8 bytes
  if let some rest := contents.dropPrefix? "#lang" then
    let endLinePos := rest.find '\n'
    if (rest.sliceTo endLinePos |>.trimAscii) == "lean4" then
      some (rest.sliceFrom endLinePos).copy
    else
      none
  else
    some contents

def readSource (file : System.FilePath) : IO (Option String) :=
  return sourceOf (← IO.FS.readBinFile file)

/-! ## Realizations of imported constants

Lean caches what it derives on demand from imported constants (equation lemmas, matcher equations, ...) in a
mutable table that lives inside the environment and is created by the import. One process, one file: the
table belongs to that file. Here the imported environment outlives a check, and the derived constants are
private to the main module that asked first, so every check gets a table of its own. -/

/-- A constant that is private to a module of Lean. Elaboration fails if Lean no longer has it. -/
elab "private_const% " mod:ident decl:ident : term =>
  Meta.mkConstWithFreshMVarLevels (mkPrivateNameCore mod.getId decl.getId)

private def kernelExts : Kernel.Environment → Array EnvExtensionState :=
  private_const% Lean.Environment Lean.Kernel.Environment.extensions

/-- `exts` with the initial states `tail` of registry slots `n, n+1, ...` appended past its end (no-op unless its
size is in `[n, n + tail.size)`). -/
private def padExtArray (n : Nat) (tail : Array EnvExtensionState) (exts : Array EnvExtensionState) :
    Array EnvExtensionState :=
  if n ≤ exts.size && exts.size < n + tail.size then exts ++ tail.extract (exts.size - n) tail.size else exts

/-- `k` keeping its own extension states, padded. Lean's own `ensureExtensionsArraySize` (for `import`) sets the
checked environment's states to the base's, right only when they are equal: after elaboration they are not, and
the module's entries would be lost from what `writeModule` exports. -/
private def padKernelEnv (n : Nat) (tail : Array EnvExtensionState) (k : Kernel.Environment) : Kernel.Environment :=
  let mk := (private_const% Lean.Environment Lean.Kernel.Environment.mk : ConstMap → Bool → Kernel.Diagnostics →
    Std.HashMap Name ModuleIdx → Array EnvExtensionState → Array EnvExtensionState → EnvironmentHeader →
    Kernel.Environment)
  let irBase := (private_const% Lean.Environment Lean.Kernel.Environment.irBaseExts :
    Kernel.Environment → Array EnvExtensionState) k
  mk k.constants k.quotInit k.diagnostics k.const2ModIdx (padExtArray n tail (kernelExts k)) (padExtArray n tail irBase)
    k.header

/-- Pads `env`'s extension states to the process's extension registry (no-op when the sizes match). A warm
header's environment is sized to the registry at its import; a later import in this process can register more
extensions (`initialize`), and code that walks the whole registry (`writeModule`'s `computeExtEntries`) would
then read past the end ("invalid environment extension has been accessed"). Padded states are `mkInitial`;
the checked and both base states (private, public) each keep their own entries. -/
def padExtensions (env : Environment) : IO Environment := do
  let n := (kernelExts env.toKernelEnv).size
  let tail ← (private_const% Lean.Environment Lean.EnvExtension.ensureExtensionsArraySize.loop :
    Nat → Array EnvExtensionState → IO (Array EnvExtensionState)) n #[]
  if tail.isEmpty then return env
  -- As `import` does for extensions registered while importing: the new persistent extensions get one (empty)
  -- `importedEntries` slot per module of the header, filled from the modules' entries (none: a header module
  -- with entries for an extension would have registered it when the header was imported).
  let pExts ← persistentEnvExtensionsRef.get
  let start := (pExts.findIdx? (·.toEnvExtension.idx ≥ n)).getD pExts.size
  let full ← (private_const% Lean.Environment Lean.setImportedEntries :
    Array EnvExtensionState → Array ModuleData → Nat → IO (Array EnvExtensionState))
    (kernelExts env.toKernelEnv ++ tail) env.header.moduleData start
  let tail := full.extract n full.size
  let pad := padKernelEnv n tail
  let base := (private_const% Lean.Environment Lean.Environment.base) env
  let base := (private_const% Lean.Environment Lean.VisibilityMap.mk)
    (pad ((private_const% Lean.Environment Lean.VisibilityMap.private) base))
    (pad ((private_const% Lean.Environment Lean.VisibilityMap.public) base))
  return (private_const% Lean.Environment Lean.Environment.mk)
    base
    (padExtArray n tail ((private_const% Lean.Environment Lean.Environment.serverBaseExts) env))
    (env.checked.map (sync := true) pad)
    ((private_const% Lean.Environment Lean.Environment.asyncConstsMap) env)
    ((private_const% Lean.Environment Lean.Environment.asyncCtx?) env)
    ((private_const% Lean.Environment Lean.Environment.importRealizationCtx?) env)
    ((private_const% Lean.Environment Lean.Environment.localRealizationCtxMap) env)
    ((private_const% Lean.Environment Lean.Environment.allRealizations) env)
    env.isExporting

/-- Yields a function that gives an environment the same new, empty table for the realizations of imported
constants. `env` is the environment of the check right after its header (main module set). -/
def ownImportRealizations (env : Environment) : BaseIO (Environment → Environment) := do
  let some ctx := (private_const% Lean.Environment Lean.Environment.importRealizationCtx?) env
    | return id
  let ctx := (private_const% Lean.Environment Lean.RealizationContext.mk)
    ((private_const% Lean.Environment Lean.RealizationContext.env) ctx)
    ((private_const% Lean.Environment Lean.RealizationContext.opts) ctx)
    (← IO.mkRef {})
  return fun env => (private_const% Lean.Environment Lean.Environment.mk)
    ((private_const% Lean.Environment Lean.Environment.base) env)
    ((private_const% Lean.Environment Lean.Environment.serverBaseExts) env)
    env.checked
    ((private_const% Lean.Environment Lean.Environment.asyncConstsMap) env)
    ((private_const% Lean.Environment Lean.Environment.asyncCtx?) env)
    (some ctx)
    ((private_const% Lean.Environment Lean.Environment.localRealizationCtxMap) env)
    ((private_const% Lean.Environment Lean.Environment.allRealizations) env)
    env.isExporting

/-! ## Hashing -/

/-- 128-bit content hash: two passes of Lean's native string hash over differently aligned input. -/
structure Hash where
  hi : UInt64
  lo : UInt64
  deriving BEq, Hashable, Inhabited

private def hexChar (n : UInt64) : Char :=
  let n := n.toNat
  if n < 10 then Char.ofNat (48 + n) else Char.ofNat (87 + n)

private def hex64 (x : UInt64) : String := Id.run do
  let mut s := ""
  for i in [0:16] do
    s := s.push (hexChar ((x >>> (60 - 4 * i).toUInt64) &&& 0xf))
  return s

def Hash.toHex (h : Hash) : String := hex64 h.hi ++ hex64 h.lo

def hashStr (s : String) : Hash := ⟨hash s, hash ("\x02lf\x03" ++ s)⟩

def Hash.mix (h : Hash) (s : String) : Hash := hashStr (h.toHex ++ "\n" ++ s)

/-! ## Stored command results -/

def countersKey (s : Command.State) : String :=
  s!"{s.ngen.namePrefix}:{s.ngen.idx}:{s.auxDeclNGen.namePrefix}:{s.auxDeclNGen.idx}:{s.auxDeclNGen.parentIdxs}"

/-- The counters of a command state that are visible in messages (`?m.N`, auxiliary names). -/
structure Counters where
  ngenIdx : Nat
  auxIdx  : Nat
  deriving BEq, Inhabited, ToJson, FromJson

def Counters.ofState (s : Command.State) : Counters :=
  { ngenIdx := s.ngen.idx, auxIdx := s.auxDeclNGen.idx }

def Counters.apply (c : Counters) (s : Command.State) : Command.State :=
  { s with ngen := { s.ngen with idx := c.ngenIdx }, auxDeclNGen := { s.auxDeclNGen with idx := c.auxIdx } }

/-- What is stored on disk for one command. Message lines are relative to the first line of the command. -/
structure CmdResult where
  /-- The command text up to its last token: checked on every hit. -/
  text    : String
  msgs    : Array SerialMessage
  /-- Set when a message points before the command: the entry is then only valid at this line. -/
  absLine : Option Nat := none
  /-- Set when a message points into the whitespace and comments after the command: they must match too. -/
  trail   : Option String := none
  /-- Counters after the command, when only the two indices changed. -/
  post    : Option Counters
  elabMs  : Nat := 0
  /-- Counters before the command: with `post`, what it consumed, for a replay after the same commands
  with other counters (`Engine.neutral`). -/
  pre     : Option Counters := none
  /-- Why the result must not be replayed under other counters: its messages show a counter, or it added
  a constant named after the file's counter of auxiliary names. -/
  notNeutral : Option String := none
  deriving ToJson, FromJson

/-! ## Axiom facts

For every constant a command adds: whether it is an axiom, and the constants its type and value mention.
`#print axioms` is answered from these when the environment in use may hold an older proof. -/

abbrev FactMap := Std.HashMap Name (Bool × Array Name)

private def encName (n : Name) : String :=
  let rec go : Name → List String → List String
    | .anonymous, acc => acc
    | .str p s, acc => go p (s :: acc)
    | .num p k, acc => go p (("#" ++ toString k) :: acc)
  "\x1f".intercalate (go n [])

private def decName (s : String) : Name :=
  if s.isEmpty then .anonymous else
  (s.splitOn "\x1f").foldl (init := .anonymous) fun n c =>
    if c.startsWith "#" then
      match (c.drop 1).toNat? with
      | some k => .num n k
      | none => .str n c
    else .str n c

def encFacts (fs : Array (Name × Bool × Array Name)) : String := Id.run do
  let mut out := ""
  for (n, isAx, deps) in fs do
    out := out ++ (if isAx then "1" else "0") ++ "\t" ++ encName n
    for d in deps do out := out ++ "\t" ++ encName d
    out := out ++ "\n"
  return out

def decFacts (s : String) (m : FactMap) : FactMap := Id.run do
  let mut m := m
  for line in s.splitOn "\n" do
    if line.isEmpty then continue
    match line.splitOn "\t" with
    | ax :: n :: deps => m := m.insert (decName n) (ax == "1", deps.toArray.map decName)
    | _ => pure ()
  return m

private def constDeps (ci : ConstantInfo) : Bool × Array Name :=
  match ci with
  | .axiomInfo v  => (true, v.type.getUsedConstants)
  | .defnInfo v   => (false, v.type.getUsedConstants ++ v.value.getUsedConstants)
  | .thmInfo v    => (false, v.type.getUsedConstants ++ v.value.getUsedConstants)
  | .opaqueInfo v => (false, v.type.getUsedConstants ++ v.value.getUsedConstants)
  | .quotInfo _   => (false, #[])
  | .ctorInfo v   => (false, v.type.getUsedConstants)
  | .recInfo v    => (false, v.type.getUsedConstants)
  | .inductInfo v => (false, v.type.getUsedConstants ++ v.ctors.toArray)

section Diff
open PersistentHashMap

private abbrev CNode := Node Name ConstantInfo

private partial def allEntries (n : CNode) (skip : Name → Bool) (acc : Array (Name × ConstantInfo)) :
    Array (Name × ConstantInfo) :=
  match n with
  | .entries es => es.foldl (init := acc) fun acc e =>
    match e with
    | .entry k v => if skip k then acc else acc.push (k, v)
    | .ref n => allEntries n skip acc
    | .null => acc
  | .collision ks vs _ => Id.run do
    let mut acc := acc
    for k in ks, v in vs do
      unless skip k do acc := acc.push (k, v)
    return acc

private partial def hasKey (n : CNode) (k : Name) : Bool :=
  match n with
  | .entries es => es.any fun
    | .entry k' _ => k == k'
    | .ref n => hasKey n k
    | .null => false
  | .collision ks _ _ => ks.contains k

/-- Entries of `new` that are not in `old`, skipping subtrees the two maps share. -/
private unsafe def diffNodes (old new : CNode) (acc : Array (Name × ConstantInfo)) :
    Array (Name × ConstantInfo) :=
  if ptrAddrUnsafe old == ptrAddrUnsafe new then acc else
  match old, new with
  | .entries eo, .entries en => Id.run do
    let mut acc := acc
    for i in [0:en.size] do
      match en[i]!, eo[i]! with
      | .null, _ => pure ()
      | .entry k v, .entry k' _ => unless k == k' do acc := acc.push (k, v)
      | .entry k v, .ref n => unless hasKey n k do acc := acc.push (k, v)
      | .entry k v, .null => acc := acc.push (k, v)
      | .ref n, .ref n' => acc := diffNodes n' n acc
      | .ref n, .entry k' _ => acc := allEntries n (· == k') acc
      | .ref n, .null => acc := allEntries n (fun _ => false) acc
    return acc
  | _, _ => allEntries new (hasKey old) acc

end Diff

/-- The constants the environment `post` has in addition to `pre`. -/
def newConsts (pre post : Environment) : Array (Name × ConstantInfo) :=
  let a := pre.checked.get.constants.map₂.root
  let b := post.checked.get.constants.map₂.root
  unsafe diffNodes a b #[]

/-- The new constants with their direct dependencies. -/
def factsOf (added : Array (Name × ConstantInfo)) : Array (Name × Bool × Array Name) :=
  added.map fun (n, ci) => let (isAx, deps) := constDeps ci; (n, isAx, deps)

def newFacts (pre post : Environment) : Array (Name × Bool × Array Name) :=
  factsOf (newConsts pre post)

private unsafe def bytesOfUnsafe (added : Array (Name × ConstantInfo)) : Nat :=
  let visit : Expr.NumObjs.M Unit := added.forM fun (_, ci) => do
    Expr.NumObjs.visit ci.type
    if let some v := ci.value? (allowOpaque := true) then Expr.NumObjs.visit v
  4096 + 512 * added.size + 48 * (visit.run {}).2.counter

/-- An estimate of the memory the new constants take: their types and values are nearly all of what a
state holds beyond the state before it. Expressions shared between them count once. -/
@[implemented_by bytesOfUnsafe]
opaque bytesOf (added : Array (Name × ConstantInfo)) : Nat

private partial def collectAx (facts : FactMap) (c : Name) : StateT (NameSet × NameSet) CoreM Unit := do
  if (← get).1.contains c then return
  modify fun (v, a) => (v.insert c, a)
  match facts[c]? with
  | some (isAx, deps) =>
    if isAx then modify fun (v, a) => (v, a.insert c)
    deps.forM (collectAx facts)
  | none =>
    -- imported constants (precomputed by Lean), and local ones nothing was recorded for
    let axs ← Lean.collectAxioms c
    modify fun (v, a) => (v, axs.foldl (·.insert ·) a)

/-- `#print axioms`, as in `Lean.Elab.Command.elabPrintAxioms`, but reading local proofs from `facts`. -/
def printAxiomsWithFacts (facts : FactMap) (stx : Syntax) : Command.CommandElabM Unit :=
  match stx with
  | `(#print%$tk axioms $id) => withRef tk do
    let cs ← Command.liftCoreM <| realizeGlobalConstWithInfos id
    for c in cs do
      let (_, (_, axs)) ← Command.liftCoreM <| (collectAx facts c).run ({}, {})
      let axioms := axs.toArray
      if axioms.isEmpty then
        logInfo m!"'{c}' does not depend on any axioms"
      else
        logInfo m!"'{c}' depends on axioms: {axioms.qsort Name.lt |>.map MessageData.ofConstName |>.toList}"
  | _ => throwUnsupportedSyntax

/-! ## Store -/

structure Store where
  dir : System.FilePath

def Store.path (s : Store) (k : Hash) : System.FilePath :=
  let h := k.toHex
  s.dir / (h.take 2).toString / h

private def writeAtomic (p : System.FilePath) (data : String) : IO Unit := do
  try
    if let some d := p.parent then IO.FS.createDirAll d
    let tmp := p.withExtension s!"tmp{← IO.monoNanosNow}"
    IO.FS.writeFile tmp data
    IO.FS.rename tmp p
  catch _ => pure ()

def Store.get? (s : Store) (k : Hash) : IO (Option CmdResult) := do
  try
    let txt ← IO.FS.readFile (s.path k)
    match Json.parse txt >>= fromJson? with
    | .ok (r : CmdResult) => return some r
    | .error _ => return none
  catch _ => return none

def Store.put (s : Store) (k : Hash) (r : CmdResult) : IO Unit :=
  writeAtomic (s.path k) (toJson r).compress

def Store.getFacts? (s : Store) (k : Hash) : IO (Option String) := do
  try return some (← IO.FS.readFile ((s.path k).withExtension "facts"))
  catch _ => return none

def Store.putFacts (s : Store) (k : Hash) (facts : String) : IO Unit :=
  writeAtomic ((s.path k).withExtension "facts") facts

/-! ## Identity of what a header imports

The state after a header may be reused only when the files it loaded are the same. The roots of a search
path are either static (the toolchain library, package build directories), identified by path and a
generation stamp, or mutable (overlays, a project's own build directory), where every module that can be
loaded is identified by content and never by path: equal content under another path gives the same identity.

Assumption: a module in a static root does not import a package that exists only in mutable roots. A package
that a mutable root shadows is covered whole. -/

private partial def globChars : List Char → List Char → Bool
  | [], [] => true
  | '*' :: p, s => globChars p s || (match s with | [] => false | _ :: s' => globChars ('*' :: p) s')
  | c :: p, d :: s => c == d && globChars p s
  | _, _ => false

/-- `*` matches any run of characters. -/
def globMatch (pat s : String) : Bool := globChars pat.toList s.toList

def hashBytes (b : ByteArray) : Hash := ⟨hash b, hash ("\x02lf\x03".toUTF8 ++ b)⟩

structure PartStamp where
  size : UInt64
  sec  : Int
  nsec : UInt32
  /-- inode, device and status-change time (lean/stathook.c): a rebuild that keeps size and mtime changes them -/
  id   : String
  deriving BEq

@[extern "lf_file_id"] opaque fileId (path : @& String) : BaseIO String

private def stampOf (p : System.FilePath) : IO (Option PartStamp) := do
  try
    let md ← p.metadata
    return some { size := md.byteSize, sec := md.modified.sec, nsec := md.modified.nsec, id := ← fileId p.toString }
  catch _ => return none

/-- Every file `importModules` may read for the module whose `.olean` is given. -/
private def moduleParts (olean : System.FilePath) : Array System.FilePath :=
  #[olean, olean.addExtension "server", olean.addExtension "private",
    olean.withExtension "ir.sig", olean.withExtension "ir"]

@[noinline] private unsafe def importsWithRegion (olean : System.FilePath) :
    IO (Array Name × CompactedRegion) := do
  let (data, region) ← readModuleData olean
  -- rebuilt from characters: nothing in the result may point into the region
  return (data.imports.map fun i => (String.ofList i.module.toString.toList).toName, region)

private unsafe def readImportsImpl (olean : System.FilePath) : IO (Array Name) := do
  let (names, region) ← importsWithRegion olean
  region.free
  return names

/-- The import list stored in an `.olean`. -/
@[implemented_by readImportsImpl]
private opaque readImports (olean : System.FilePath) : IO (Array Name)

structure ModFile where
  stamps  : Array (Option PartStamp)
  hash    : String
  imports : Array Name
  /-- When these stamps were first seen. -/
  seenMs  : Nat
  settled : Bool

structure StaticRoot where
  gen       : String
  pkgs      : Array String
  checkedMs : Nat

structure DepCache where
  statics : IO.Ref (Std.HashMap String StaticRoot)
  files   : IO.Ref (Std.HashMap String ModFile)
  /-- A static root whose generation changed while this process was running. Its files are mapped once and
  never read again, so from then on the process no longer knows what it has loaded. -/
  changed : IO.Ref (Option String)

/-- Top-level package names of a root (what `SearchPath.findWithExt` looks for) and its top-level `.olean`s. -/
private def listRoot (root : System.FilePath) : IO (Array String × Array System.FilePath) := do
  let entries ← try root.readDir catch _ => pure #[]
  let mut pkgs := #[]
  let mut oleans := #[]
  for ent in entries.qsort (·.fileName < ·.fileName) do
    let p := ent.path
    if p.extension == some "olean" then
      oleans := oleans.push p
      if let some stem := p.fileStem then
        unless pkgs.contains stem do pkgs := pkgs.push stem
    else if (← p.isDir) then
      unless pkgs.contains ent.fileName do pkgs := pkgs.push ent.fileName
  return (pkgs, oleans)

/-- Every module file under `dir` (`.olean` and its parts), with its stamp, in a fixed order. -/
private partial def stampTree (dir : System.FilePath) (rel : String) (acc : String) : IO String := do
  let mut acc := acc
  let entries ← try dir.readDir catch _ => pure #[]
  for ent in entries.qsort (·.fileName < ·.fileName) do
    let p := ent.path
    if ((p.fileName.getD "").splitOn ".olean").length > 1 then
      if let some st ← stampOf p then
        acc := acc ++ s!"\n{rel}{ent.fileName}:{st.size}:{st.sec}:{st.nsec}:{st.id}"
    else if (← p.isDir) then
      acc ← stampTree p (rel ++ ent.fileName ++ "/") acc
  return acc

/-- Generation of a static root: its path with the stamps (size, times, inode) of every module file in it,
at any depth: a module rebuilt at the same size, or with its mtime kept, is a new generation. Looked at
again after `recheckMs`. -/
def DepCache.staticRoot (c : DepCache) (root : System.FilePath) (recheckMs : Nat := 3000) (deep := true) : IO StaticRoot := do
  let now ← IO.monoMsNow
  let old? := (← c.statics.get)[root.toString]?
  if let some r := old? then
    if now - r.checkedMs < recheckMs then return r
  let (pkgs, oleans) ← listRoot root
  let desc ← if deep then stampTree root "" root.toString else
    oleans.foldlM (init := root.toString) fun d o => do
      match ← stampOf o with
      | some st => pure (d ++ s!"\n{o.fileName.getD ""}:{st.size}:{st.sec}:{st.nsec}:{st.id}")
      | none => pure d
  let r : StaticRoot := { gen := (hashStr desc).toHex, pkgs, checkedMs := now }
  if old?.any (·.gen != r.gen) then c.changed.set (some root.toString)
  c.statics.modify (·.insert root.toString r)
  return r

/-- Content hash (over all parts) and import list of the module whose `.olean` is given; `none` if that file
does not exist. The answer is remembered under (path, size and time of every part), but only once those have
been seen unchanged for `settleMs` and the content was hashed after that: a rebuild within one timestamp
granule that keeps the sizes would otherwise go unnoticed. -/
def DepCache.modFile (c : DepCache) (olean : System.FilePath) (settleMs : Nat := 2000) :
    IO (Option (String × Array Name)) := do
  let parts := moduleParts olean
  let stamps ← parts.mapM stampOf
  if stamps[0]!.isNone then return none
  let now ← IO.monoMsNow
  let old? := (← c.files.get)[olean.toString]?
  if let some old := old? then
    if old.settled && old.stamps == stamps then return some (old.hash, old.imports)
  let mut h := hashStr "module"
  for p in parts, st in stamps do
    if st.isSome then h := h.mix (hashBytes (← IO.FS.readBinFile p)).toHex else h := h.mix "-"
  let imports ← readImports olean
  let seenMs := match old? with
    | some old => if old.stamps == stamps then old.seenMs else now
    | none => now
  let settled := now - seenMs ≥ settleMs && (← parts.mapM stampOf) == stamps
  c.files.modify (·.insert olean.toString { stamps, hash := h.toHex, imports, seenMs, settled })
  return some (h.toHex, imports)

private partial def oleanModules (dir : System.FilePath) (pre : Name) (acc : Array Name) : IO (Array Name) := do
  let mut acc := acc
  for ent in (← try dir.readDir catch _ => pure #[]) do
    let p := ent.path
    if p.extension == some "olean" then
      if let some stem := p.fileStem then acc := acc.push (.str pre stem)
    else if (← p.isDir) then
      acc ← oleanModules p (.str pre ent.fileName) acc
  return acc

/-- The identity of everything a header with these imports can load under the search path `sp`. -/
def DepCache.fingerprint (c : DepCache) (staticRoots : Array String) (sp : System.SearchPath)
    (imports : Array Import) (toolchainLib : String := "") : IO String := do
  -- per root: static?, generation, top-level packages
  let mut roots : Array (System.FilePath × Bool × Array String) := #[]
  let mut lines : Array String := #[]
  for root in sp do
    let name := root.normalize.toString
    if staticRoots.any (globMatch · name) then
      -- the toolchain's own library is named by the toolchain's identity
      let r ← c.staticRoot root (deep := name != toolchainLib)
      roots := roots.push (root, true, r.pkgs)
      lines := lines.push s!"static {name} {r.gen}"
    else
      roots := roots.push (root, false, (← listRoot root).1)
  -- as `SearchPath.findWithExt`: the first root that has the package
  let resolve (pkg : String) : Option (Nat × System.FilePath × Bool) := Id.run do
    for h : i in [0:roots.size] do
      let (root, isStatic, pkgs) := roots[i]
      if pkgs.contains pkg then return some (i, root, isStatic)
    return none
  let mut queue : Array Name := imports.map (·.module)
  -- a package that a mutable root takes over from a static one: all of it counts
  for h : i in [0:roots.size] do
    let (root, isStatic, pkgs) := roots[i]
    if isStatic then continue
    for pkg in pkgs do
      if (resolve pkg).any (·.1 == i) && roots.any (fun (_, st, ps) => st && ps.contains pkg) then
        lines := lines.push s!"shadow {pkg}"
        let pkgName := Name.mkSimple pkg
        if (← (modToFilePath root pkgName "olean").pathExists) then queue := queue.push pkgName
        queue ← oleanModules (root / pkg) pkgName queue
  let mut seen : NameSet := {}
  let mut mods : Array String := #[]
  let mut next := 0
  while h : next < queue.size do
    let m := queue[next]
    next := next + 1
    if seen.contains m then continue
    seen := seen.insert m
    match resolve (m.getRoot.toString (escape := false)) with
    | none => mods := mods.push s!"module {m} unresolved"
    | some (_, _, true) => pure ()
    | some (_, root, false) =>
      match ← c.modFile (modToFilePath root m "olean") with
      | none => mods := mods.push s!"module {m} missing"
      | some (h, imps) =>
        mods := mods.push s!"module {m} {h}"
        queue := queue ++ imps
  return "\n".intercalate (lines ++ mods.qsort (· < ·)).toList

/-! ## Command classification -/

inductive CmdClass where
  /-- A theorem whose proof is the given source range; only the rest of the text is its signature. -/
  | thm (proofStart proofStop : String.Pos.Raw)
  /-- A command that leaves the environment and scopes untouched and does not look inside proofs. -/
  | noEnv
  /-- `#print axioms`: leaves the state untouched, reads every proof it can reach. -/
  | printAx
  /-- A command that leaves the state untouched but may show proof terms (`#print`, `#reduce`). -/
  | inspect
  /-- Anything else: the whole text is its signature. -/
  | full
  deriving Inhabited

private partial def hasHole (stx : Syntax) : Bool :=
  match stx with
  | .node _ k args =>
    k == ``Lean.Parser.Term.hole || k == ``Lean.Parser.Term.syntheticHole || args.any hasHole
  | _ => false

/-- Whether the syntax holds a node whose kind ends in one of `lasts`. -/
private partial def hasKindEnding (lasts : List String) (stx : Syntax) : Bool :=
  match stx with
  | .node _ k args =>
    (match k with
      | .str _ s => lasts.contains s
      | _ => false) || args.any (hasKindEnding lasts)
  | _ => false

/-- A `let rec` in a proof adds declarations of its own (`thm.f`) that later commands can name: such a
proof is part of what the theorem adds, not only of its value. -/
private def addsAuxDecls (body : Syntax) : Bool :=
  hasKindEnding ["letrec", "whereDecls", "letRecDecls"] body

/-- The signature syntax and `declVal` of a plain theorem, looking through `... in` wrappers. -/
private partial def theoremParts? (stx : Syntax) : Option (Syntax × Syntax) :=
  let k := stx.getKind
  if k == ``Lean.Parser.Command.in then theoremParts? stx[2]
  else if k == ``Lean.Parser.Command.declaration then
    let d := stx[1]
    if d.getKind == ``Lean.Parser.Command.theorem then some (mkNullNode #[stx[0], d[1], d[2]], d[3]) else none
  else if k == `lemma then
    let d := stx[1]
    some (mkNullNode #[stx[0], d[1], d[2]], d[3])
  else none

/-- Whether the command is a `theorem`, `lemma` or `def` without attributes, `deriving`, `unsafe` or
`partial`: what it adds a tactic finds only by its name, so the tactic memo's key holds it only through the
constants a run's goal and syntax name (`TacticMemo.Tag.loose`). Anything else, including a command this
does not know, is part of that key. -/
def memoNeutralDecl (stx : Syntax) : Bool :=
  let k := stx.getKind
  let modsOk (m : Syntax) := m.getNumArgs ≥ 7 && m[1].isNone && m[5].isNone && m[6].isNone
  if k == ``Lean.Parser.Command.declaration then
    let d := stx[1]
    modsOk stx[0] && (d.getKind == ``Lean.Parser.Command.theorem ||
      (d.getKind == ``Lean.Parser.Command.definition && d.getNumArgs ≥ 5 && d[4].isNone))
  else k == `lemma && modsOk stx[0]

/-- Whether the command uses `panic!`, `assert!` or `unreachable!`, which put the position of their use
into the term they elaborate to. -/
partial def bakesPosition (stx : Syntax) : Bool :=
  let k := stx.getKind
  k == ``Lean.Parser.Term.panic || k == ``Lean.Parser.Term.assert || k == ``Lean.Parser.Term.unreachable
    || stx.getArgs.any bakesPosition

/-- Commands that may be replayed under other counters (`Engine.neutral`): declarations and the commands
that only declare, print or set the scope. Not `#eval`, `run_cmd` and other commands that run code of the
file, which can see the counters, nor commands added by libraries. -/
partial def neutralKind (stx : Syntax) : Bool :=
  let k := stx.getKind
  if k == ``Lean.Parser.Command.in then neutralKind stx[0] && neutralKind stx[2]
  else if k == ``Lean.Parser.Command.mutual then stx[1].getArgs.all neutralKind
  else k == ``Lean.Parser.Command.declaration || [``Lean.Parser.Command.deriving, ``Lean.Parser.Command.section,
    ``Lean.Parser.Command.namespace, ``Lean.Parser.Command.end, ``Lean.Parser.Command.variable,
    ``Lean.Parser.Command.universe, ``Lean.Parser.Command.check, ``Lean.Parser.Command.check_failure,
    ``Lean.Parser.Command.synth, ``Lean.Parser.Command.print, ``Lean.Parser.Command.printSig,
    ``Lean.Parser.Command.printAxioms, ``Lean.Parser.Command.printEqns, ``Lean.Parser.Command.where,
    ``Lean.Parser.Command.set_option, ``Lean.Parser.Command.attribute, ``Lean.Parser.Command.export,
    ``Lean.Parser.Command.open, ``Lean.Parser.Command.include, ``Lean.Parser.Command.omit,
    ``Lean.Parser.Command.mixfix, ``Lean.Parser.Command.notation, ``Lean.Parser.Command.macro_rules,
    ``Lean.Parser.Command.syntax, ``Lean.Parser.Command.syntaxAbbrev, ``Lean.Parser.Command.syntaxCat,
    ``Lean.Parser.Command.macro, ``Lean.Parser.Command.elab_rules, ``Lean.Parser.Command.elab, ``Lean.Parser.Command.eoi].contains k

/-- Commands whose output and effect do not depend on the values of the theorems before them: Lean's own
declarations and the commands that only set the scope or declare syntax. Every other command of the
`.full` class (`#eval`, `run_cmd`, `run_meta`, `attribute`, and any command of a library or of the file,
which may read a theorem's value, e.g. to collect its axioms) is keyed on the whole chain, proofs included,
and runs in an environment that holds exactly this file's proofs. -/
partial def proofBlindKind (stx : Syntax) : Bool :=
  let k := stx.getKind
  if k == ``Lean.Parser.Command.in then proofBlindKind stx[0] && proofBlindKind stx[2]
  else if k == ``Lean.Parser.Command.mutual then stx[1].getArgs.all proofBlindKind
  else k == ``Lean.Parser.Command.declaration || k == `lemma || [``Lean.Parser.Command.section,
    ``Lean.Parser.Command.namespace, ``Lean.Parser.Command.end,
    ``Lean.Parser.Command.variable, ``Lean.Parser.Command.universe, ``Lean.Parser.Command.set_option,
    ``Lean.Parser.Command.export, ``Lean.Parser.Command.open, ``Lean.Parser.Command.include,
    ``Lean.Parser.Command.omit, ``Lean.Parser.Command.mixfix, ``Lean.Parser.Command.notation,
    ``Lean.Parser.Command.macro_rules, ``Lean.Parser.Command.syntax, ``Lean.Parser.Command.syntaxAbbrev,
    ``Lean.Parser.Command.syntaxCat, ``Lean.Parser.Command.macro, ``Lean.Parser.Command.elab_rules,
    ``Lean.Parser.Command.elab, ``Lean.Parser.Command.moduleDoc, ``Lean.Parser.Command.eoi].contains k

/-- The command inside any `... in` wrappers. -/
private partial def innerKind (stx : Syntax) : SyntaxNodeKind :=
  if stx.getKind == ``Lean.Parser.Command.in then innerKind stx[2] else
  -- `#guard_msgs in #print x` shows what `#print x` shows
  if stx.getKind == `Lean.guardMsgsCmd then innerKind stx[4] else
  if stx.getKind == ``Lean.Parser.Command.declaration then stx[1].getKind else stx.getKind

def classify (stx : Syntax) : CmdClass :=
  if stx.hasMissing then .full else
  let k := innerKind stx
  if k == ``Lean.Parser.Command.printAxioms then
    if stx.getKind == k then .printAx else .inspect
  else if k == ``Lean.Parser.Command.print || k == ``Lean.Parser.Command.printEqns
      || k == ``Lean.reduceCmd then .inspect
  else if k == ``Lean.Parser.Command.example || k == ``Lean.Parser.Command.check
      || k == ``Lean.Parser.Command.check_failure || k == ``Lean.Parser.Command.synth
      || k == ``Lean.Parser.Command.where || k == ``Lean.Parser.Command.printSig then .noEnv
  else match theoremParts? stx with
    | some (sig, val) =>
      let vk := val.getKind
      let plain :=
        if vk == ``Lean.Parser.Command.declValSimple then
          -- `:= body`, no termination hints, no `where` declarations, and not the special `:= rfl`
          val[2].getNumArgs == 2 && val[2][0].isNone && val[2][1].isNone && val[3].isNone
            && !(val[1].isIdent && val[1].getId == `rfl)
        else vk == ``Lean.Parser.Command.declValEqns
      match plain, val.getPos?, val.getTailPos? with
      | true, some a, some b => if hasHole sig || addsAuxDecls val then .full else .thm a b
      | _, _, _ => .full
    | none => .full

/-- Whether a wrapper `set_option NAME ... in` around the command sets one of the options that decide how a
theorem body is elaborated. -/
private partial def setsElabMode (stx : Syntax) : Bool :=
  stx.getKind == ``Lean.Parser.Command.in &&
    ((stx[0].getKind == ``Lean.Parser.Command.set_option &&
        (stx[0][1].getId == `Elab.async || stx[0][1].getId == `deprecated.oldSectionVars))
      || setsElabMode stx[2])

/-- `classify`, given the options in force. Lean elaborates a theorem body apart from the rest of the file
only under `Elab.async` and without `deprecated.oldSectionVars` (`elabMutualDef`); otherwise the body runs
in the main state and what follows can depend on it, so the whole text is the signature. -/
def classifyIn (opts : Options) (stx : Syntax) : CmdClass :=
  match classify stx with
  | .thm a b =>
    if Elab.async.get opts && !Lean.Elab.Term.deprecated.oldSectionVars.get opts && !setsElabMode stx then .thm a b
    else .full
  | c => c

/-! ## Linters that warn once per file

A library linter can give a warning once per file by keeping the names of the files it has seen in a
process-wide table (`initialize … : IO.Ref (HashSet String)`, keyed by `getFileName`): the first command that
is not a module docstring enters the name and warns if the file has no module docstring so far. `lean` is one
process per file, and there the linter tasks of the commands race for that first place. In this process the
table outlives the check, files of the same name share an entry, and a replayed command never touches it.

So the engine decides. The linters named in `onceLinters` are replaced in Lean's linter list by a wrapper:
on a module docstring the linter runs as it is (that branch keeps no state); on one command of the check
(`decidesOnce`) it runs under a file name no check has used, so that it finds the table without the file and
makes its own decision; on every other command it does not run. That command's key says that it is the one,
so its stored result carries the warning and no other one does. -/

private def onceLinters : List Name := [`ModuleDocstringLinter.moduleDocstringLinter]

/-- The command a linter written as `withSetOptionIn fun stx => …` looks at. -/
private partial def lintedCommand (stx : Syntax) : Syntax :=
  if stx.getKind == ``Lean.Parser.Command.in && stx[0].getKind == ``Lean.Parser.Command.set_option then
    lintedCommand stx[2]
  else stx

private def isModuleDoc (stx : Syntax) : Bool :=
  (lintedCommand stx).getKind == ``Lean.Parser.Command.moduleDoc

/-- Whether a once-per-file linter may decide on this command: the first such command of a file is the one.
In `lean` the linters of a command run when its tasks are done, so a theorem, whose proof is a task, loses
the race to the next command without one, at the latest to the end of the file. -/
private def decidesOnce (opts : Options) (stx : Syntax) : Bool :=
  !isModuleDoc stx && !((theoremParts? stx).isSome && Elab.async.get opts)

private unsafe def addrOfImpl {α : Type} (a : α) : USize := ptrAddrUnsafe a

/-- The address of an object: identifies it for as long as someone holds it. -/
@[implemented_by addrOfImpl]
private opaque addrOf {α : Type} (a : α) : USize

/-- Tests only: `LEANFAST_TEST_HOLD_INDEX_REFS=MARK`, a file containing MARK runs
`Image.testHoldIndexRefs` after its header (where the check may be stopped by force). -/
initialize testHoldMark : Option String ← return (← IO.getEnv "LEANFAST_TEST_HOLD_INDEX_REFS").filter (!·.isEmpty)

/-- Tests only (tests/test_header_claim.py): `LEANFAST_TEST_RELOAD_HEADER=MARK`, a check whose text contains
MARK does not look its header up before it loads it, as if the header had been let go between the header
pass and the check, and its load runs `LEANFAST_TEST_LOAD_SPIN_MS` ms of Lean code more, with the claim on
the header held. -/
initialize testReloadMark : Option String ← return (← IO.getEnv "LEANFAST_TEST_RELOAD_HEADER").filter (!·.isEmpty)
initialize testLoadSpinMs : Nat ← return ((← IO.getEnv "LEANFAST_TEST_LOAD_SPIN_MS").bind (·.toNat?)).getD 0

private partial def spinUntil (t : Nat) (acc : UInt64) : BaseIO UInt64 := do
  if (← IO.monoMsNow) ≥ t then return acc
  let mut a := acc
  for i in [0:4096] do a := a * 6364136223846793005 + i.toUInt64
  spinUntil t a

/-- For every running check that has reached it: the address of its file map and the position of the command
on which once-per-file linters decide. A linter task finds its check by the file map in its context. -/
initialize firstCommands : IO.Ref (Array (USize × String.Pos.Raw)) ← IO.mkRef #[]

initialize onceSeq : IO.Ref Nat ← IO.mkRef 0

/-- Isolated checks (`Engine.checkIsolated`): the address of the file map, and whether a command has
claimed the decision. Lean's own command loop runs them, so the deciding command is not known ahead: the
first one that `decidesOnce` allows takes it. -/
initialize isolatedOnce : IO.Ref (Array (USize × IO.Ref Bool)) ← IO.mkRef #[]

private def wrapOnce (orig : Command.Linter) : Command.Linter where
  name := orig.name
  run := fun stx => do
    if isModuleDoc stx then
      orig.run stx
    else
      let ctx ← read
      let here := (addrOf ctx.fileMap, ctx.cmdPos)
      match (← isolatedOnce.get).find? (·.1 == here.1) with
      | some (_, claimed) =>
        unless decidesOnce (← getOptions) stx do return
        unless ← claimed.modifyGet (fun c => (!c, true)) do return
      | none => unless (← firstCommands.get).contains here do return
      let n ← onceSeq.modifyGet fun n => (n, n + 1)
      let own := s!"{ctx.fileName}\x00{n}"
      try
        withReader (fun c => { c with fileName := own }) (orig.run stx)
      finally
        modify fun s => { s with messages := { s.messages with
          unreported := s.messages.unreported.map fun m =>
            if m.fileName == own then { m with fileName := ctx.fileName } else m } }

/-! ## What initializers register

The `initialize` declarations of a module write process-wide tables: linters, attributes, options, and
more. `lean` is one process per file and runs the initializers of the modules that file imports. Here a check
finds what the initializers of every module loaded so far have registered. What was there before the first
import is compiled into the process, as in `lean`. A later registration belongs to a check when the
declaration that made it is in the check's imports:

* a linter runs only in the checks that import it (`gate`), decided in the linter task from its own
  environment;
* an attribute or an option changes nothing for a file that does not name it, so a check is declined when
  its text contains the name of one that its imports do not bring (`foreignNames`, `mentions`);
* everything else (deriving handlers, hooks that tactics consult, extension slots) carries no declaration
  and is only counted (`Stats.foreignInits`). -/

initialize builtinLinters : Nat ← return (← Command.lintersRef.get).size
initialize builtinModuleLinters : Nat ← return (← Command.moduleLintersRef.get).size
initialize builtinAttrs : NameSet ← return (← getBuiltinAttributeNames).foldl (·.insert ·) {}
initialize builtinOptions : NameSet ← return (← getOptionDecls).foldl (fun s n _ => s.insert n) {}

/-- The module that a private name (`_private.Module.Name.0.x`) or a name with macro scopes
(`x._@.Module.Name.123._hygCtx._hyg.4`) carries. -/
private def moduleInName? (n : Name) : Option Name :=
  let cs := n.components
  let pick (l : List Name) : Option Name :=
    match l.takeWhile (!·.isNum) with
    | [] => none
    | l => some (l.foldl (· ++ ·) .anonymous)
  if cs.head? == some privateHeader then pick cs.tail
  else pick ((cs.dropWhile (· != `«_@»)).drop 1)

/-- Whether the declaration `n` comes with the imports of `env`. The public part of a module does not
contain its private declarations, and the function of an `initialize` without a name is private, so such
a name is judged by the module it carries. -/
private def imported (env : Environment) (n : Name) : Bool :=
  (env.getModuleIdxFor? n).isSome || match moduleInName? n with
    | some m => (env.getModuleIdx? m).isSome
    | none => false

private def gate (orig : Command.Linter) : Command.Linter where
  name := orig.name
  run := fun stx => do
    if imported (← getEnv) orig.name then orig.run stx

private def gateModule (orig : Command.ModuleLinter) : Command.ModuleLinter where
  name := orig.name
  run := fun cmds => do
    if imported (← getEnv) orig.name then orig.run cmds

/-- The wrappers made so far (a wrapper has the name of the linter it wraps). -/
initialize linterWrappers : IO.Ref (Array Command.Linter) ← IO.mkRef #[]
initialize moduleLinterWrappers : IO.Ref (Array Command.ModuleLinter) ← IO.mkRef #[]

private def linterCounts : BaseIO (Nat × Nat) :=
  return ((← Command.lintersRef.get).size, (← Command.moduleLintersRef.get).size)

/-- `linterCounts`, and how many modules have had their initializers run in this process: a command during
which any of them moves may have seen a registration that its file does not import. -/
private def registrations : BaseIO (Nat × Nat × Nat) := do
  let inits ← match ← Image.interpretedInits.toBaseIO with
    | .ok n => pure n
    | .error _ => pure 0
  return ((← Command.lintersRef.get).size, (← Command.moduleLintersRef.get).size, inits)

/-- Wraps the linters that initializers have added to Lean's lists. Called at the start of every pass: an
initializer running at the same time can put an unwrapped linter back. Wrapping one twice (two checks at
once) changes nothing. Returns the lengths of the two lists. -/
private def wrapLinters : IO (Nat × Nat) := do
  let mine ← linterWrappers.get
  let todo (i : Nat) (l : Command.Linter) : Bool := i ≥ builtinLinters && !mine.any (addrOf · == addrOf l)
  let ls ← Command.lintersRef.get
  let mut n := ls.size
  if (ls.mapIdx todo).any id then
    let (made, size) ← Command.lintersRef.modifyGet fun ls =>
      let ls := ls.mapIdx fun i l =>
        if todo i l then (gate (if onceLinters.contains l.name then wrapOnce l else l), true) else (l, false)
      (((ls.filter (·.2)).map (·.1), ls.size), ls.map (·.1))
    linterWrappers.modify (· ++ made)
    n := size
  let mine ← moduleLinterWrappers.get
  let todo (i : Nat) (l : Command.ModuleLinter) : Bool :=
    i ≥ builtinModuleLinters && !mine.any (addrOf · == addrOf l)
  let ls ← Command.moduleLintersRef.get
  let mut m := ls.size
  if (ls.mapIdx todo).any id then
    let (made, size) ← Command.moduleLintersRef.modifyGet fun ls =>
      let ls := ls.mapIdx fun i l => if todo i l then (gateModule l, true) else (l, false)
      (((ls.filter (·.2)).map (·.1), ls.size), ls.map (·.1))
    moduleLinterWrappers.modify (· ++ made)
    m := size
  return (n, m)

/-- What interpreted initializers have registered that the imports of one header do not bring. -/
structure Foreign where
  /-- `Image.interpretedInits` when this was computed. -/
  ran     : Nat := 0
  /-- `Image.foreignInits`: modules outside the header whose initializers have run. -/
  inits   : Nat := 0
  /-- Attributes and options, as a file would write them. -/
  names   : Array String := #[]
  linters : Nat := 0
  deriving Inhabited

private def foreignOf (env : Environment) (ran : Nat) : IO Foreign := do
  let inits ← Image.foreignInits env.header.moduleNames
  let mut names := #[]
  for a in (← getBuiltinAttributeNames) do
    unless builtinAttrs.contains a do
      -- an attribute whose `ref` is no declaration (Mathlib's `mono`) is judged by the import that
      -- registered it: production rc9n, every `import Mathlib` file with the word `mono` ran isolated
      unless imported env (← getBuiltinAttributeImpl a).ref
          || (← Image.attributeRegisteredWithin a fun m => (env.getModuleIdx? m).isSome) do
        names := names.push (a.toString (escape := false))
  let (decls : NameMap OptionDecl) ← getOptionDecls
  for (n, d) in decls do
    unless builtinOptions.contains n do
      unless imported env d.declName do
        names := names.push (n.toString (escape := false))
  let ls ← Command.lintersRef.get
  let ms ← Command.moduleLintersRef.get
  let linters := ((ls.extract builtinLinters ls.size).filter (!imported env ·.name)).size
    + ((ms.extract builtinModuleLinters ms.size).filter (!imported env ·.name)).size
  return { ran, inits, names, linters }

private def isWordChar (c : Char) : Bool := isIdRest c || c == '.'

/-- The words of a text: longest runs of the characters names are made of, also without dots at the ends.
`«` and `»` are passed over, so `«a».b` gives `a.b`. With `leading := false`, a run that starts with a dot
(`(h.and hf).mono`, `.mono`: a field or a dot identifier, never an attribute's or an option's name) keeps
its leading dots. -/
private def wordsOf (s : String) (leading : Bool := true) : Std.HashSet String :=
  let add (set : Std.HashSet String) (w : String) : Std.HashSet String :=
    if w.isEmpty then set else
      let set := set.insert w
      let t := if leading then (w.dropWhile (· == '.')).copy else w
      let t := (t.dropEndWhile (· == '.')).copy
      if t.length == w.length then set else set.insert t
  let (set, w) := s.foldl (init := (({} : Std.HashSet String), "")) fun (set, w) c =>
    if isWordChar c then (set, w.push c) else if c == '«' || c == '»' then (set, w) else (add set w, "")
  add set w

private def contains (s sub : String) : Bool := (s.splitOn sub).length > 1

/-- The first of `names` that the text contains: as a word, or anywhere when the name is not one word.
`#help` (Batteries) lists every attribute and option of the process. A word after a dot is a field or a
dot identifier, not an attribute or an option (production rc9n: 73 of 80 files declined for 'mono' only
had `(...).mono`, Filter.Eventually.mono and the like, and ran isolated at a quarter of the speed). -/
private def mentions (contents : String) (names : Array String) : Option String :=
  if names.isEmpty then none else
    let words := wordsOf contents (leading := false)
    if contains contents "#help" then some "#help" else
    names.find? fun n => if n.all isWordChar then words.contains n else contains contents n

/-- Whether the text contains one of `names`: as a word, or anywhere when the name is not one word. -/
private def namesAny (text : String) (names : Array String) : Bool :=
  if names.isEmpty then false else
    let words := wordsOf text
    names.any fun n => if n.all isWordChar then words.contains n else contains text n

/-! ## Memory

The runtime's allocator (mimalloc) keeps one heap per thread. What a thread frees stays in its heap, and
what another thread frees for it waits there, until that thread allocates again: after a check, idle
threads sit on everything the check has freed. `collectThread` makes the calling thread give it back to
the system. -/

@[extern c inline "({ extern void mi_collect(_Bool) __attribute__((weak)); if (mi_collect) mi_collect(#1); lean_box(0); })"]
opaque collectThread (force : Bool) : BaseIO Unit

/-- 0: no sweep runs; 1: one runs; 2: one runs and another was asked for meanwhile. -/
initialize sweeping : IO.Ref Nat ← IO.mkRef 0

/-- `collectThread` on the calling thread and on the idle worker threads. The task manager has more
threads than run at a time (it adds one whenever a task blocks), and it wakes the idle ones in turn: short
tasks submitted one after the other land on different threads until every idle one has had its turn. So
tasks are sent until as many in a row have met a thread seen before as there are threads seen. Workers busy
with a check are not waited for: they give back what they free as they go on allocating.
When a sweep is running, this one is left to it: that sweep starts over when it is through. -/
def sweepHeaps : BaseIO Unit := do
  collectThread true
  if (← sweeping.modifyGet fun n => (n, if n == 0 then 1 else 2)) != 0 then return
  repeat
    let mut seen : Std.HashSet UInt64 := {}
    let mut again := 0
    for _ in [0:256] do
      let t ← BaseIO.asTask (prio := .max) do
        collectThread true
        IO.getTID
      let mut waited := 0
      while !(← IO.hasFinished t) && waited < 200 do
        IO.sleep 1
        waited := waited + 1
      unless ← IO.hasFinished t do break
      if seen.contains t.get then again := again + 1 else again := 0
      seen := seen.insert t.get
      if again > seen.size + 1 then break
    if (← sweeping.modifyGet fun n => (n, n - 1)) == 1 then break

/-- `sweepHeaps`, and waits for the sweep that was running, if one was. -/
def sweepHeapsNow : BaseIO Unit := do
  sweepHeaps
  for _ in [0:2000] do
    if (← sweeping.get) == 0 then break
    IO.sleep 1

/-- The check the calling thread works for in a host that counts memory by thread (`lf_tm_current`,
embed/src/threadmem.rs); 0 without such a host. -/
@[extern c inline "({ extern uint64_t lf_tm_current(void) __attribute__((weak)); lf_tm_current ? lf_tm_current() : (uint64_t)0; })"]
opaque tmCurrent : BaseIO UInt64

@[extern c inline "({ extern uint64_t lf_tm_switch(uint64_t) __attribute__((weak)); lf_tm_switch ? lf_tm_switch(#1) : (uint64_t)0; })"]
opaque tmSwitch (id : UInt64) : BaseIO UInt64

/-- `act` counted as work of check `id` (from `tmCurrent` where the task was started) in the host's
per-thread memory figures. -/
@[inline] def forCheck [Monad m] [MonadLiftT BaseIO m] [MonadFinally m] (id : UInt64) (act : m α) : m α := do
  if id == 0 then return ← act
  let prev ← tmSwitch id
  try act finally discard <| tmSwitch prev

@[extern c inline "({ extern void mi_process_info(size_t*, size_t*, size_t*, size_t*, size_t*, size_t*, size_t*, size_t*) __attribute__((weak)); size_t c = 0; if (mi_process_info) mi_process_info(0, 0, 0, 0, 0, &c, 0, 0); (uint64_t)c; })"]
private opaque committedBytes : BaseIO UInt64

/-- macOS: the physical footprint of the process (`ri_phys_footprint` of `proc_pid_rusage`, flavour 0), the
figure the system's memory pressure goes by. 0 where there is no such call. -/
@[extern c inline "({ extern int proc_pid_rusage(int, int, void*) __attribute__((weak)); extern int getpid(void); uint64_t b[16] = {0}; (proc_pid_rusage && proc_pid_rusage(getpid(), 0, b) == 0) ? b[9] : (uint64_t)0; })"]
private opaque footprintBytes : BaseIO UInt64

/-- A byte count of the process as read, or 0 when it cannot be one. The allocator's committed count is a
signed counter that has been seen below zero on macOS, where it then reads as nearly 2^64. -/
def saneBytes (n : Nat) : Nat := if n > 2 ^ 62 then 0 else n

/-- The process's memory as a host that embeds the engine measures it (the figure its memory policy goes
by); `none`, or a reading of 0: the engine's own sources below. -/
initialize hostMemoryRef : IO.Ref (Option (BaseIO UInt64)) ← IO.mkRef none

/-- The memory of the process, in a figure that follows what checks allocate and free: the resident
anonymous memory on Linux, the physical footprint on macOS. The allocator's own count of committed bytes
is the last resort only: it commits a whole arena (1 GiB) at a time on both and then says nothing.
A host's figure (`hostMemoryRef`) comes first. Never more than 2^62 (`saneBytes`); 0 when no source gives a figure. -/
def memoryNow : BaseIO Nat := do
  if let some host ← hostMemoryRef.get then
    let n := saneBytes (← host).toNat
    if n != 0 then return n
  if let .ok status ← (IO.FS.readFile "/proc/self/status").toBaseIO then
    if let some line := (status.splitOn "\n").find? (·.startsWith "RssAnon:") then
      let digits := line.toList.dropWhile (!·.isDigit) |>.takeWhile (·.isDigit)
      unless digits.isEmpty do
        return saneBytes (1024 * digits.foldl (fun n c => 10 * n + (c.toNat - '0'.toNat)) 0)
  let footprint := saneBytes (← footprintBytes).toNat
  if footprint != 0 then return footprint
  return saneBytes (← committedBytes).toNat

/-! ## Engine -/

structure HeaderEntry where
  state  : Command.State
  /-- The imported environment before the engine's wrappers (`DeclCache`, `TacticMemo`, `decide`): what a
  module compile starts from (`Engine.compileFrom`). -/
  raw    : Environment
  chain0 : Hash
  /-- `Image.Stats.identity` of the import: the key of this entry. -/
  ident  : String

/-- A file state kept in memory. `exact` says every proof in its environment is the one whose text is
hashed in `full`; otherwise only the signatures are guaranteed to match. -/
structure StateEntry where
  state : Command.State
  full  : Hash
  exact : Bool
  /-- An estimate of the memory the state holds beyond the state before it (`bytesOf`). -/
  bytes : Nat
  /-- The number of the last check that made or used the state. -/
  used  : IO.Ref Nat

/-- A running check, for the host that must choose one to stop (`Engine.checkMemory`). The cells are
written with `set` by one thread at a time, so a reader never waits for a writer. -/
structure Meter where
  tk     : IO.CancelToken
  /-- The number of the check. -/
  seq    : Nat
  /-- `memoryNow` when the oldest command that still runs was started. -/
  base   : IO.Ref (Option Nat)
  /-- `StateEntry.bytes` of the states the check has added. -/
  states : IO.Ref Nat
  /-- `HeaderEntry.ident` of the header state it runs on ("" for an isolated check). -/
  ident  : String := ""

structure Engine where
  store    : Option Store
  /-- Native library code (`Leanfast.Native`, docs/native-libs.md). A command that ran library code
  natively is elaborated again interpret only when it reports an error, or when the check used more than
  `nativeMargin` percent of the command's heartbeat limit while it ran (`LEANFAST_NATIVE_MARGIN`). A
  command whose text contains one of `nativeWords` is elaborated interpret only at once
  (`LEANFAST_NATIVE_WORDS`, separated by spaces: things that read the heartbeat count). -/
  nativeMargin : Nat := 50
  nativeWords  : Array String := #[]
  /-- `LEANFAST_NATIVE_SHADOW=1`: every command that ran natively is elaborated again interpret only,
  and commands run one at a time (the answers are then all the interpreter's; for measuring heartbeat
  ratios: without it the count of a natively elaborated command includes the tasks of other commands
  of the check that ran meanwhile). -/
  nativeShadow : Bool := false
  /-- `LEANFAST_NATIVE_LOG=FILE`: one JSON line per elaborated command of a check on an import set
  with library code: file, line, mode, heartbeats, limit, and why it is elaborated again. -/
  nativeLog?   : Option System.FilePath := none
  /-- `Native.classify` per header identity. -/
  nativeClass  : IO.Ref (Std.HashMap String Native.Imports)
  opts     : Options
  /-- The toolchain's own library directory: the last entry of every search path, always static. -/
  libDir   : System.FilePath
  /-- Search path roots (glob patterns) whose content is identified by a generation stamp, not by hashing. -/
  staticRoots : Array String := #["*/.lake/packages/*/.lake/build/lib/lean"]
  deps     : DepCache
  /-- Header states by the identity `Leanfast.Image` gives the import (header key and the module files
  actually loaded). -/
  headers  : IO.Ref (Std.HashMap String HeaderEntry)
  /-- Shortcut to that identity that does not walk the import graph: header key and `DepCache.fingerprint`. -/
  fronts   : IO.Ref (Std.HashMap String String)
  /-- Header loads in progress, by the key of `fronts`: a check that needs the same header waits for the
  load and then finds it in `headers`. Each task ends with its load. -/
  loading  : IO.Ref (Std.HashMap String (Task Unit))
  /-- Per header identity. -/
  foreign  : IO.Ref (Std.HashMap String Foreign)
  /-- The earlier rule (`LEANFAST_FOREIGN=strict`): decline every check whose header lacks a module whose
  initializers have run in this process. -/
  strictForeign : Bool := false
  states   : IO.Ref (Std.HashMap Hash StateEntry)
  maxStates : Nat := 50000
  /-- Bytes (`StateEntry.bytes`) the kept states may take together: `LEANFAST_STATE_MB`. -/
  stateBudget : Nat := 1500 * 1024 * 1024
  /-- The number of checks started, and the checks that run. -/
  checks   : IO.Ref Nat
  meters   : IO.Ref (Array Meter)
  /-- How long a cancelled check waits for the tasks of its commands: `LEANFAST_CANCEL_WAIT_MS`. -/
  cancelWaitMs : Nat := 3000
  /-- Commands of cancelled checks whose tasks still run (`Stats.stuck`). -/
  stuck    : IO.Ref Nat
  /-- Bytes written so far to the process's own stdout, supplied by the host. A checked file can write there
  from a thread Lean does not redirect; such output is neither captured nor replayable, so a command during
  which this number moves is not stored and its check is declined. -/
  leaked   : BaseIO UInt64 := pure 0
  /-- `decide` with the kernel's check run beside its evaluation (`decideSpec?`); off with
  `LEANFAST_DECIDE_SPEC=0`. -/
  decideSpec : Bool := true
  /-- `LEANFAST_NEUTRAL_REPLAY=1`: a command whose stored result is not found under the counters of the
  state before it is looked up again without the two indices, and replayed with them shifted. Lean's
  counters move with commands that leave the environment alone (`#check` and the like), so without this
  adding or removing such a command makes everything after it elaborate again. -/
  neutral : Bool := false

/-- The toolchain's allocator (mimalloc 2.2.3) cannot place a block of more than two arena blocks (64 MiB)
in an arena of its default size (1 GiB is one bitmap field, of which the unused upper half counts as taken
and the search only looks at a field's free top), so it reserves another such arena for nothing, maps the
block directly, and never unmaps it (`_mi_os_free_ex` computes the size to unmap as 0). A process that
lives on keeps every array of that size, at full size. In arenas of 4 GiB such blocks find room and are
given back like everything else. The option is in KiB and is changed only while it holds the default. -/
@[extern c inline "({ extern long mi_option_get(mi_option_t) __attribute__((weak)); extern void mi_option_set(mi_option_t, long) __attribute__((weak)); if (mi_option_get && mi_option_set && mi_option_get(mi_option_arena_reserve) == 1024L * 1024L) mi_option_set(mi_option_arena_reserve, 4L * 1024L * 1024L); lean_box(0); })"]
private opaque widenArenas : BaseIO Unit

/-- `libDir?` is the toolchain's library directory; by default the last entry of the process's search path,
which is where `Lean.initSearchPath` puts it. -/
def Engine.new (storeDir? : Option System.FilePath) (opts : Options)
    (libDir? : Option System.FilePath := none) : IO Engine := do
  -- same defaults as `Lean.Elab.runFrontend`
  let opts := Lean.internal.cmdlineSnapshots.setIfNotSet opts true
  let opts := Elab.async.setIfNotSet opts true
  let libDir ← match libDir? with
    | some d => pure d
    | none => match (← searchPathRef.get).getLast? with
      | some d => pure d
      | none => throw <| IO.userError "leanfast: the module search path is empty; call Lean.initSearchPath first"
  let stateBudget := match (← IO.getEnv "LEANFAST_STATE_MB").bind (·.toNat?) with
    | some mb => mb * 1024 * 1024
    | none => 1500 * 1024 * 1024
  let cancelWaitMs := ((← IO.getEnv "LEANFAST_CANCEL_WAIT_MS").bind (·.toNat?)).getD 3000
  widenArenas
  discard Native.ensureLoaded
  let nativeWords := match ← IO.getEnv "LEANFAST_NATIVE_WORDS" with
    | some w => ((w.splitOn " ").filter (!·.isEmpty)).toArray
    -- what reads the count in compiled Lean code, where no hook sees it: library search and its users,
    -- `try?`, the profiler in heartbeats; and the commands made for counting
    | none => #["exact?", "apply?", "rw?", "rw??", "try?", "observe?", "hint", "says", "count_heartbeats",
                "#count_heartbeats", "useHeartbeats", "getNumHeartbeats", "getRemainingHeartbeats"]
  let meters ← IO.mkRef (#[] : Array Meter)
  Image.checksRunningRef.set do return (← meters.get).size
  if let some d := storeDir? then unsafe TacticMemo.openStore ⟨toString d⟩
  return {
    store := storeDir?.map (⟨·⟩), opts, libDir, stateBudget, cancelWaitMs
    nativeMargin := ((← IO.getEnv "LEANFAST_NATIVE_MARGIN").bind (·.toNat?)).getD 50, nativeWords
    nativeShadow := (← IO.getEnv "LEANFAST_NATIVE_SHADOW") == some "1"
    nativeLog? := (← IO.getEnv "LEANFAST_NATIVE_LOG").map (⟨·⟩)
    nativeClass := ← IO.mkRef {}
    decideSpec := (← IO.getEnv "LEANFAST_DECIDE_SPEC") != some "0"
    neutral := (← IO.getEnv "LEANFAST_NEUTRAL_REPLAY") == some "1"
    checks := ← IO.mkRef 0, meters, stuck := ← IO.mkRef 0
    strictForeign := (← IO.getEnv "LEANFAST_FOREIGN") == some "strict"
    deps := { statics := ← IO.mkRef {}, files := ← IO.mkRef {}, changed := ← IO.mkRef none }
    headers := ← IO.mkRef {}, fronts := ← IO.mkRef {}, loading := ← IO.mkRef {}, foreign := ← IO.mkRef {}, states := ← IO.mkRef {} }

/-- One of the slowest commands of a check (`Stats.top`). -/
structure TopCmd where
  /-- The start of the command's text, on one line. -/
  text : String
  ms   : Nat
  /-- "elaborated", "reelaborated" (its stored result was found but not the state after it), "replayed". -/
  how  : String
  deriving ToJson

/-- A command that was elaborated natively and then again interpret only: why, and the heartbeats it
was judged by each time (`interp` 0: the check ended before the second time). -/
structure NatAgain where
  key    : String
  line   : Nat
  why    : String
  native : Nat
  interp : Nat := 0
  deriving ToJson

structure Stats where
  cmds       : Nat := 0
  replayed   : Nat := 0
  elaborated : Nat := 0
  stateHits  : Nat := 0
  reelab     : Nat := 0
  /-- `Engine.neutral`: commands replayed under other counters; refused because their messages show a
  counter (`?m.`, `?u.`, `_uniq`, `_hyg`) or they named a constant after the file's counter; refused
  because a message points above the command and the command moved; refused for whitespace after it;
  and commands found neither way although they could be stored (something they rest on changed). -/
  neutralReplays : Nat := 0
  neutralRefusedCounter : Nat := 0
  neutralRefusedAbsLine : Nat := 0
  neutralRefusedTrail : Nat := 0
  /-- Commands not looked up without the indices: `neutralKind` is false. -/
  neutralRefusedKind : Nat := 0
  neutralMisses : Nat := 0
  axFacts    : Nat := 0
  strict     : Bool := false
  importMs   : Nat := 0
  /-- Microseconds spent on the identity of the imported files. -/
  depsUs     : Nat := 0
  /-- Where the header state came from: "engine" (kept by the engine), else `Image.Stats.source`. -/
  headerSrc  : String := "engine"
  /-- The header: parsing it, the identity of its files, the lookup or the import. The embedded engine
  checks the header by itself first; there this is that whole pass. -/
  headerMs   : Nat := 0
  /-- Waiting for another check's load of the same header (`Engine.loading`). -/
  lockWaitMs : Nat := 0
  /-- Parts of `headerMs`: parsing the header; `Image.processHeaderStats` (the import, or the lookup of a
  state the process holds, with `headerThreadMs`, `headerGateMs` and the work `importMs` counts); the
  second fingerprint after it; making the command state (`reparseOptions`, `mkState`); marking the entry
  multi-threaded. -/
  headerParseMs : Nat := 0
  headerProcessMs : Nat := 0
  headerThreadMs : Nat := 0
  headerGateMs : Nat := 0
  headerRecheckMs : Nat := 0
  headerStateMs : Nat := 0
  headerMarkMs : Nat := 0
  /-- `Image.Stats.waitMs`: waiting in the import queue for other headers' full imports. -/
  importWaitMs : Nat := 0
  /-- Modules whose interpreted `initialize` declarations this check's import ran. -/
  newInits   : Nat := 0
  /-- Modules outside this header whose interpreted `initialize` declarations this process has run. -/
  foreignInits : Nat := 0
  /-- Of what they registered: linters (not run in this check), and attributes and options (the check is
  declined when the file contains one of their names). -/
  foreignLinters : Nat := 0
  foreignNames : Nat := 0
  /-- `StateEntry.bytes` of the states this check added to the engine's memory. -/
  stateBytes : Nat := 0
  /-- `Engine.checkMemory` at the end of the check: the host's figure for a check shorter than its poll. -/
  memEndBytes : Nat := 0
  /-- Commands checked with the kernel's check of `decide` run beside its evaluation (`decideSpec?`), and
  passes started over without it because what the command added was not what that check accepted. -/
  specDecides : Nat := 0
  specReruns : Nat := 0
  /-- Passes given up and started again because linters were registered while they ran. -/
  reruns     : Nat := 0
  /-- The linters registered while those passes ran. -/
  lintersRegistered : Array String := #[]
  /-- Commands whose tasks were still running when the cancelled check gave its answer: code that does
  not look at its cancel token (interpreted or compiled code in a theorem body). Each keeps a thread of
  the task pool, and what it holds, until it ends by itself. -/
  stuck      : Nat := 0
  /-- Waiting for the library-search indexes of the header and installing them (`Image.IndexUse`). -/
  indexMs    : Nat := 0
  /-- Of `indexMs`: blocked by holders of another header state (or a check that holds them alone). -/
  indexWaitMs : Nat := 0
  /-- Of `indexMs`: waiting for this state's indexes to be built. -/
  indexBuildMs : Nat := 0
  /-- Why the check was run again for the indexes (`indexReruns`), for the first time. -/
  indexCause : String := ""
  /-- Where they came from: "prebuilt"; "built" or "derived" (from a base's) while the check waited;
  "own" (the check builds them for itself alone, as stock Lean does). "" when no command used them. -/
  indexSrc   : String := ""
  /-- Passes run again because a command used them without holding them or added star lemmas of its own. -/
  indexReruns : Nat := 0
  totalMs    : Nat := 0
  /-- Checked by `Engine.checkIsolated`. -/
  isolated   : Bool := false
  /-- The imports hold process-wide mutable state of a user module (`userInitState`): it was reset before
  this check, and the result must not be kept. -/
  processState : Bool := false
  /-- Declarations the kernel-accept cache answered (`DeclCache`; no kernel check ran for them), the ones
  it checked and stored, the kernel time the answered ones took when they were checked, and time spent
  waiting for another check of the same declaration. -/
  declHits    : Nat := 0
  declMisses  : Nat := 0
  declSavedMs : Nat := 0
  declWaitMs  : Nat := 0
  /-- Time (µs) and small allocations spent computing declaration keys. -/
  declKeyUs     : Nat := 0
  declKeyAllocs : Nat := 0
  /-- `decide` evaluations answered from the cache (`DeclCache.evalDecideCached`), evaluated and stored, and
  the time the answered ones took when they were evaluated. -/
  decideHits    : Nat := 0
  decideMisses  : Nat := 0
  decideSavedMs : Nat := 0
  /-- Time (µs) spent on `decide` keys. -/
  decideKeyUs   : Nat := 0
  /-- Kernel splitting (`DeclCache.splitCheck`): declarations accepted as pieces and rest, pieces the
  declarations' own checks ran (the others were checked beside `decide`), ms waited for pieces, ms of the rests. -/
  splitDecls    : Nat := 0
  splitPieces   : Nat := 0
  splitWaitMs   : Nat := 0
  splitRestMs   : Nat := 0
  /-- The tactic memo in the pass that gave the answer (`TacticMemo.Counts`), and its process-wide profile
  (`LEANFAST_TACTIC_MEMO_PROF`); `null` when off. -/
  memo       : Json := .null
  memoProf   : Json := .null
  /-- The five commands of the last pass that took longest, slowest first. -/
  top        : Array TopCmd := #[]
  /-- Native library code: "" (not in play), "native" (`nativeModules` modules of the imports run it), or
  "interp" (the whole check ran interpret only: the import set does not match the libraries, or more
  than 32 commands had to be elaborated again). -/
  nativeMode    : String := ""
  nativeModules : Nat := 0
  /-- Commands elaborated again interpret only, and why (first of each kind of reason). -/
  nativeReruns  : Nat := 0
  /-- Milliseconds of the passes that followed a pass which found such commands: what the second runs
  cost, the replay of the commands before them and the elaboration of the commands after them
  included. -/
  nativeRerunMs : Nat := 0
  nativeWhy     : Array String := #[]
  /-- The most heartbeats the check used during one natively elaborated command of the last pass. -/
  nativeHbMax   : Nat := 0
  nativeAgain   : Array NatAgain := #[]
  deriving ToJson

structure CheckOut where
  out   : String
  code  : UInt32
  stats : Stats
  /-- Set when the engine cannot promise stock's output for this file with what its checks share: the
  caller runs the check again with `isolated` (`Engine.checkIsolated`). Never set by an isolated check. -/
  decline? : Option String := none
  /-- An isolated check that could not give stock's answer: a failure of the engine, with the reason. -/
  internal? : Option String := none
  /-- A module compile's answer (`Engine.compileFrom`): the output and the files `lean` writes, in place of
  `out`. -/
  bin? : Option ByteArray := none

/-- The kernel's verdict on the proof `decide` would give: a theorem with these parts was accepted. -/
structure SpecOutcome where
  levelParams : List Name
  type        : Expr
  value       : Expr
  accepted    : Bool

/-- One command elaborated with `decideSpec?`: where it is, and what its `decide` started. -/
structure SpecSlot where
  fileMap  : USize
  start    : String.Pos.Raw
  stop     : String.Pos.Raw
  outcomes : IO.Ref (Array (Task (Option SpecOutcome)))
  cancels  : IO.Ref (Array IO.CancelToken)

initialize specSlots : IO.Ref (Array SpecSlot) ← IO.mkRef #[]

/-- A command that was elaborated for real in this check and still has work to collect. -/
structure Fresh where
  key?      : Option Hash
  /-- The key without the counters' indices (`Engine.neutral`), the counters before the command and the
  prefix of the file's auxiliary names. -/
  nkey?     : Option Hash := none
  pre       : Counters := ⟨0, 0⟩
  auxPrefix : Name := .anonymous
  text      : String
  trail     : String
  tailPos   : Position
  parseMsgs : MessageLog
  syncMsgs  : MessageLog
  tasks     : Array (Language.SnapshotTask Language.SnapshotTree)
  post      : Option Counters
  startMs   : Nat
  /-- When the command's own elaboration returned; its tasks may run on. -/
  readyMs   : Nat
  /-- Environments before and after, for the axiom facts of commands that change the environment. -/
  envs?     : Option (Environment × Environment)
  /-- With `trace.Elab.info`: the info trees of the command, and where their message goes. -/
  info?     : Option (Task InfoState × String × Position) := none
  /-- The process's random generator (`IO.stdGenRef`) when the command started. -/
  gen0      : Nat × Nat := (0, 0)
  /-- `memoryNow` when the command started, or shortly before. -/
  mem0      : Nat := 0
  /-- The command's messages once everything it started has finished, whether it is complete (see
  `Engine.finish`), `bytesOf` the constants it added, and its time as recorded in the store. -/
  done      : Task (Array SerialMessage × Bool × Nat × Nat) := .pure (#[], false, 0, 0)
  /-- Ends when everything the command itself started has finished. -/
  ownEnd    : Task Unit := .pure ()
  /-- Set when the command ran with the kernel check of its `decide` beside the evaluation; and the
  options it ran under. -/
  spec?     : Option (SpecSlot × Options) := none

/-- One command of the file, in order: stored messages (relative lines), or a real elaboration. -/
structure CmdOut where
  line    : Nat
  /-- The command's text in the file. -/
  begin   : String.Pos.Raw := 0
  stop    : String.Pos.Raw := 0
  /-- `TopCmd.how`; the time of a fresh command is in its `done`. -/
  how     : String := "replayed"
  ms      : Nat := 0
  stored? : Option (Array SerialMessage) := none
  fresh?  : Option Fresh := none
  /-- Messages already rendered (used by `#print axioms` answered from facts). -/
  ready?  : Option (Array SerialMessage) := none

/-- How a pass uses native library code. -/
structure NatRun where
  /-- 0: not in play. 1: commands run it, except those listed in `interp`. 2: the caller runs the whole
  pass interpret only. -/
  mode   : Nat := 0
  /-- `Native.checkEnter` of the check. -/
  token  : UInt64 := 0
  /-- Keys of the commands that earlier passes found must be elaborated interpret only. -/
  interp : Array String := #[]
  /-- The check's record of those commands. -/
  again  : Option (IO.Ref (Array NatAgain)) := none

/-- Message texts that can differ between native and interpreted library code (docs/native-libs.md, 4):
the allocation count reaches a limit at another point (heartbeats), the machine stack or the memory
threshold is reached at another depth, or the interpreter fails on an `extern` declaration that native
library code before it would have called. Not here, because Lean code or the kernel counts them the
same in both modes: "maximum recursion depth has been reached" (`withIncRecDepth`: a depth kept in the
context), "(kernel) deterministic timeout" (the type checker's own step counter). -/
private def natModeTexts : Array String := #[
  "deterministic) timeout", "maximum number of heartbeats", "deep recursion", "tack overflow",
  "excessive memory consumption", "native implementation"]

/-- What `Engine.finish` needs to judge a command that was elaborated with native library code in play. -/
structure NatCmd where
  token  : UInt64
  /-- The check's heartbeats, all threads together, before the command and when its own elaboration
  returned. -/
  hb0    : UInt64
  hb1    : UInt64
  /-- What the elaborating thread used in between. -/
  own    : Nat
  /-- `Native.checkSeq` before the command, and the command's number (`Native.cmdBegin`). -/
  seq0   : UInt64
  cmd    : UInt64
  /-- `Native.checkReads` before the command. -/
  reads0 : UInt64
  /-- The command's heartbeat limit; 0: none. -/
  limit  : Nat
  /-- The command ran interpret only. -/
  interp : Bool
  key    : String
  /-- Keys of the commands of this pass that must be elaborated again interpret only, with the reason. -/
  found  : IO.Ref (Array (String × String))
  hbMax  : IO.Ref Nat
  /-- The command is one that an earlier pass found (`NatRun.interp`); where to record both counts. -/
  again  : Bool := false
  log    : Option (IO.Ref (Array NatAgain)) := none
  /-- Ends when the command before has been judged. -/
  prev   : Task Unit
  file   : String
  line   : Nat

private def substr (s : String) (a b : String.Pos.Raw) : String :=
  ({ str := s, startPos := a, stopPos := b } : Substring.Raw).toString

/-- Same as `doElab` in `Lean.Language.Lean`, with the elaboration step as a parameter. -/
private def doElabWith (ictx : Parser.InputContext) (act : Command.CommandElabM Unit)
    (cmdState : Command.State) (beginPos : String.Pos.Raw) (cancelTk : IO.CancelToken) :
    IO Command.State := do
  let scope := cmdState.scopes.head!
  let cmdStateRef ← IO.mkRef { cmdState with messages := .empty, traceState := {}, snapshotTasks := #[] }
  let cmdCtx : Command.Context := {
    fileName := ictx.fileName, fileMap := ictx.fileMap
    cmdPos := beginPos, snap? := none, cancelTk? := some cancelTk }
  let (output, _) ←
    IO.FS.withIsolatedStreams (isolateStderr := Core.stderrAsMessages.get scope.opts) do
      EIO.toBaseIO do
        Command.withLoggingExceptions act cmdCtx cmdStateRef
  let cmdState ← cmdStateRef.get
  let mut messages := cmdState.messages
  if !output.isEmpty then
    messages := messages.add {
      fileName := ictx.fileName
      severity := MessageSeverity.information
      pos      := ictx.fileMap.toPosition beginPos
      data     := output
    }
  return { cmdState with messages }

private def doElab (ictx : Parser.InputContext) (stx : Syntax) (cmds : Array Syntax)
    (cmdState : Command.State) (beginPos : String.Pos.Raw) (cancelTk : IO.CancelToken) :
    IO Command.State :=
  doElabWith ictx (getResetInfoTrees *> Command.elabCommandTopLevel stx cmds) cmdState beginPos cancelTk

/-- Drop what is only needed for reporting, so that kept states stay small. -/
private def slim (s : Command.State) : Command.State :=
  { s with messages := {}, traceState := {}, snapshotTasks := #[]
           infoState := { enabled := s.infoState.enabled } }

private def headerKey (stx : HeaderSyntax) (opts : Options) : String :=
  let imps := stx.imports.map fun i => s!"{i.module}/{i.importAll}/{i.isExported}/{i.isMeta}"
  s!"{imps}|{stx.isModule}|{opts}"

private def relMsg (line : Nat) (m : SerialMessage) : SerialMessage :=
  { m with fileName := "", pos := { m.pos with line := m.pos.line - line }
           endPos := m.endPos.map fun p => { p with line := p.line - line } }

private def absMsg (fileName : String) (line : Nat) (m : SerialMessage) : SerialMessage :=
  { m with fileName, pos := { m.pos with line := m.pos.line + line }
           endPos := m.endPos.map fun p => { p with line := p.line + line } }

/-! ## `IO.Process.exit`

`lean FILE` ends where a file calls `IO.Process.exit n` (`#eval`, a tactic, an `initialize` of an import):
what was reported before stays on stdout, and the exit code is `n`. Here that would end the server. The host
defines the symbols that Lean's interpreter looks up for `IO.Process.exit` and `IO.Process.forceExit`
(`l_IO_Process_exit___boxed`, `l_IO_Process_forceExit___boxed`, in the C shims); they throw an error that
carries `exitMarker` and the code instead. The command that gets it is the exit: nothing of it, nor after
it, is reported or stored, and the check answers with that code. A file that catches the error itself
(`try IO.Process.exit 3 catch ...`) goes on, where stock exits. -/

/-- Unique to this process, so that a file cannot write it by chance. -/
initialize exitMarker : String ← do
  let b ← IO.getRandomBytes 8
  return s!"\x1fleanfast-exit-{b.foldl (fun s x => s ++ toString x.toNat) ""}:"

/-- The error `IO.Process.exit code` (`force`: `IO.Process.forceExit code`) throws in this process. -/
@[export lf_exit_error]
def exitError (code : UInt8) (force : UInt8) : IO Unit :=
  throw (IO.userError s!"{exitMarker}{if force != 0 then "F" else ""}{code}\x1f")

/-- The exit code of a message that is that error, and whether it is `forceExit`. -/
def exitOf (data : String) : Option (UInt32 × Bool) :=
  match data.splitOn exitMarker with
  | _ :: rest :: _ =>
    let force := rest.startsWith "F"
    let rest := if force then (rest.drop 1).toString else rest
    (rest.takeWhile Char.isDigit).toString.toNat?.map fun n => (n.toUInt32, force)
  | _ => none

def exitCodeOf (data : String) : Option UInt32 := (exitOf data).map (·.1)

/-- What of `out` reaches stdout when `lean` ends with `_Exit`: stdout is a pipe, and the C library has
written it out only in whole buffers of 4096 bytes. (Cut at a character boundary.) -/
def flushedPart (out : String) : String := Id.run do
  let mut n := out.utf8ByteSize / 4096 * 4096
  while n > 0 && !(String.Pos.Raw.isValid out ⟨n⟩) do n := n - 1
  return String.Pos.Raw.extract out 0 ⟨n⟩

/-- The command-line reporter (`reportMessages` in `Lean.Language.Basic`), writing into a string. -/
structure Reporter where
  opts      : Options
  out       : String := ""
  numErrors : Nat := 0
  stopped   : Bool := false
  /-- The file called `IO.Process.exit` with this code: everything after is dropped. -/
  exit?     : Option UInt32 := none
  /-- `lean --json`: one JSON object per message and line. -/
  json      : Bool := false

def Reporter.code (r : Reporter) : UInt32 :=
  r.exit?.getD (if r.numErrors > 0 then 1 else 0)

def Reporter.add (r : Reporter) (msg : SerialMessage) : Reporter := Id.run do
  if r.stopped then return r
  if let some (c, force) := exitOf msg.data then
    return { r with stopped := true, exit? := some c, out := if force then flushedPart r.out else r.out }
  let includeEndPos := Lean.Language.printMessageEndPos.get r.opts
  let numErrors := r.numErrors + (if msg.severity matches .error then 1 else 0)
  let maxE := Lean.Language.maxErrors.get r.opts
  let reached := maxE != 0 && numErrors > maxE
  let msg : SerialMessage :=
    if reached then { msg with
      data := s!"maximum number of errors ({maxE}; from option `maxErrors`) reached, exiting"
      severity := .error }
    else msg
  let out := if msg.isSilent then r.out
    else if r.json then r.out ++ (toJson msg).compress ++ "\n"
    else r.out ++ msg.toString includeEndPos
  return { r with out, numErrors, stopped := reached }

private def nowMs : BaseIO Nat := return (← IO.monoMsNow)

/-- The command's messages in `lean`'s order. When one group (the parser's, the command's own, a task's)
holds an exit (`exitCodeOf`), the messages end with that group's exit message: `lean` has reported the
groups before and nothing of that one. -/
private def freshMsgs (f : Fresh) : BaseIO (Array SerialMessage) := do
  let ser (log : MessageLog) : BaseIO (Array SerialMessage) := log.unreported.toArray.mapM (·.serialize)
  let mut groups : Array (Array SerialMessage) := #[← ser f.parseMsgs]
  let mut own ← ser f.syncMsgs
  if let some (info, fileName, pos) := f.info? then
    if let .ok msg ← info.get.trees[0]!.format.toBaseIO then
      let m : Message := {
        fileName, pos, severity := .information
        data := .tagged `trace <| .trace { cls := `Elab.info } .nil #[msg] }
      own := own.push (← m.serialize)
  groups := groups.push own
  for t in f.tasks do
    for snap in t.get.getAll do
      groups := groups.push (← ser snap.diagnostics.msgLog)
  let mut msgs := #[]
  for g in groups do
    if let some m := g.find? (exitCodeOf ·.data |>.isSome) then return msgs.push m
    msgs := msgs ++ g
  return msgs

/-! ## `decide` with the kernel beside the evaluation

Stock `by decide` evaluates the `Decidable` instance with `Meta.whnf`, returns `of_decide_eq_true p inst
(Eq.refl true)`, and the kernel evaluates the same instance again when it checks the declaration, after
the elaboration: the two run one after the other. For a command that is exactly `theorem`/`def`/`instance
… := by decide` (`decideSpec?`) the engine runs that kernel check beside the evaluation and skips the one
that would follow:

* the command is elaborated with `debug.skipKernelTC` (what the kernel adds is then not checked) and with
  `evalDecideSpec` in front of the stock elaborator of `decide`;
* `evalDecideSpec` starts a task that builds the proof as stock does (instance synthesis on a copy of the
  state, so stock's own run is not changed) and has the kernel check it as a theorem of another name, and
  then runs the stock tactic; a failure of the stock tactic cancels the task;
* when the command's tasks have ended, every constant it added must be one the kernel accepted: equal in
  type, value and universe parameters to such a theorem, or else checked by the kernel there and then
  (`Engine.verifySpec`). Otherwise the pass is started over without any of this (`Pass.specRerun`), so
  every message is stock's.

The task is on the task pool. Its allocations are on its own thread, so the heartbeats of the stock tactic
count what they count in stock; what starting the task allocates on the tactic's thread is given back to
it (`initHeartbeats`).

The task is told to stop (its cancel token) when the stock tactic fails, when the check is cancelled, and
when the check ends with the task still running. A task told to stop is waited for `specStopWaitMs` at most.
Its kernel check reads the token, and so does the interpreter for the code the kernel runs through
`Lean.reduceBool`/`Lean.reduceNat` (a definition that unfolds to them: stock's `decide` can stop before it,
at an irreducible constant, while the kernel unfolds it), once the interpreter is patched for it
(lean-819816b-interp-cancel.patch, a runtime stage);
the toolchain's own interpreter runs such code to its end. -/

private def specDeclName : Name := `_leanfast_decide_spec

/-- Constants of `decideSpec?` commands: equal to a theorem the kernel accepted beside the evaluation;
checked by the kernel afterwards (`verifySpec`); refused, so that the pass was started over. -/
initialize specCounts : IO.Ref (Nat × Nat × Nat) ← IO.mkRef (0, 0, 0)

/-- Tests only (`LEANFAST_DECIDE_SPEC=reject`): `verifySpec` refuses every command. -/
initialize specRejectAll : Bool ← return (← IO.getEnv "LEANFAST_DECIDE_SPEC") == some "reject"

/-- `theorem`, `lemma`, `def` or `instance` whose value is `by decide` and nothing else.

Mathlib's `lemma` is a command of its own, not a `declaration`: the node has the kind `lemma` and holds
the modifiers and a group ("lemma", name, signature, value), which a macro turns into a `theorem`. (In
box run d no command was taken for this reason: the files there write `lemma`.) -/
def decideSpecShape (stx : Syntax) : Bool := Id.run do
  let d := stx[1]
  let k := d.getKind
  if stx.getKind == `lemma then
    unless d.getNumArgs == 4 && d[0].isAtom && d[0].getAtomVal == "lemma" do return false
  else
    unless stx.getKind == ``Lean.Parser.Command.declaration do return false
    unless k == ``Lean.Parser.Command.theorem || k == ``Lean.Parser.Command.definition
        || k == ``Lean.Parser.Command.instance do return false
  let some val := d.getArgs.find? (·.getKind == ``Lean.Parser.Command.declValSimple) | return false
  unless val[2].getNumArgs == 2 && val[2][0].isNone && val[2][1].isNone && val[3].isNone do return false
  let by_ := val[1]
  unless by_.getKind == ``Lean.Parser.Term.byTactic do return false
  let seq := by_[1][0]
  unless seq.getKind == ``Lean.Parser.Tactic.tacticSeq1Indented && seq[0].getNumArgs == 1 do return false
  let tac := seq[0][0]
  return tac.getKind == ``Lean.Parser.Tactic.decide && tac[1].getKind == ``Lean.Parser.Tactic.optConfig
    && tac[1][0].getNumArgs == 0

/-- Options under which the kernel's work or its absence shows: traces, the profiler, diagnostics. -/
private def specOptionsOk (opts : Options) : Bool :=
  !debug.skipKernelTC.get opts && !diagnostics.get opts && !profiler.get opts
    && !opts.hasTrace

open Tactic Meta in
/-- Starts the task of `SpecSlot.outcomes` for the main goal. -/
private def launchSpec (slot : SpecSlot) : TacticM Unit := do
  let goal ← getMainGoal
  let coreCtx ← readThe Core.Context
  let coreSt ← getThe Core.State
  let metaCtx ← readThe Meta.Context
  let metaSt ← getThe Meta.State
  let tk ← IO.CancelToken.new
  if let some c := coreCtx.cancelTk? then c.onSet tk.set
  slot.cancels.modify (·.push tk)
  let opts := coreCtx.options
  let work : MetaM (Option SpecOutcome) := goal.withContext do
    let mut p ← instantiateMVars (← goal.getType)
    if p.hasFVar then p ← zetaReduce p
    if p.hasMVar || p.hasFVar then return none
    let pf ← instantiateMVars (← mkDecideProof p)
    if pf.hasMVar then return none
    let levelParams := (collectLevelParams (collectLevelParams {} p) pf).params.toList
    let decl := Declaration.thmDecl { name := specDeclName, levelParams, type := p, value := pf }
    let kenv := coreSt.env.toKernelEnv
    let hb := (Core.getMaxHeartbeats opts).toUSize
    let rd := (maxRecDepth.get opts).toUSize
    let accepted ← if DeclCache.enabled then DeclCache.kernelAccepts coreSt.env kenv hb rd decl (some tk)
      else pure ((Kernel.Environment.addDeclCore kenv hb rd decl (some tk)) matches .ok _)
    return some { levelParams, type := p, value := pf, accepted }
  let tm ← tmCurrent
  let t ← IO.asTask <| forCheck tm do
    let ctx := { coreCtx with initHeartbeats := ← IO.getNumHeartbeats, cancelTk? := some tk }
    match ← ((work.run' metaCtx metaSt).run' ctx coreSt).toBaseIO with
    | .ok r => return r
    | .error _ => return none
  slot.outcomes.modify (·.push (t.map (sync := true) fun r => r.toOption.join))

open Tactic in
/-- In front of the stock `decide` in a command elaborated with `decideSpec?`. -/
def evalDecideSpec : Tactic := fun stx => do
  let h0 ← IO.getNumHeartbeats
  let fm := addrOf (← readThe Core.Context).fileMap
  let pos := (← getRef).getPos?.getD 0
  let slot? := (← specSlots.get).findRev? fun sl => sl.fileMap == fm && sl.start ≤ pos && pos < sl.stop
  let evalDecide := if DeclCache.decideEnabled then DeclCache.evalDecideCached else evalDecide
  let some slot := slot? | evalDecide stx
  launchSpec slot
  let done ← IO.mkRef false
  let given := (← IO.getNumHeartbeats) - h0
  try
    withTheReader Core.Context (fun c => { c with initHeartbeats := c.initHeartbeats + given }) (evalDecide stx)
    done.set true
  finally
    unless ← done.get do
      for tk in ← slot.cancels.get do tk.set

open Tactic Meta in
/-- Starts the kernel check of the proof `decide` will give for the main goal (`DeclCache.pieceDecl`), so that
it is done, or under way, when the declaration reaches the kernel (`DeclCache.splitCheck`). The proof is built
as stock builds it, on a copy of the state, in the task. -/
private def launchPiece : TacticM Unit := do
  let goal ← getMainGoal
  let coreCtx ← readThe Core.Context
  let coreSt ← getThe Core.State
  let metaCtx ← readThe Meta.Context
  let metaSt ← getThe Meta.State
  let opts := coreCtx.options
  let work : MetaM Unit := goal.withContext do
    let mut p ← instantiateMVars (← goal.getType)
    if p.hasFVar then p ← zetaReduce p
    if p.hasMVar || p.hasFVar then return
    let pf ← instantiateMVars (← mkDecideProof p)
    if pf.hasMVar || pf.hasFVar then return
    let some kenv := DeclCache.pieceKernelEnv coreSt.env pf | return
    discard <| DeclCache.kernelAccepts coreSt.env kenv (DeclCache.pieceHb (Core.getMaxHeartbeats opts).toUSize)
      (maxRecDepth.get opts).toUSize (DeclCache.pieceDecl p pf) coreCtx.cancelTk?
  let tm ← tmCurrent
  discard <| IO.asTask <| forCheck tm do
    let ctx := { coreCtx with initHeartbeats := ← IO.getNumHeartbeats }
    discard <| ((work.run' metaCtx metaSt).run' ctx coreSt).toBaseIO

open Tactic in
/-- In front of every other elaborator of `decide` (`LEANFAST_DECIDE_PAR=1`): starts `launchPiece` and passes
the tactic on. What starting it allocated on this thread is given back, so stock's heartbeats are unchanged. -/
def evalDecidePar : Tactic := fun stx => do
  let h0 ← IO.getNumHeartbeats
  try
    let cfg ← elabDecideConfig stx[1]
    if !cfg.kernel && !cfg.native && !cfg.revert && specOptionsOk (← getOptions) then launchPiece
  catch _ => pure ()
  IO.setNumHeartbeats h0
  throwUnsupportedSyntax

/-- `env` with `evalDecidePar` in front of the elaborators of `decide`, when `DeclCache.parEnabled`. -/
def withDecidePar (env : Environment) : Environment :=
  if !DeclCache.parEnabled then env else
  let entry : KeyedDeclsAttribute.AttributeEntry Tactic.Tactic :=
    { key := ``Lean.Parser.Tactic.decide, declName := ``Lean.Elab.Tactic.evalDecide, value := evalDecidePar
      isBuiltin := true }
  Tactic.tacticElabAttribute.ext.modifyState env (·.insert entry)

/-- The state to elaborate a `decideSpec?` command from, and its slot. -/
private def specState (st : Command.State) (fileMap : FileMap) (start stop : String.Pos.Raw) :
    BaseIO (Command.State × SpecSlot) := do
  let slot : SpecSlot := { fileMap := addrOf fileMap, start, stop, outcomes := ← IO.mkRef #[], cancels := ← IO.mkRef #[] }
  specSlots.modify (·.push slot)
  let entry : KeyedDeclsAttribute.AttributeEntry Tactic.Tactic :=
    { key := ``Lean.Parser.Tactic.decide, declName := ``Lean.Elab.Tactic.evalDecide, value := evalDecideSpec
      isBuiltin := true }
  let env := Tactic.tacticElabAttribute.ext.modifyState st.env (·.insert entry)
  let scopes := match st.scopes with
    | sc :: rest => { sc with opts := debug.skipKernelTC.set sc.opts true } :: rest
    | [] => []
  return ({ st with env, scopes }, slot)

/-- `s` after a `decideSpec?` command, with the options and the elaborators of `pre`. -/
private def specRestore (pre s : Command.State) : Command.State :=
  let env := Tactic.tacticElabAttribute.ext.modifyState s.env fun _ =>
    Tactic.tacticElabAttribute.ext.getState pre.env
  let scopes := match s.scopes, pre.scopes with
    | sc :: rest, psc :: _ => { sc with opts := psc.opts } :: rest
    | ss, _ => ss
  { s with env, scopes }

/-- How long a worker of `launchSpec` that was told to stop (its `decide` failed, or the check ends) is
waited for. The kernel reads the token in its loops, and so does the interpreter, for the code the kernel
runs through `Lean.reduceBool` (lean-819816b-interp-cancel.patch, a runtime stage): it ends within this unless
it runs code that reads no token, such as interpreted code where the interpreter is not patched. -/
def specStopWaitMs : Nat := 250

/-- Waits for the tasks `ts` until all have ended or `ms` have passed. -/
private def waitAllFor (ts : Array (Task α)) (ms : Nat) : BaseIO Unit := do
  let t0 ← IO.monoMsNow
  for t in ts do
    while !(← IO.hasFinished t) do
      if (← IO.monoMsNow) - t0 ≥ ms then return
      IO.sleep 1

/-- Whether a worker of `slot` was told to stop. -/
private def SpecSlot.stopped (slot : SpecSlot) : BaseIO Bool :=
  return (← (← slot.cancels.get).anyM fun tk => tk.isSet)

private def verifySpecCore (slot : SpecSlot) (opts : Options) (pre post : Environment) : BaseIO Bool := do
  let refuse : BaseIO Bool := do
    specCounts.modify fun (a, b, c) => (a, b, c + 1)
    return false
  if specRejectAll then return ← refuse
  let mut accepted := #[]
  let outs ← slot.outcomes.get
  -- a worker told to stop has nothing to give: what it finished is taken, the rest is not waited for long
  if ← slot.stopped then waitAllFor outs specStopWaitMs
  for t in outs do
    if (← slot.stopped) && !(← IO.hasFinished t) then continue
    if let some o ← IO.wait t then
      if o.accepted then accepted := accepted.push o
  let kpost := post.toKernelEnv
  let hb := (Core.getMaxHeartbeats opts).toUSize
  let rd := (maxRecDepth.get opts).toUSize
  for (_, ci) in newConsts pre post do
    let lps := ci.levelParams
    let nodup := lps.eraseDups.length == lps.length
    let same := nodup && accepted.any fun o =>
      o.type == ci.type && ci.value? (allowOpaque := true) == some o.value && o.levelParams.all lps.contains
    if same && (ci matches .thmInfo _ || (ci matches .defnInfo { safety := .safe, .. })) then
      specCounts.modify fun (a, b, c) => (a + 1, b, c)
      continue
    let decl? : Option Declaration := match ci with
      | .thmInfo v => some (.thmDecl { v with name := specDeclName })
      | .defnInfo v => if v.safety == .safe then some (.defnDecl { v with name := specDeclName }) else none
      | _ => none
    let some decl := decl? | return ← refuse
    unless (Kernel.Environment.addDeclCore kpost hb rd decl none) matches .ok _ do return ← refuse
    specCounts.modify fun (a, b, c) => (a, b + 1, c)
  return true

/-- Whether every constant the command added (`pre` to `post`) is one the kernel has accepted: one of the
theorems of `slot`, or a theorem or safe definition the kernel checks here, under another name, in `post`.
The slot stays in `specSlots` until this is done, so that the end of the check stops its workers. -/
def verifySpec (slot : SpecSlot) (opts : Options) (pre post : Environment) : BaseIO Bool :=
  try verifySpecCore slot opts pre post
  finally specSlots.modify (·.filter fun sl => !(sl.fileMap == slot.fileMap && sl.start == slot.start))

/-- Whether a message shows one of the counters a neutral replay shifts: metavariable and universe
names (`?m.12`, `?u.3`), free variable and hygienic names (`_uniq.40`, `_hyg.7`). -/
def showsCounter (text : String) : Bool :=
  ["?m.", "?u.", "_uniq", "_hyg"].any fun t => (text.splitOn t).length > 1

/-- Whether `n` was made by `mkAuxDeclName` from the file's own generator (prefix `auxPrefix`, an index
after `_` at the end), so that it would be another name under another index. Inside a declaration the
generator starts again from the declaration's name (`withDeclNameForAuxNaming`); such names do not count. -/
def namedByCounter (auxPrefix n : Name) : Bool :=
  auxPrefix.isPrefixOf n && n != auxPrefix && match n with
    | .str _ s => match s.splitOn "_" |>.getLast? with
      | some d => !d.isEmpty && d.all Char.isDigit
      | none => false
    | .num .. => true
    | .anonymous => false

/-- Waits for everything a freshly elaborated command started, then stores its result, so that a check that
is cancelled later keeps it. Yields the messages and whether the command is complete: not cancelled, and
nothing was written to the process's stdout while it ran. Only complete commands are stored.

`before` is when the tasks of all earlier commands had ended; the second task is the same for the next
command. The recorded time is the command's own elaboration plus the time its tasks ran on after those of
the earlier commands: the kernel checks the declarations of a file one after the other, so the commands
after a slow proof end when that proof does, and must not be charged for it. Whether the command is
complete is decided when its own tasks end; the result is written once the earlier commands have ended too. -/
private def Engine.finish (e : Engine) (f : Fresh) (line : Nat) (leak0 : UInt64) (regs0 : Nat × Nat × Nat)
    (before : Task Nat) (cancelTk : IO.CancelToken) (aborted : IO.Ref Bool) (specFailed : IO.Ref Bool)
    (indexOk : IO (Task Bool) := pure (.pure true)) (nat? : Option NatCmd := none) :
    BaseIO (Task (Array SerialMessage × Bool × Nat × Nat) × Task Nat × Task Unit) := do
  let tree : Language.SnapshotTree := ⟨{ diagnostics := .empty }, f.tasks⟩
  -- the index check runs once the command's tasks have ended, and may itself wait for a task
  let idxOk ← BaseIO.bindTask (sync := true) (t := ← tree.waitAll) fun _ => do
    match ← indexOk.toBaseIO with
    | .ok t => pure t
    | .error _ => pure (.pure false)
  -- `verifySpec` waits for the tasks `decide` started, which a synchronous task must not do
  let tm ← tmCurrent
  let own ← BaseIO.mapTask (sync := f.spec?.isNone) (t := idxOk) fun idxOk => forCheck tm do
    let stopped := !idxOk || (← aborted.get) || (← cancelTk.isSet)
    -- a command that drew random numbers has to draw them again in every check, in file order
    let gen ← IO.stdGenRef.get
    let drew := (gen.s1, gen.s2) != f.gen0
    let specOk ← match f.spec?, f.envs? with
      | some (slot, opts), some (pre, post) => do
        let ok ← verifySpec slot opts pre post
        unless ok do specFailed.set true
        pure ok
      | some _, none => do
        specFailed.set true
        pure false
      | none, _ => pure true
    -- the command's tasks have ended, and each has recorded its heartbeats (nativehook.c)
    let natEnd ← match nat? with
      | some n => pure (← Native.checkHb n.token, ← Native.checkSeq n.token)
      | none => pure (0, 0)
    return (specOk && !stopped && (← e.leaked) == leak0 && (← registrations) == regs0, drew, ← nowMs, natEnd)
  let upTo ← BaseIO.bindTask (sync := true) own fun (_, _, endMs, _) =>
    BaseIO.mapTask (sync := true) (t := before) fun prevMs => pure (max prevMs endMs)
  let judged : Task Unit := (nat?.map (·.prev)).getD (.pure ())
  let done ← BaseIO.bindTask own fun (ok, drew, endMs, hbEnd, seqEnd) => BaseIO.bindTask judged fun _ =>
      BaseIO.mapTask (t := before) fun prevMs => forCheck tm do
    let msgs ← freshMsgs f
    let mut ok := ok && !msgs.any (exitCodeOf ·.data |>.isSome)
    -- Native library code allocates less than the interpreter, so it can pass a heartbeat limit that
    -- stock Lean hits, and whatever reads the count sees another number. Nothing is kept of a command
    -- that may be affected, nor of the commands after it: the next pass elaborates it interpret only.
    if let some n := nat? then
      -- A limit is compared with what one thread used: the thread that elaborated the command, or a
      -- task, which starts with what its parent had used. The largest task that began and ended while
      -- the command and its tasks ran may be another command's; then the figure is too large, never
      -- too small. Where the runs are not all known (too many; a limit so small that runs below it
      -- are not recorded) the figure is what all threads of the check used meanwhile.
      let peak ← Native.checkPeak n.token n.seq0 seqEnd n.cmd
      let used :=
        if peak == 0 - 1 || (n.limit != 0 && n.limit * e.nativeMargin < (← Native.runFloor).toNat * 100) then
          ((max hbEnd n.hb1) - n.hb0).toNat
        else max n.own peak.toNat
      let why? : Option String ←
        if n.interp then pure none
        else if msgs.any (fun m => natModeTexts.any (contains m.data ·)) then pure (some "error")
        else if (← Native.checkReads n.token) != n.reads0 then pure (some "heartbeat count read")
        else if n.limit != 0 && used * 100 > n.limit * e.nativeMargin then pure (some "heartbeats")
        else if e.nativeShadow then pure (some "shadow")
        else pure none
      unless n.interp do n.hbMax.modify (max · used)
      if let some log := e.nativeLog? then
        let j := Json.mkObj [("file", n.file), ("line", n.line), ("mode", if n.interp then "interp" else "native"),
          ("hb", used), ("limit", n.limit), ("rerun", (why?.map Json.str).getD Json.null)]
        discard <| (do (← IO.FS.Handle.mk log .append).putStrLn j.compress : IO Unit).toBaseIO
      if let some why := why? then n.found.modify (·.push (n.key, why))
      if let some log := n.log then
        if let some why := why? then
          log.modify (·.push { key := n.key, line := n.line, why, native := used })
        else if n.again then
          log.modify (·.map fun r => if r.key == n.key then { r with interp := used } else r)
      unless (← n.found.get).isEmpty do ok := false
    let elabMs := (f.readyMs - f.startMs) + (endMs - max f.readyMs prevMs)
    -- the commands before have ended: after one that failed `verifySpec`, a command may have seen a
    -- constant that stock would not have added
    unless ok && !(← specFailed.get) do return (msgs, false, 0, elabMs)
    -- with the tactic memo, a kernel error may be the memo's: the check runs again without it (`Engine.check`)
    if TacticMemo.memoOn && msgs.any (fun m => m.severity == .error && m.data.startsWith "(kernel)") then
      return (msgs, false, 0, elabMs)
    let added := f.envs?.map fun (a, b) => newConsts a b
    -- The constants a command adds lie among what its elaboration allocated and freed: in pages that
    -- stay with them, the more of them the more it allocated, up to about one page for every size of object.
    let bytes := (added.map bytesOf).getD 0 + min (1024 * 1024) (1024 * elabMs)
    if let (some key, some store) := (if drew then none else f.key?, e.store) then
      let before := msgs.any fun m => m.pos.line < line
      let after := msgs.any fun m =>
        m.pos.line > f.tailPos.line || (m.pos.line == f.tailPos.line && m.pos.column ≥ f.tailPos.column)
      let notNeutral :=
        if msgs.any (fun m => showsCounter m.data) then some "counter"
        else if (added.getD #[]).any (fun (n, _) => namedByCounter f.auxPrefix n) then some "auxName"
        else none
      let r : CmdResult := {
        text := f.text, msgs := msgs.map (relMsg line)
        absLine := if before then some line else none
        trail := if after then some f.trail else none
        post := f.post, elabMs, pre := some f.pre, notNeutral }
      discard <| EIO.toBaseIO (ε := IO.Error) do
        -- facts first: a result must never be found without them
        let facts := added.map (encFacts ∘ factsOf)
        if let some txt := facts then store.putFacts key txt
        store.put key r
        if let some nkey := f.nkey? then
          if let some txt := facts then store.putFacts nkey txt
          store.put nkey r
    return (msgs, true, bytes, elabMs)
  return (done, upTo, own.map (sync := true) fun _ => ())

/-- Waits for `t`; once `stop` has ended (the check is cancelled), for at most `graceMs` more. False: `t`
has not ended. -/
private def waitUnlessStopped (t : Task α) (stop : Task Unit) (graceMs : Nat) : BaseIO Bool := do
  if ← IO.hasFinished t then return true
  IO.waitAny [t.map (sync := true) fun _ => (), stop]
  let mut left := graceMs
  while !(← IO.hasFinished t) do
    if left == 0 then return false
    IO.sleep 5
    left := left - min left 5
  return true

/-- Where the axiom facts of an earlier command come from. -/
inductive FactSrc where
  | stored (key : Hash)
  /-- A command elaborated in this pass: index into the output list. -/
  | fresh (idx : Nat)
  deriving Inhabited

/-- Outcome of one pass over the file. -/
inductive Pass where
  | done (r : CheckOut)
  /-- Commands that ran native library code must be elaborated again interpret only (key, reason). Nothing
  from them on was stored or published. -/
  | needInterp (found : Array (String × String))
  /-- A command needs the true proof terms and the environment in use may hold older ones. -/
  | needExact
  /-- An initializer registered a linter while the pass ran: it was not wrapped, so it ran here whatever
  this file imports. The next pass wraps it. With the names of the linters registered. -/
  | lintersGrew (names : Array String)
  /-- A command elaborated with `decideSpec?` added a constant the kernel has not accepted: the pass is
  started over without it. -/
  | specRerun

/-- The smallest heartbeat limit a command can run under: every number that follows the option name
`maxHeartbeats` in its text (`set_option maxHeartbeats n in`; not `synthInstance.maxHeartbeats`, a
budget inside the toolchain's own code, which counts the same in both modes), and the option before
and after the command, unless the command as a whole stands under `set_option maxHeartbeats n in`.
0: no limit. -/
private def natLimit (before after : Options) (text : String) : Nat := Id.run do
  let mut ls : Array Nat := #[]
  let pieces := text.splitOn "maxHeartbeats"
  for i in [1:pieces.length] do
    let last := (pieces[i - 1]!).back
    if last == '.' || isWordChar last then continue
    let digits := (pieces[i]!.toList.dropWhile Char.isWhitespace).takeWhile Char.isDigit
    unless digits.isEmpty do ls := ls.push ((String.ofList digits).toNat! * 1000)
  -- `set_option a x in set_option b y in command`
  let mut words := ((text.map fun c => if c.isWhitespace then ' ' else c).splitOn " ").filter (· != "") |>.toArray
  let mut whole := false
  while words.size ≥ 4 && words[0]! == "set_option" && words[3]! == "in" do
    if words[1]! == "maxHeartbeats" && words[2]!.isNat then whole := true
    words := words.extract 4 words.size
  unless whole do ls := ls ++ #[Core.getMaxHeartbeats before, Core.getMaxHeartbeats after]
  let nz := ls.filter (· != 0)
  return nz.foldl min (nz.getD 0 0)

/-- The answer of a pass whose check was cancelled while some of its tasks go on (`waitUnlessStopped` gave
false). Nothing of them is stored or published (`Engine.finish`); the commands whose own tasks have not
ended are counted in `Engine.stuck` until `settled` ends. -/
private def Engine.gaveUp (e : Engine) (settled : Task Bool) (outs : Array CmdOut) (stats : Stats)
    (meter : Meter) : BaseIO Pass := do
  let mut n := 0
  for o in outs do
    if let some f := o.fresh? then
      unless ← IO.hasFinished f.ownEnd do n := n + 1
  e.stuck.modify (· + n)
  let stuck := e.stuck
  discard <| BaseIO.mapTask (t := settled) fun _ => stuck.modify (· - n)
  return .done { out := "", code := 130, stats := { stats with stuck := n, stateBytes := ← meter.states.get } }

/-- Options under which `lean` shows how it ran the command (its own snapshot tree, incremental elaboration
of tactic blocks). This engine runs commands differently, so such a file is declined. -/
private def unsupported? (opts : Options) : BaseIO (Option String) := do
  if !Lean.internal.cmdlineSnapshots.get opts then
    return some "option internal.cmdlineSnapshots is off"
  if checkTraceOption (← inheritedTraceOptions.get) opts `Elab.snapshotTree then
    return some "option trace.Elab.snapshotTree is on"
  return none

/-- The names of the linters added to Lean's lists since they had the lengths `counts`. -/
private def lintersSince (counts : Nat × Nat) : BaseIO (Array String) := do
  let ls ← Command.lintersRef.get
  let ms ← Command.moduleLintersRef.get
  return (ls.extract counts.1 ls.size).map (·.name.toString) ++ (ms.extract counts.2 ms.size).map (·.name.toString)

/-- The first `n` characters of `s` with every run of whitespace made one space. -/
private def oneLine (s : String) (n : Nat) : String := Id.run do
  let mut out := ""
  let mut len := 0
  let mut gap := false
  for c in (s.take (4 * n)).toString.toList do
    if len ≥ n then break
    if c.isWhitespace then
      gap := true
    else
      if gap && len > 0 then
        out := out.push ' '
        len := len + 1
        if len ≥ n then break
      gap := false
      out := out.push c
      len := len + 1
  return out

/-- The five commands of a finished pass that took longest. Every fresh command's `done` has ended. -/
private def topCommands (contents : String) (outs : Array CmdOut) : Array TopCmd :=
  -- the end of the input is a command without text
  let timed := (outs.filter fun o => o.stop.byteIdx > o.begin.byteIdx).map fun o => match o.fresh? with
    | some f => (f.done.get.2.2.2, o)
    | none => (o.ms, o)
  let best := (timed.qsort (·.1 > ·.1)).extract 0 5
  best.map fun (ms, o) => { text := oneLine (substr contents o.begin o.stop) 80, ms, how := o.how }

initialize includeNonce : IO.Ref Nat ← IO.mkRef 0

private partial def includeStrPaths (stx : Syntax) (acc : Array Syntax) : Array Syntax :=
  match stx with
  | .node _ k args =>
    let acc := match k with
      | .str _ "includeStr" => acc.push (args[1]?.getD .missing)
      | _ => acc
    args.foldl (fun a c => includeStrPaths c a) acc
  | _ => acc

/-- What the `include_str` terms of a command read, for its keys: "" when it has none; for a path written
as a string literal the content of that file (resolved as `elabIncludeStr` does, from the directory of
`fileName`); for any other path a value no other check gets, so that nothing it rests on is reused. -/
def includedFiles (fileName : String) (stx : Syntax) : IO String := do
  let paths := includeStrPaths stx #[]
  if paths.isEmpty then return ""
  let mut out := ""
  for p in paths do
    match p.isStrLit?, (System.FilePath.mk fileName).parent with
    | some lit, some dir =>
      let f := dir / lit
      let h ← try pure (hashBytes (← IO.FS.readBinFile f)).toHex catch _ => pure "missing"
      out := out ++ s!"{lit}={h};"
    | _, _ =>
      let n ← includeNonce.modifyGet fun n => (n + 1, n + 1)
      out := out ++ s!"once:{← IO.monoNanosNow}:{n};"
  return out

/-- One pass over the commands. With `strict`, only states whose proofs are known to match are reused. -/
private def Engine.pass (e : Engine) (ictx : Parser.InputContext) (contents : String)
    (st0 : Command.State) (own : Environment → Environment) (chain0 : Hash)
    (pstate0 : Parser.ModuleParserState)
    (rep0 : Reporter) (stats0 : Stats) (strict : Bool) (cancelTk : IO.CancelToken) (meter : Meter)
    (idx : Image.IndexUse) (spec : Bool := false) (dcell? : Option DeclCache.Ctx := none)
    (memo : Bool × Option (IO.Ref TacticMemo.Counts) := (false, none))
    (memoFps? : Option (IO.Ref (Std.HashMap Name UInt64)) := none)
    (nat : NatRun := {}) : IO Pass := do
  let fileName := ictx.fileName
  let natFound ← IO.mkRef (#[] : Array (String × String))
  let natHbMax ← IO.mkRef 0
  let mut natJudged : Task Unit := .pure ()
  let mut stats := { stats0 with strict }
  let mut rep := rep0
  let mut st := st0
  let mut sig := chain0     -- hashes signatures: identifies the state up to proof terms
  let mut full := chain0    -- hashes whole commands: identifies the state exactly
  let mut loose := chain0   -- `sig` without the commands `memoNeutralDecl` accepts (the tactic memo's key)
  let mut exact := true     -- does the environment in `st` hold exactly the proofs of this file?
  let mut owned := true     -- does the environment in `st` use this check's table of import realizations?
  let mut pstate := pstate0
  let mut cmds : Array Syntax := #[]
  let mut outs : Array CmdOut := #[]
  let mut cancelled := false
  -- axiom facts: loaded on demand, for commands before the current one
  let mut facts : FactMap := {}
  let mut factSrc : Array FactSrc := #[]
  let mut factsLoaded := 0
  -- whether every command elaborated so far in this pass is complete
  let mut settled : Task Bool := .pure true
  -- when the tasks of the commands elaborated so far had ended (`Engine.finish`)
  let mut ended : Task Nat := .pure 0
  -- `lean` seeds the generator of `IO.rand` from the system at start; here every check starts from the same
  -- seed and re-runs the commands that drew numbers, so a file gives the same answer every time
  IO.stdGenRef.set mkStdGen
  -- Theorem bodies, kernel checks and linters run in tasks with cancel tokens of their own, so the cancel is
  -- passed on to the tasks of every command elaborated so far. `aborted` is set before the first of them
  -- is told: `cancelTk.isSet` turns true only after the callback, and an interrupted task can finish before.
  -- The callback also runs when the token is dropped, which can be right after its last use in this pass.
  let aborted ← IO.mkRef false
  let specFailed ← IO.mkRef false
  let running ← IO.mkRef (#[] : Array (Language.SnapshotTask Language.SnapshotTree))
  -- A linter that an initializer registers while this pass runs is not wrapped until the next pass starts
  -- and would run here whatever this file imports: then nothing more is stored and the pass is given up.
  -- Attributes and options registered meanwhile are in reach of this file's commands too: nothing more
  -- is stored then either (`Engine.check` declines at the end if the file names one of them).
  let linters0 ← wrapLinters
  let regs0 := (linters0.1, linters0.2, (← registrations).2.2)
  -- the first command in `outs` whose tasks may still run
  let mut liveFrom := 0
  -- `memoryNow` and when it was read: commands that start within 20 ms of each other share a reading
  let mut mem := (0, 0)
  -- no command so far is one on which a once-per-file linter decides
  let mut unclaimed := true
  -- a command called `IO.Process.exit`: `lean` would not have gone on
  let mut exited := false
  -- A stored state holds the declaration ranges of the lines its commands had when they were elaborated;
  -- code of the file that reads them would see those. In such a file every declaration is kept at its line.
  -- A library command that reads them is not seen here.
  let readsRanges := ["DeclarationRange", "declRangeExt"].any fun t => (contents.splitOn t).length > 1
  let stop ← IO.Promise.new (α := Unit)
  cancelTk.onSet do
    aborted.set true
    for t in (← running.get) do t.cancelRec
    stop.resolve ()
  let stopped : Task Unit := stop.result?.map (sync := true) fun _ => ()
  unless ← idx.beginPass stopped do
    return .done { out := rep.out, code := 130, stats }
  repeat
    if (← aborted.get) || (← cancelTk.isSet) then
      cancelled := true
      break
    if (← linterCounts) != linters0 then
      for t in (← running.get) do t.cancelRec
      unless ← waitUnlessStopped settled stopped e.cancelWaitMs do
        return ← e.gaveUp settled outs stats meter
      running.set #[]
      return .lintersGrew (← lintersSince (linters0.1, linters0.2))
    -- A command whose tasks have ended is needed for its messages only: its snapshot trees (with the info
    -- trees) are let go, and a cancel no longer has to reach them. They end in file order (`Engine.finish`).
    let liveFrom0 := liveFrom
    while liveFrom < outs.size do
      if let some (f : Fresh) := outs[liveFrom]?.bind (·.fresh?) then
        unless ← IO.hasFinished f.done do break
        outs := outs.modify liveFrom fun o =>
          { o with fresh? := some { f with tasks := #[], parseMsgs := {}, syncMsgs := {}, info? := none } }
      liveFrom := liveFrom + 1
    if liveFrom != liveFrom0 then
      running.set <| (outs.extract liveFrom outs.size).flatMap fun o => (o.fresh?.map (·.tasks)).getD #[]
    let now ← nowMs
    let cmdStart := now
    if now ≥ mem.2 + 20 then mem := (← memoryNow, now)
    meter.base.set <| some <| match outs[liveFrom]?.bind (·.fresh?) with
      | some f => f.mem0
      | none => mem.1
    let beginPos := pstate.pos
    let scope := st.scopes.head!
    if let some why ← unsupported? scope.opts then
      unless ← waitUnlessStopped settled stopped e.cancelWaitMs do
        return ← e.gaveUp settled outs stats meter
      return .done { out := "", code := 0, stats, decline? := some why }
    let pmctx : Parser.ParserModuleContext := {
      env := st.env, options := scope.opts, currNamespace := scope.currNamespace
      openDecls := scope.openDecls }
    let (stx, pstate', pmsgs) := Parser.parseCommand ictx pmctx pstate .empty
    pstate := pstate'
    let cacheable := pmsgs.unreported.isEmpty && !stx.hasMissing
    -- a command with a parse error is identified by everything the parser consumed
    let tail := if cacheable then (stx.getTailPos?.getD pstate'.pos) else pstate'.pos
    let text := substr contents beginPos tail
    let trail := substr contents tail pstate'.pos
    let pos := ictx.fileMap.toPosition beginPos
    let cls := classifyIn scope.opts stx
    -- a command that may read proofs: what it prints and adds hold for exactly these proofs
    let sensitive := cls matches .full && !proofBlindKind stx
    let incl ← includedFiles fileName stx
    let text := if incl.isEmpty then text else text ++ "\x00incl:" ++ incl
    let (sig', full') := match cls with
      | .noEnv | .printAx | .inspect => (sig, full)
      | .full => if sensitive then ((sig.mix full.toHex).mix text, full.mix text) else (sig.mix text, full.mix text)
      | .thm a b => (sig.mix (substr contents beginPos a ++ "\x00" ++ substr contents b tail ++ incl), full.mix text)
    let first := unclaimed && decidesOnce scope.opts stx
    if first then unclaimed := false
    -- `panic!` puts the line it is used at into the term (`elabPanic`): what such a command adds, and
    -- what it prints, holds at that line only. A macro of the file or a library that expands to `panic!` is
    -- not seen here.
    let baked := bakesPosition stx
    let sig' := if (baked || readsRanges) && (cls matches .full | .thm ..) then sig'.mix s!"@{pos.line}" else sig'
    let loose' := if memoNeutralDecl stx then loose else match cls with
      | .noEnv | .printAx | .inspect => loose
      | .full => if sensitive then (loose.mix full.toHex).mix text else loose.mix text
      | .thm a b => loose.mix (substr contents beginPos a ++ "\x00" ++ substr contents b tail ++ incl)
    let loose' := if (baked || readsRanges) && loose' != loose then loose'.mix s!"@{pos.line}" else loose'
    let atLine (k : Hash) := if baked then k.mix s!"@{pos.line}" else k
    let base := sig.mix s!"{countersKey st}|{pos.column}{if first then "|first" else ""}"
    let key := atLine <| if sensitive then (base.mix full.toHex).mix text else match cls with
      | .inspect => (base.mix full.toHex).mix text
      | _ => base.mix text
    let nbase := sig.mix s!"neutral|{st.ngen.namePrefix}|{st.auxDeclNGen.namePrefix}|{st.auxDeclNGen.parentIdxs}|{pos.column}{if first then "|first" else ""}"
    let nkey := atLine <| if sensitive then (nbase.mix full.toHex).mix text else match cls with
      | .inspect => (nbase.mix full.toHex).mix text
      | _ => nbase.mix text
    stats := { stats with cmds := stats.cmds + 1 }
    if cls matches .inspect || sensitive then
      unless exact do
        -- the exact pass replays what this pass elaborated
        unless ← waitUnlessStopped settled stopped e.cancelWaitMs do
          return ← e.gaveUp settled outs stats meter
        return .needExact
    -- stored result?
    let mut hit? : Option CmdResult := none
    -- after a neutral replay: the counters after the command, shifted to the ones before it here
    let mut shifted? : Option Counters := none
    if cacheable && !(cls matches .printAx) && !(← idx.elaborate stx) then
      if let some store := e.store then
        if let some r ← store.get? key then
          if r.text == text && r.absLine.all (· == pos.line) && r.trail.all (· == trail) then
            hit? := some r
        if hit?.isNone && e.neutral && !neutralKind stx then
          stats := { stats with neutralRefusedKind := stats.neutralRefusedKind + 1 }
        else if hit?.isNone && e.neutral then
          match ← store.get? nkey with
          | some r =>
            match r.text == text, r.pre, r.post, r.notNeutral with
            | true, _, _, some _ => stats := { stats with neutralRefusedCounter := stats.neutralRefusedCounter + 1 }
            | true, some p0, some p1, none =>
              -- a message above the command keeps its absolute line: it is not shifted with the command
              if r.absLine.any (· != pos.line) then
                stats := { stats with neutralRefusedAbsLine := stats.neutralRefusedAbsLine + 1 }
              else if !r.trail.all (· == trail) then
                stats := { stats with neutralRefusedTrail := stats.neutralRefusedTrail + 1 }
              else
                hit? := some r
                shifted? := some { ngenIdx := st.ngen.idx + (p1.ngenIdx - p0.ngenIdx)
                                   auxIdx := st.auxDeclNGen.idx + (p1.auxIdx - p0.auxIdx) }
            | _, _, _, _ => stats := { stats with neutralMisses := stats.neutralMisses + 1 }
          | none => stats := { stats with neutralMisses := stats.neutralMisses + 1 }
    -- state after the command, without elaboration when possible
    let mut next? : Option Command.State := none
    let mut nextExact := exact
    let mut nextOwned := owned
    if let some r := hit? then
      if let some post := r.post then
        let here := shifted?.getD post
        match cls with
        | .noEnv | .inspect | .printAx => next? := some (here.apply st)
        | _ =>
          let skey := sig'.mix s!"{post.ngenIdx}:{post.auxIdx}"
          if let some en := (← e.states.get)[skey]? then
            let enExact := en.exact && en.full == full'
            if enExact || !strict then
              en.used.set meter.seq
              -- the state's environment holds the declaration ranges of the line it was made at
              next? := some (if shifted?.isSome then here.apply en.state else en.state)
              nextExact := exact && enExact
              nextOwned := false
              stats := { stats with stateHits := stats.stateHits + 1 }
    let envBefore := st.env
    match hit?, next? with
    | some r, some s =>
      outs := outs.push { line := pos.line, stored? := some r.msgs, begin := beginPos, stop := tail
                          ms := (← nowMs) - cmdStart }
      unless cls matches .noEnv | .inspect do
        factSrc := factSrc.push (.stored (if shifted?.isSome then nkey else key))
      idx.replayed stx
      st := s
      exact := nextExact
      owned := nextOwned
      stats := { stats with replayed := stats.replayed + 1 }
      if shifted?.isSome then stats := { stats with neutralReplays := stats.neutralReplays + 1 }
    | _, _ =>
      let ts ← nowMs
      let gen ← IO.stdGenRef.get
      unless owned do
        st := { st with env := own st.env }
        owned := true
      if let some c := dcell? then st := { st with env := DeclCache.withCtx st.env c }
      -- also over a kept state of another check or pass
      if TacticMemo.active then
        st := { st with env := ← TacticMemo.withCheck st.env meter.seq memo.1 memo.2 sig.toHex loose.toHex memoFps? }
      let pre := st
      let leak0 ← e.leaked
      if first then firstCommands.modify (·.push (addrOf ictx.fileMap, beginPos))
      let indexOk? ← idx.beforeCommand stx stopped
      if indexOk?.isNone then
        cancelled := true
        break
      let spec? ← if spec && decideSpecShape stx && specOptionsOk scope.opts then
          some <$> specState st ictx.fileMap beginPos tail
        else pure none
      -- Interpret only for this command: from here until everything it started has ended. The tasks of
      -- the commands before are let finish first, so that they run as they were started.
      let keyHex := key.toHex
      let interpThis := nat.mode == 1 && (nat.interp.contains keyHex || namesAny text e.nativeWords)
      -- measuring: one command at a time, so that the check's heartbeats in between are this command's
      let alone := interpThis || (nat.mode != 0 && e.nativeShadow)
      if alone then
        unless ← waitUnlessStopped ended stopped e.cancelWaitMs do
          return ← e.gaveUp settled outs stats meter
      let natTok ← if interpThis then Native.interpEnter else pure 0
      let leaveInterp : BaseIO Unit := if interpThis then Native.interpLeave natTok else pure ()
      let hb0 ← if nat.mode != 0 then Native.checkHb nat.token else pure 0
      let reads0 ← if nat.mode != 0 then Native.checkReads nat.token else pure 0
      let seq0 ← if nat.mode != 0 then Native.checkSeq nat.token else pure 0
      let natCmd ← if nat.mode != 0 then Native.cmdBegin nat.token else pure 0
      let s ← try doElab ictx stx cmds ((spec?.map (·.1)).getD st) beginPos cancelTk
        catch ex => leaveInterp; throw ex
      let natOwn ← if nat.mode != 0 then Native.cmdEnd else pure 0
      let hb1 ← if nat.mode != 0 then Native.checkHb nat.token else pure 0
      let s := if spec?.isSome then specRestore st s else s
      for m in s.messages.unreported do
        if (exitCodeOf (← m.data.toString)).isSome then exited := true
      if spec?.isSome then stats := { stats with specDecides := stats.specDecides + 1 }
      running.modify (· ++ s.snapshotTasks)
      -- the callback may have read `running` just before
      if (← aborted.get) || (← cancelTk.isSet) then
        cancelled := true
        for t in s.snapshotTasks do t.cancelRec
        leaveInterp
        break
      let optsAfter := s.scopes.head!.opts
      if let some why ← unsupported? optsAfter then
        leaveInterp
        unless ← waitUnlessStopped settled stopped e.cancelWaitMs do
          return ← e.gaveUp settled outs stats meter
        return .done { out := "", code := 0, stats, decline? := some why }
      -- the info trees are printed with positions in the file: such a result is not stored
      let traceInfo := checkTraceOption (← inheritedTraceOptions.get) optsAfter `Elab.info
      let post : Option Counters :=
        if s.ngen.namePrefix == pre.ngen.namePrefix && s.auxDeclNGen.namePrefix == pre.auxDeclNGen.namePrefix
            && s.auxDeclNGen.parentIdxs == pre.auxDeclNGen.parentIdxs then
          some (Counters.ofState s)
        else none
      if hit?.isSome then stats := { stats with reelab := stats.reelab + 1 }
      else stats := { stats with elaborated := stats.elaborated + 1 }
      let changesEnv := cls matches .full | .thm ..
      let fresh : Fresh := {
        key? := if cacheable && !(cls matches .printAx) && !traceInfo then some key else none
        nkey? := if e.neutral && cacheable && !(cls matches .printAx) && !traceInfo then some nkey else none
        pre := Counters.ofState pre, auxPrefix := pre.auxDeclNGen.namePrefix
        text, trail, tailPos := ictx.fileMap.toPosition tail
        parseMsgs := pmsgs, syncMsgs := s.messages, tasks := s.snapshotTasks, post, startMs := ts
        readyMs := ← nowMs
        envs? := if changesEnv then some (pre.env, s.env) else none
        info? := if traceInfo then some (s.infoState.substituteLazy, fileName, pos) else none
        gen0 := (gen.s1, gen.s2), mem0 := mem.1, spec? := spec?.map fun (_, slot) => (slot, scope.opts) }
      let nat? : Option NatCmd := if nat.mode == 0 then none else some {
        token := nat.token, hb0, hb1, own := natOwn.toNat, seq0, cmd := natCmd, reads0
        limit := natLimit scope.opts optsAfter text
        interp := interpThis || nat.mode == 2, key := keyHex, found := natFound, hbMax := natHbMax
        prev := natJudged, file := fileName, line := pos.line
        again := nat.interp.contains keyHex, log := nat.again }
      let (done, upTo, ownEnd) ← e.finish fresh pos.line leak0 regs0 ended cancelTk aborted specFailed
        ((indexOk?.map (· s)).getD (pure (.pure true))) nat?
      ended := upTo
      natJudged := done.map (sync := true) fun _ => ()
      if alone then
        let fin ← waitUnlessStopped done stopped e.cancelWaitMs
        leaveInterp
        unless fin do return ← e.gaveUp settled outs stats meter
      let how := if hit?.isSome then "reelaborated" else "elaborated"
      let mut out : CmdOut :=
        { line := pos.line, fresh? := some { fresh with done, ownEnd }, begin := beginPos, stop := tail, how }
      if (cls matches .printAx) && !exact then
        -- Lean's own run above gave the state; its answer may come from older proofs, so answer from facts
        for i in [factsLoaded:factSrc.size] do
          match factSrc[i]! with
          | .stored k =>
            let txt? ← match e.store with
              | some store => store.getFacts? k
              | none => pure none
            let some txt := txt? | do
              unless ← waitUnlessStopped settled stopped e.cancelWaitMs do
                return ← e.gaveUp settled outs stats meter
              return .needExact
            facts := decFacts txt facts
          | .fresh j =>
            if let some (a, b) := (outs[j]?.bind (·.fresh?)).bind (·.envs?) then
              for (n, isAx, deps) in newFacts a b do facts := facts.insert n (isAx, deps)
        factsLoaded := factSrc.size
        let s2 ← doElabWith ictx (withRef stx <| printAxiomsWithFacts facts stx) pre beginPos cancelTk
        let mut msgs := #[]
        for m in s2.messages.unreported do msgs := msgs.push (← m.serialize)
        out := { line := pos.line, ready? := some msgs, begin := beginPos, stop := tail, how
                 ms := (← nowMs) - cmdStart }
        stats := { stats with axFacts := stats.axFacts + 1 }
      if changesEnv then factSrc := factSrc.push (.fresh outs.size)
      outs := outs.push out
      match cls with
      | .noEnv | .inspect | .printAx =>
        -- the state is untouched apart from the counters
        st := match post with
          | some c => c.apply pre
          | none => { pre with ngen := s.ngen, auxDeclNGen := s.auxDeclNGen }
      | _ =>
        st := slim s
      -- A state is published once every command it rests on is complete: a cancelled check must not leave
      -- environments with aborted proofs behind.
      let entry? : Option (Hash × Command.State × Hash) := match cls, post with
        | .full, some post | .thm .., some post =>
          some (sig'.mix s!"{post.ngenIdx}:{post.auxIdx}", st, full')
        | _, _ => none
      let states := e.states
      let used ← IO.mkRef meter.seq
      let kept := meter.states
      settled ← BaseIO.bindTask settled fun prevOk => BaseIO.mapTask (t := done) fun (_, ok, bytes, _) => do
        if prevOk && ok then
          if let some (skey, state, full) := entry? then
            states.modify (·.insert skey { state, full, exact, bytes, used })
            kept.set ((← kept.get) + bytes)
        return prevOk && ok
    sig := sig'
    full := full'
    -- what a command of the chain adds can unfold plain definitions above it (an instance, a simp lemma):
    -- their contents, through `TacticMemo.addedFp`
    loose ← if loose' != loose && TacticMemo.memoOn then
        pure (loose'.mix (toString (← TacticMemo.addedFp envBefore st.env)))
      else pure loose'
    cmds := cmds.push stx
    if Parser.isTerminalCommand stx then break
    if exited then break
  -- report in file order
  for o in outs do
    if let some msgs := o.stored? then
      for m in msgs do rep := rep.add (absMsg fileName o.line m)
    else if let some msgs := o.ready? then
      for m in msgs do rep := rep.add m
    else if let some f := o.fresh? then
      meter.base.set (some f.mem0)
      unless ← waitUnlessStopped f.done stopped e.cancelWaitMs do
        running.set #[]
        return ← e.gaveUp settled outs stats meter
      for m in f.done.get.1 do rep := rep.add m
    if rep.exit?.isSome then break
  if rep.exit?.isSome then
    -- `lean` ends here: what still runs is of no use
    for t in (← running.get) do t.cancelRec
    running.set #[]
    unless (← natFound.get).isEmpty do return .needInterp (← natFound.get)
    return .done { out := rep.out, code := rep.code, stats := { stats with stateBytes := ← meter.states.get } }
  unless ← waitUnlessStopped settled stopped e.cancelWaitMs do
    return ← e.gaveUp settled outs stats meter
  running.set #[]
  stats := { stats with stateBytes := ← meter.states.get, top := topCommands contents outs
                        nativeHbMax := ← natHbMax.get }
  -- also when the token was set after the last command had started: its tasks may have been interrupted
  if cancelled || (← aborted.get) || (← cancelTk.isSet) then
    return .done { out := rep.out, code := 130, stats }
  unless (← natFound.get).isEmpty do return .needInterp (← natFound.get)
  if (← linterCounts) != linters0 then
    return .lintersGrew (← lintersSince (linters0.1, linters0.2))
  if ← specFailed.get then
    return .specRerun
  return .done { out := rep.out, code := rep.code, stats }

/-- Lets go of kept states until the rest fit `budget` bytes, whole checks at a time, the one used longest
ago first. The states that a running check made or used stay. Returns the bytes let go. -/
def Engine.trimStates (e : Engine) (budget : Nat) : BaseIO Nat := do
  let m ← e.states.get
  let mut total := 0
  let mut all : Array (Nat × Nat × Hash) := #[]
  for (k, en) in m do
    total := total + en.bytes
    all := all.push (← en.used.get, en.bytes, k)
  if total ≤ budget && all.size ≤ e.maxStates then return 0
  let inUse := (← e.meters.get).foldl (fun n m => min n m.seq) ((← e.checks.get) + 1)
  -- below the budget, so that not every check has to trim
  let (bytes, count) := (budget / 5 * 4, e.maxStates / 5 * 4)
  let byUse := all.qsort (·.1 < ·.1)
  let mut drop : Array Hash := #[]
  let mut freed := 0
  let mut i := 0
  while i < byUse.size && (total - freed > bytes || byUse.size - i > count) do
    let check := byUse[i]!.1
    if check ≥ inUse then break
    while i < byUse.size && byUse[i]!.1 == check do
      freed := freed + byUse[i]!.2.1
      drop := drop.push byUse[i]!.2.2
      i := i + 1
  e.states.modify fun m => drop.foldl (·.erase ·) m
  return freed

/-- Lets go of every header state that no running check runs on, with its library-search index set
(`Image.release`, which keeps a state handed out in the last second and never unmaps a module file
here). The memory goes when the last reference does: a check that has just found a header but not yet
registered its meter holds its own reference. Call after `trimStates`, whose file states refer to their
header's environment. Returns the estimate of the bytes of the header states let go. -/
def Engine.releaseHeaders (e : Engine) : BaseIO Nat := do
  let inUse : Std.HashSet String := (← e.meters.get).foldl (fun s m => s.insert m.ident) {}
  -- keyed by identity plus `-D` options (`Engine.check`); in use by identity
  e.headers.modify fun m => m.filter fun _ en => inUse.contains en.ident
  let kept ← e.headers.get
  e.fronts.modify fun m => m.filter fun _ k => kept.contains k
  -- no grace: nothing is unmapped, and a check that holds a released state keeps it alive
  match ← (Image.release (inUse.fold (·.push ·) #[]) 0 (graceMs := 0)).toBaseIO with
  | .ok st => return st.freedBytes
  | .error _ => return 0

/-- What the engine's process-wide references hold, by entry count and, where the engine has one, an
estimate in bytes (`StateEntry.bytes`, `Held.bytes`, index entries; all of them undercount: see
`bytesOf` and `hold`); with Lean's own registries that interpreted initializers add to. An interpreted
closure that such a registry keeps (an attribute's handler, a linter, an extension's functions) holds
the environment the initializer ran in: those stay for the life of the process. Reads sizes only. -/
def Engine.census (e : Engine) : BaseIO Json := do
  let states ← e.states.get
  let stateBytes : Nat := states.fold (fun n _ en => n + en.bytes) 0
  let reg : BaseIO (List (String × Json)) := do
    let r ← (do
      return [("persistent_env_extensions", toJson (← persistentEnvExtensionsRef.get).size),
        ("attributes", toJson (← getBuiltinAttributeNames).length),
        ("linters", toJson ((← Command.lintersRef.get).size + (← Command.moduleLintersRef.get).size)),
        ("options", toJson (← getOptionDecls).size)] : IO _).toBaseIO
    return r.toOption.getD []
  return Json.mkObj ([
    ("states", Json.mkObj [("count", states.size), ("bytes", stateBytes)]),
    ("headers", (← e.headers.get).size), ("fronts", (← e.fronts.get).size),
    ("loading", (← e.loading.get).size), ("foreign", (← e.foreign.get).size),
    ("native_class", (← e.nativeClass.get).size), ("checks_running", (← e.meters.get).size),
    ("dep_files", (← e.deps.files.get).size), ("dep_statics", (← e.deps.statics.get).size),
    ("spec_slots", (← specSlots.get).size), ("first_commands", (← firstCommands.get).size),
    ("isolated_once", (← isolatedOnce.get).size),
    ("tactic_memo", Json.mkObj [("entries", (← TacticMemo.entryCount)), ("bytes", (← TacticMemo.entryBytes))])]
    ++ (← Image.census) ++ (← reg))

/-- The last release (`Engine.releaseCounted`), for the status and the host's log. -/
initialize lastReleaseRef : IO.Ref Json ← IO.mkRef Json.null

/-- `act`, a release, with the census before and after it and the allocator's live bytes around it
(`Image.allocLive`, lr-alloc only: the bytes the release freed on this thread, as the last reference went;
blocks of released states that some other reference keeps stay live). Returns what `act` returns. -/
def Engine.releaseCounted (e : Engine) (act : BaseIO Nat) : BaseIO Nat := do
  let t0 ← IO.monoMsNow
  let before ← e.census
  let a0 ← Image.allocLive
  let freed ← act
  let a1 ← Image.allocLive
  let after ← e.census
  let alloc : List (String × Json) := match a0, a1 with
    | some (l0, ab0, lg0, _), some (l1, ab1, lg1, _) =>
      [("alloc_live_before", toJson l0), ("alloc_live_after", toJson l1),
       ("alloc_abandoned_live_before", toJson ab0), ("alloc_abandoned_live_after", toJson ab1),
       ("alloc_large_live_before", toJson lg0), ("alloc_large_live_after", toJson lg1)]
    | _, _ => []
  lastReleaseRef.set <| Json.mkObj ([("estimate_freed", toJson freed),
    ("ms", toJson ((← IO.monoMsNow) - t0)), ("before", before), ("after", after)] ++ alloc)
  return freed

/-- Lets go of every kept state and header state that no running check uses and gives the freed memory
back to the system. A later check of a file whose states are gone elaborates it again up to its first new
command, and imports its header again. Returns the bytes let go (`StateEntry.bytes`, `Held.bytes`). -/
def Engine.releaseMemory (e : Engine) : BaseIO Nat := do
  let freed ← e.releaseCounted do
    let freed ← e.trimStates 0
    return freed + (← e.releaseHeaders)
  sweepHeapsNow
  return freed

/-- An estimate of the memory the running check with the cancel token `tk` holds: the states it has added
(`StateEntry.bytes`) and what the process has grown by since the oldest of its commands that still runs was
started. The growth of everything else that ran meanwhile is in it: among checks that run at the same time
the figure is largest for the one that has been in one command longest while the process grew. A check that
is loading its imports, or is not running, has 0. Does not wait for a check's thread. -/
def Engine.checkMemory (e : Engine) (tk : IO.CancelToken) : BaseIO Nat := do
  let some m := (← e.meters.get).find? fun (m : Meter) => unsafe ptrAddrUnsafe m.tk == ptrAddrUnsafe tk
    | return 0
  let states ← m.states.get
  let some base ← m.base.get | return states
  -- natural numbers: a process that has shrunk since `base`, or a source that failed (0), gives 0 growth
  return (← memoryNow) - base + states

/-- The engine's figures for the host's status report, as JSON. -/
def Engine.status (e : Engine) : BaseIO String := do
  let states ← e.states.get
  let stateBytes : Nat := states.fold (fun n _ en => n + en.bytes) 0
  let sc ← specCounts.get
  return (Json.mkObj [
    ("memory_bytes", ← memoryNow),
    ("index_bytes", ← Image.indexBytes),
    ("states", states.size),
    ("state_bytes", stateBytes),
    ("checks_running", (← e.meters.get).size),
    ("header_loads", (← e.loading.get).size),
    ("index_sets_queued", (← Image.indexSetsPending).1),
    ("index_sets_building", (← Image.indexSetsPending).2),
    ("stuck_commands", ← e.stuck.get),
    ("tactic_memo", ← TacticMemo.status),
    ("decide_spec", Json.mkObj [("matched", sc.1), ("kernel_after", sc.2.1), ("refused", sc.2.2)]),
    ("native", ← Native.status), ("census", ← e.census), ("last_release", ← lastReleaseRef.get)]).compress

/-- Reads every process-wide reference of the engine and of `Image`: see `Image.probeShared`. -/
def Engine.probeShared (e : Engine) : BaseIO Unit := do
  discard e.headers.get; discard e.fronts.get; discard e.loading.get; discard e.foreign.get
  discard e.states.get; discard e.checks.get; discard e.meters.get; discard e.stuck.get
  discard firstCommands.get; discard onceSeq.get; discard isolatedOnce.get; discard linterWrappers.get
  discard moduleLinterWrappers.get; discard sweeping.get; discard hostMemoryRef.get; discard specSlots.get
  discard specCounts.get
  -- Lean's own that a check reads between commands
  discard searchPathRef.get; discard IO.stdGenRef.get; discard Command.lintersRef.get
  discard Command.moduleLintersRef.get
  Image.probeShared

/-- The host has given up on the check with the cancel token `tk`: its thread was stopped by force and
never leaves `Engine.check`. The check no longer counts as running, so the states it used can go. -/
def Engine.forget (e : Engine) (tk : IO.CancelToken) : BaseIO Unit := do
  e.meters.modify (·.filter fun (m : Meter) => unsafe ptrAddrUnsafe m.tk != ptrAddrUnsafe tk)
  discard <| (Image.forgetIndexUses (unsafe ptrAddrUnsafe tk)).toBaseIO

private def Engine.foreignFor (e : Engine) (entry : HeaderEntry) (ran : Nat) : IO Foreign := do
  if ran == 0 then return {}
  if let some f := (← e.foreign.get)[entry.ident]? then
    if f.ran == ran then return f
  let f ← foreignOf entry.state.env ran
  e.foreign.modify (·.insert entry.ident f)
  return f

private def Foreign.decline? (f : Foreign) (strict : Bool) (contents : String) : Option String :=
  if strict && f.inits > 0 then
    some s!"initializers of {f.inits} modules that this header does not import have run in this process"
  else (mentions contents f.names).map fun n =>
    s!"the file contains '{n}', and this process holds attributes or options of modules it does not import"

/-! ## Isolated checks

A check that rests on nothing another check made: an environment imported for it alone
(`Image.isolatedHeader`: no state kept by the engine or by `Image`, no derived header, no image), Lean's own
command loop (`Language.Lean.processCommands`, what `lean FILE` runs after the header), no stored results,
no kept states, no `decide` beside the kernel, nothing written to the store. The mapped module files are
shared: they hold the files' bytes and nothing writes to them. What stays process-wide is what Lean
itself keeps process-wide; the parts a file can see are dealt with here:

* attributes and options that initializers of modules outside the imports registered: the attributes are
  taken out of the check's environment, and `set_option` of such an option fails as stock fails;
* linters such initializers registered: run only for the checks that import them (`gate`); one registered
  while the check runs gives a second run, and then a run in the import turn, where nothing registers;
* the library-search indexes: a check whose text can reach them holds them alone, from empty references,
  and builds its own as stock does (`Image.textUsesIndexes`);
* the process's stdout: a check during which something writes there is run once more, then given up. -/

/-- Whether `set_option` of `n` must fail in a file whose environment is `env`, as in a process that never
ran the initializer that registered `n`. -/
private def foreignOption (env : Environment) (n : Name) : BaseIO Bool := do
  if builtinOptions.contains n then return false
  let .ok (decls : OptionDecls) ← getOptionDecls.toBaseIO | return false
  return match decls.find? n with
    | some d => !imported env d.declName
    | none => false

/-- What `Lean.Elab.elabSetOption` throws for an option it does not know. -/
private def rejectForeignOption [Monad m] [MonadEnv m] [MonadRef m] [MonadError m] [MonadLiftT BaseIO m]
    (id : Syntax) : m Unit := do
  let n := id.getId.eraseMacroScopes
  if ← (foreignOption (← getEnv) n : BaseIO Bool) then
    throw (Exception.error (← getRef) (toString (IO.userError s!"Unknown option `{n}`")))

/-- `env` without the attributes registered by initializers of modules it does not import, and with
`set_option` elaborators that reject such options. -/
private def isolateRegistrations (env : Environment) : IO Environment := do
  let mut hide := #[]
  for a in (← getBuiltinAttributeNames) do
    unless builtinAttrs.contains a do
      -- as in `foreignOf`: an isolated `import Mathlib` check must keep `mono`, as stock does
      unless imported env (← getBuiltinAttributeImpl a).ref
          || (← Image.attributeRegisteredWithin a fun m => (env.getModuleIdx? m).isSome) do
        hide := hide.push a
  let env := attributeExtension.modifyState env fun st => { st with map := hide.foldl (·.erase ·) st.map }
  let only {γ} (attr : KeyedDeclsAttribute γ) (env : Environment) (key declName : Name) (value : γ) :
      Environment :=
    attr.ext.modifyState env fun st =>
      { st with table := st.table.insert key [{ key, declName, value, isBuiltin := true }] }
  let env := only Command.commandElabAttribute env ``Lean.Parser.Command.set_option
    ``Lean.Elab.Command.elabSetOption fun stx => do
      rejectForeignOption stx[1]
      Command.elabSetOption stx
  let env := only Term.termElabAttribute env ``Lean.Parser.Term.set_option
    ``Lean.Elab.Term.elabSetOption fun stx ty? => do
      rejectForeignOption stx[1]
      Term.elabSetOption stx ty?
  let env := only Tactic.tacticElabAttribute env ``Lean.Parser.Tactic.set_option
    ``Lean.Elab.Tactic.elabSetOption fun stx => do
      rejectForeignOption stx[1]
      Tactic.elabSetOption stx
  return env

/-- The messages of a snapshot tree in the order `lean` reports them (`SnapshotTree.runAndReport`).
`none`: the check was cancelled and a task did not end within `graceMs`. -/
private partial def reportTree (rep : Reporter) (tree : Language.SnapshotTree) (stopped : Task Unit)
    (graceMs : Nat) : BaseIO (Option Reporter) := do
  let mut rep := rep
  let msgs ← tree.element.diagnostics.msgLog.unreported.toArray.mapM (·.serialize)
  -- a snapshot that exits: `lean` has printed nothing of it (see `freshMsgs`)
  if let some m := msgs.find? (exitCodeOf ·.data |>.isSome) then return some (rep.add m)
  for m in msgs do rep := rep.add m
  if rep.stopped then return some rep
  for c in tree.children do
    unless ← waitUnlessStopped c.task stopped graceMs do return none
    let some r ← reportTree rep c.task.get stopped graceMs | return none
    rep := r
    if rep.stopped then return some rep
  return some rep

/-- One run of Lean's command loop over the file from the header state `st`. `none`: cancelled, with
tasks still running. -/
private def Engine.runCommands (e : Engine) (ictx : Parser.InputContext) (pstate0 : Parser.ModuleParserState)
    (st : Command.State) (rep0 : Reporter) (cancelTk : IO.CancelToken) : IO (Option Reporter) := do
  IO.stdGenRef.set mkStdGen
  let claimed ← IO.mkRef false
  let addr := addrOf ictx.fileMap
  isolatedOnce.modify (·.push (addr, claimed))
  try
    let t ← Language.Lean.processCommands ictx pstate0 st
    let root : Language.SnapshotTask Language.SnapshotTree :=
      { stx? := none, cancelTk? := none, task := t.map (sync := true) Language.toSnapshotTree }
    let stop ← IO.Promise.new (α := Unit)
    cancelTk.onSet do
      root.cancelRec
      stop.resolve ()
    let stopped : Task Unit := stop.result?.map (sync := true) fun _ => ()
    let r ← reportTree rep0 ⟨{ diagnostics := .empty }, #[root]⟩ stopped e.cancelWaitMs
    -- `lean` exits when it reaches `maxErrors`: what still runs is of no use
    if r.any (·.stopped) then root.cancelRec
    return r
  finally
    isolatedOnce.modify (·.filter (·.1 != addr))

/-! ## Process-wide state of imported user modules

`initialize r : IO.Ref α ← …` in an imported module makes one reference for the whole process: in `lean`
that is one file, here it is every check, so what one check leaves there another one sees. The packages
named in `reviewedRoots` were read for it: their references are registries that their own initializers
fill, caches keyed by what they hold, or state of linters that are off by default or handled here
(`onceLinters`). For any other module, an import set with such state is checked isolated (no stored
result, no kept state, nothing kept by the server: `Stats.processState`), after each reference of type
`IO.Ref`/`ST.Ref` is given the value its initializer makes again. State of another kind (a mutex, a
structure holding a reference) cannot be reset: such a check is answered with an internal error. Two such
checks of the same module that run at the same time still share the reference. -/

private def reviewedRoots : List Name :=
  [`Init, `Std, `Lean, `Lake, `Mathlib, `Batteries, `Aesop, `Qq, `Plausible, `ProofWidgets, `LeanSearchClient,
   `ImportGraph, `FormalConjectures, `FormalConjecturesUtil, `FormalConjecturesForMathlib]

private def mutableConsts : List Name :=
  [`ST.Ref, `IO.Ref, `Std.Mutex, `Std.BaseMutex, `Std.RecursiveMutex, `Std.SharedMutex, `Std.Condvar,
   `IO.Mutex, `IO.Promise, `IO.Channel, `Std.Channel, `Std.CloseableChannel, `IO.CancelToken, `IO.Ref.mk]

private def mentionsMutable (env : Environment) (ty : Expr) : Bool :=
  let direct (e : Expr) := e.getUsedConstants.any mutableConsts.contains
  direct ty || match ty.getAppFn.constName? with
    | some n => match getStructureInfo? env n with
      | some _ => match env.find? (n ++ `mk) with
        | some ci => direct ci.type
        | none => true
      | none => false
    | none => false

/-- The `[init]` declarations of imported modules outside `reviewedRoots` that hold mutable state: the
declaration, its initializer, and whether it is a plain reference that can be reset. -/
def userInitState (env : Environment) : Array (Name × Name × Bool) := Id.run do
  let mut out := #[]
  for h : i in [0:env.header.moduleNames.size] do
    let m := env.header.moduleNames[i]
    if reviewedRoots.contains m.getRoot then continue
    let es := regularInitAttr.ext.getModuleEntries env i
    let es := es ++ (regularInitAttr.ext.getModuleIREntries env i).filter (!es.contains ·)
    for (decl, initDecl) in es do
      if initDecl.isAnonymous then continue
      let some ci := env.find? decl | continue
      if mentionsMutable env ci.type then
        let head := ci.type.getAppFn.constName?
        out := out.push (decl, initDecl, head == some `IO.Ref || head == some `ST.Ref)
  return out

private unsafe def resetUserStateUnsafe (env : Environment) (opts : Options) (refs : Array (Name × Name × Bool)) :
    IO Unit := do
  for (decl, initDecl, _) in refs do
    let mk ← IO.ofExcept (env.evalConst (IO NonScalar) opts initDecl (checkMeta := false))
    let fresh : IO.Ref NonScalar := unsafeCast (← mk)
    let cur : IO.Ref NonScalar := unsafeCast (← IO.ofExcept (env.evalConst NonScalar opts decl (checkMeta := false)))
    cur.set (← fresh.get)

@[implemented_by resetUserStateUnsafe]
private opaque resetUserState (env : Environment) (opts : Options) (refs : Array (Name × Name × Bool)) : IO Unit

/-- `userInitState` per header identity. -/
initialize userStateByHeader : IO.Ref (Std.HashMap String Bool) ← IO.mkRef {}

/-! ## Module compiles

`lean FILE -o M.olean -i M.ilean -c M.c --setup M.setup.json --json`, what `lake build` runs for each module
(`Lake.compileLeanModule`). After the header the file goes through Lean's own command loop from the
imported environment, as `Lean.Elab.runFrontend` does, with none of the engine's reuse (no kept states, no
declaration cache, no tactic memo, no `decide` beside the kernel): what is written is what `lean` writes.
The files are written to a directory of the check's own and sent back in the answer (`compileEnvelope`);
the client puts them where the command line says. -/

/-- What a module compile writes, from the command line and its `--setup` file. -/
structure CompileSpec where
  olean  : Bool := false
  ilean  : Bool := false
  c      : Bool := false
  json   : Bool := false
  setup? : Option ModuleSetup := none
  deriving Inhabited

/-- The request's `leanfast.compile` value: `{"o":B,"i":B,"c":B,"json":B,"setup":SETUP|null}`. -/
def CompileSpec.parse (s : String) : Except String CompileSpec := do
  let j ← Json.parse s
  let b (k : String) : Bool := (j.getObjValAs? Bool k).toOption.getD false
  let setup? ← match j.getObjVal? "setup" with
    | .ok .null | .error _ => pure none
    | .ok v => some <$> fromJson? (α := ModuleSetup) v
  return { olean := b "o", ilean := b "i", c := b "c", json := b "json", setup? }

/-- The option that carries a `CompileSpec` from the client (`-Dleanfast.compile=JSON`). -/
def compileOption : Name := `leanfast.compile

/-- The answer of a module compile: `LFMOD1\n`, then sections of a u16 name length, the name, a u64 length
and the bytes, little-endian. "stdout" first; the others are suffixes of the `-o`/`-i`/`-c` files
(".olean", ".olean.server", ".olean.private", ".ir", ".ir.sig", ".ilean", ".c"). -/
def compileEnvelope (sections : Array (String × ByteArray)) : ByteArray := Id.run do
  let mut out := "LFMOD1\n".toUTF8
  let le (n : Nat) (k : Nat) (b : ByteArray) : ByteArray := Id.run do
    let mut b := b
    for i in [0:k] do b := b.push (n >>> (8 * i)).toUInt8
    return b
  for (name, data) in sections do
    let nb := name.toUTF8
    out := le nb.size 2 out ++ nb
    out := le data.size 8 out ++ data
  return out

/-- `writeModule`'s synchronous callbacks use this environment's frequency maps, owned by the calling
thread (lean/discrhook.c). Export must not read the index set held by another check or charge its use. -/
@[extern "lf_ix_export_begin"] private opaque beginCompileExport
    (ext : @& PersistentEnvExtension (NameMap Nat) Empty (Array (Array (NameMap Nat))))
    (env : @& Environment) (importedRef localRef : @& IO.Ref (Option (NameMap Nat))) : BaseIO UInt8

@[extern "lf_ix_export_end"] private opaque endCompileExport : BaseIO Unit

/-- The final command state of Lean's command loop (`Language.Lean.waitForFinalCmdState?`). -/
private partial def finalCmdState (s : Language.Lean.CommandParsedSnapshot) : Command.State :=
  match s.nextCmdSnap? with
  | some next => finalCmdState next.get
  | none => s.elabSnap.resultSnap.get.cmdState

/-- `Lean.Elab.collectCommandLints` (private there). -/
private partial def collectLints (t : Language.SnapshotTree) (cmdStx? : Option Syntax)
    (acc : Array (Option Syntax × MessageLog)) : Array (Option Syntax × MessageLog) :=
  let acc := acc.push (cmdStx?, t.element.diagnostics.msgLog)
  t.children.foldl (init := acc) fun acc child => collectLints child.get (child.stx? <|> cmdStx?) acc

/-- The header's info tree as `Language.Lean.process` makes it. -/
private def headerInfoTree (env : Environment) (fileMap : FileMap) (stx : Syntax) : InfoTree :=
  InfoTree.context (.commandCtx { env, fileMap, ngen := { namePrefix := `_import } }) <|
    InfoTree.node (Info.ofCommandInfo { elaborator := `header, stx })
      (stx[2].getArgs.toList.map (fun i =>
        InfoTree.node (Info.ofCommandInfo { elaborator := `import, stx := i }) #[].toPArray')).toPArray'

/-- A module compile from the state right after the header (`st`: main module, package and options set,
header messages in `hmsgs`): Lean's command loop, the messages as `lean` reports them, then, if no error was
reported, the `.olean` parts, the `.ilean` and the C file as `Lean.Elab.runFrontend` and `Lean.shellMain`
write them. -/
def Engine.compileFromCore (e : Engine) (ictx : Parser.InputContext) (pstate0 : Parser.ModuleParserState)
    (hstx : Syntax) (st : Command.State) (hmsgs : MessageLog) (rep0 : Reporter) (cancelTk : IO.CancelToken)
    (spec : CompileSpec) (stats : Stats) (t0 : Nat) : IO CheckOut := do
  let mainModule := st.env.mainModule
  let fileMap := ictx.fileMap
  let htree := headerInfoTree st.env fileMap hstx
  let st := { st with messages := {}, infoState := { enabled := true, trees := #[htree].toPArray' } }
  let mut rep := rep0
  for m in hmsgs.unreported do rep := rep.add (← m.serialize)
  IO.stdGenRef.set mkStdGen
  let claimed ← IO.mkRef false
  let addr := addrOf fileMap
  isolatedOnce.modify (·.push (addr, claimed))
  let (t, r?) ← try
      let t ← Language.Lean.processCommands ictx pstate0 st
      let root : Language.SnapshotTask Language.SnapshotTree :=
        { stx? := none, cancelTk? := none, task := t.map (sync := true) Language.toSnapshotTree }
      let stop ← IO.Promise.new (α := Unit)
      cancelTk.onSet do
        root.cancelRec
        stop.resolve ()
      let stopped : Task Unit := stop.result?.map (sync := true) fun _ => ()
      let r? ← reportTree rep ⟨{ diagnostics := .empty }, #[root]⟩ stopped e.cancelWaitMs
      if r?.any (·.stopped) then root.cancelRec
      pure (t, r?)
    finally
      isolatedOnce.modify (·.filter (·.1 != addr))
  let some r := r? | return { out := "", code := 130, stats }
  if ← cancelTk.isSet then return { out := "", code := 130, stats }
  let mut sections : Array (String × ByteArray) := #[]
  -- `lean` writes nothing when an error was reported, and ends where the file called `IO.Process.exit`
  if r.code == 0 && r.exit?.isNone then
    let cmdState := finalCmdState t.get
    -- padded again: extensions registered while this file was elaborated; empty padding is not exported
    let env ← padExtensions cmdState.env
    let finalOpts := cmdState.scopes[0]!.opts
    let snaps : Language.SnapshotTree :=
      ⟨{ diagnostics := ← Language.Snapshot.Diagnostics.ofMessageLog hmsgs, infoTree? := some htree },
       #[{ stx? := none, cancelTk? := none, task := t.map (sync := true) Language.toSnapshotTree }]⟩
    let dir ← IO.FS.createTempDir
    try
      if spec.olean then
        let env ← Linter.recordLints fileMap env (collectLints snaps none #[])
        let ext : PersistentEnvExtension (NameMap Nat) Empty (Array (Array (NameMap Nat))) :=
          private_const% Lean.LibrarySuggestions.SymbolFrequency Lean.LibrarySuggestions.symbolFrequencyExt
        let localRef : IO.Ref (Option (NameMap Nat)) :=
          private_const% Lean.LibrarySuggestions.SymbolFrequency Lean.LibrarySuggestions.localSymbolFrequencyMapRef
        let importedRef : IO.Ref (Option (NameMap Nat)) :=
          private_const% Lean.LibrarySuggestions.SymbolFrequency Lean.LibrarySuggestions.symbolFrequencyMapRef
        -- In the import turn: a concurrent check's import can register extensions (its initializers) between
        -- a padding and `writeModule`'s walk of the registry ("invalid environment extension"); none runs meanwhile.
        Image.exclusive do
          let env ← padExtensions env
          if (← beginCompileExport ext env importedRef localRef) == 0 then
            throw <| IO.userError "module export requires the static Lean frequency hooks (LF_STATIC_LEAN=1)"
          try writeModule (writeIR := !Compiler.compiler.postponeCompile.get finalOpts) env (dir / "m.olean")
          finally endCompileExport
        for suffix in [".olean", ".olean.server", ".olean.private", ".ir.sig", ".ir"] do
          let f := dir / s!"m{suffix}"
          if ← f.pathExists then sections := sections.push (suffix, ← IO.FS.readBinFile f)
      if spec.ilean then
        let trees := snaps.getAll.flatMap (match ·.infoTree? with | some t => #[t] | _ => #[])
        let references := Lean.Server.findModuleRefs fileMap trees (localVars := false)
        let (moduleRefs, decls) ← references.toLspModuleRefs
        let ilean : Lean.Server.Ilean :=
          { module := mainModule, directImports := Server.collectImports ⟨hstx⟩, references := moduleRefs, decls }
        sections := sections.push (".ilean", (Json.compress (toJson ilean)).toUTF8)
      if spec.c then
        let data ← Compiler.LCNF.emitC mainModule |>.toIO' { fileName := ictx.fileName, fileMap := default } { env }
        sections := sections.push (".c", data.toUTF8)
    finally
      try IO.FS.removeDirAll dir catch _ => pure ()
  let stats := { stats with totalMs := (← nowMs) - t0 }
  let bin := compileEnvelope (#[("stdout", r.out.toUTF8)] ++ sections)
  return { out := "", code := r.code, stats, bin? := some bin }

/-- `compileFromCore` with the library indexes held alone for the whole compile when the text may use them
(`Image.textUsesIndexes`, as `checkIsolatedCore` does for checks): `exact?`/`apply?`/`rw?` in a compiled module
then build and read their own indexes as `lean` does, never a set another header installed. -/
def Engine.compileFrom (e : Engine) (ictx : Parser.InputContext) (pstate0 : Parser.ModuleParserState)
    (hstx : Syntax) (st : Command.State) (hmsgs : MessageLog) (rep0 : Reporter) (cancelTk : IO.CancelToken)
    (spec : CompileSpec) (stats : Stats) (t0 : Nat) : IO CheckOut := do
  unless ← Image.textUsesIndexes ictx.inputString do
    return ← e.compileFromCore ictx pstate0 hstx st hmsgs rep0 cancelTk spec stats t0
  let owner := unsafe ptrAddrUnsafe cancelTk
  let stop ← IO.Promise.new (α := Unit)
  cancelTk.onSet (stop.resolve ())
  try
    unless ← Image.holdIndexesAlone owner (stop.result?.map (sync := true) fun _ => ()) do
      return { out := "", code := 130, stats }
    e.compileFromCore ictx pstate0 hstx st hmsgs rep0 cancelTk spec { stats with indexSrc := "own" } t0
  finally Image.forgetIndexUses owner

/-- `Engine.check` for a check that must not depend on anything shared (see the section's comment). Gives
stock's answer, the code 130 of a cancelled check, or `internal?`; never `decline?`. -/
private def Engine.checkIsolatedCore (e : Engine) (fileName : String) (contents : String) (mainModule : Name)
    (cancelTk : IO.CancelToken) (leanPath? : Option System.SearchPath) (opts0 : Options)
    (compile? : Option CompileSpec := none) : IO CheckOut := do
  let t0 ← nowMs
  let ictx := Parser.mkInputContext contents fileName
  let mut stats : Stats := { isolated := true }
  let mut rep : Reporter := { opts := opts0, json := compile?.any (·.json) }
  let (hstx, pstate0, hmsgs) ← Parser.parseHeader ictx
  for m in hmsgs.unreported do rep := rep.add (← m.serialize)
  if hmsgs.hasErrors then
    return { out := rep.out, code := 1, stats }
  let sp ← match leanPath? with
    | some lp => pure (lp ++ [e.libDir])
    | none => searchPathRef.get
  let staticRoots := e.staticRoots.push e.libDir.normalize.toString
  let hstx' : HeaderSyntax := ⟨hstx.raw.unsetTrailing⟩
  let seq ← e.checks.modifyGet fun n => (n + 1, n + 1)
  let meter : Meter := { tk := cancelTk, seq, base := ← IO.mkRef (some (← memoryNow)), states := ← IO.mkRef 0 }
  e.meters.modify (·.push meter)
  try
    -- what the process mapped of a static root that changed since is not what its files hold: that root
    -- is read by content here (its modules are mapped again)
    let staticRoots := match ← e.deps.changed.get with
      | some root => staticRoots.push ("!" ++ root)
      | none => staticRoots
    let ti ← nowMs
    let (env, msgLog) ← Image.isolatedHeader hstx'.startPos hstx'.imports hstx'.isModule opts0 ictx mainModule
      (some hstx') (some hstx) (some sp) (some staticRoots)
    stats := { stats with importMs := (← nowMs) - ti, headerSrc := "isolated", headerMs := (← nowMs) - t0 }
    if ← cancelTk.isSet then
      return { out := "", code := 130, stats }
    for m in msgLog.unreported do rep := rep.add (← m.serialize)
    if msgLog.hasErrors then
      return { out := rep.out, code := rep.code, stats := { stats with totalMs := (← nowMs) - t0 } }
    let userState := userInitState env
    if !userState.isEmpty then
      stats := { stats with processState := true }
      if let some (d, _, _) := userState.find? (!·.2.2) then
        let why := s!"an imported module keeps process-wide state that leanfast cannot reset ({d}): every check of it would see the ones before"
        return { out := "", code := 0, stats, internal? := some why }
      resetUserState env opts0 userState
    let env ← isolateRegistrations env
    let opts ← Lean.Language.Lean.reparseOptions opts0
    let st := { Command.mkState env msgLog opts with infoState := { enabled := true }, messages := {} }
    if let some spec := compile? then
      if spec.setup?.any (·.isModule) && !hstx'.isModule then
        return { out := "", code := 0, stats, internal? := some "a --setup with isModule for a file that is not a module" }
      let env := st.env.setModulePackage (spec.setup?.bind (·.package?))
      let hmsgs := checkModuleNamePortability mainModule ictx (hstx.raw.getPos?.getD 0) {}
      if hmsgs.hasErrors then
        for m in hmsgs.unreported do rep := rep.add (← m.serialize)
        return { out := rep.out, code := rep.code, stats }
      return ← e.compileFrom ictx pstate0 hstx.raw { st with env } hmsgs rep cancelTk spec stats t0
    let owner := unsafe ptrAddrUnsafe cancelTk
    let alone ← Image.textUsesIndexes contents
    let mut tries := 0
    let mut out? : Option CheckOut := none
    while out?.isNone do
      tries := tries + 1
      let linters0 ← wrapLinters
      let leak0 ← e.leaked
      -- the last try runs in the import turn, where no initializer registers anything
      let run := e.runCommands ictx pstate0 st rep cancelTk
      let ti ← nowMs
      if alone then
        let stop ← IO.Promise.new (α := Unit)
        cancelTk.onSet (stop.resolve ())
        unless ← Image.holdIndexesAlone owner (stop.result?.map (sync := true) fun _ => ()) do
          out? := some { out := "", code := 130, stats }
          break
        stats := { stats with indexSrc := "own" }
      stats := { stats with indexMs := stats.indexMs + ((← nowMs) - ti) }
      let r? ← try (if tries ≥ 3 then Image.exclusive run else run) finally Image.forgetIndexUses owner
      stats := { stats with reruns := tries - 1, totalMs := (← nowMs) - t0 }
      if (← cancelTk.isSet) || r?.isNone then
        out? := some { out := "", code := 130, stats }
        break
      let some r := r? | break
      let grew := (← linterCounts) != (linters0.1, linters0.2)
      let leaked := (← e.leaked) != leak0
      if grew then
        stats := { stats with lintersRegistered := ← lintersSince (linters0.1, linters0.2) }
      if !grew && !leaked then
        out? := some { out := r.out, code := r.code, stats }
      else if leaked && tries ≥ 2 then
        out? := some { out := "", code := 0, stats
                       internal? := some "the file wrote to the process's standard output" }
      else if tries ≥ 3 then
        out? := some { out := "", code := 0, stats
                       internal? := some "linters were registered while the check held the import turn" }
    return out?.getD { out := "", code := 130, stats }
  catch ex =>
    return { out := "", code := 0, stats, internal? := some s!"exception: {ex}" }
  finally
    e.meters.modify (·.filter (·.seq != seq))
    collectThread true
    discard <| BaseIO.asTask (prio := .dedicated) sweepHeaps

/-- An isolated check runs library code interpret only, import included (`Leanfast.Native`). -/
def Engine.checkIsolated (e : Engine) (fileName : String) (contents : String) (mainModule : Name)
    (cancelTk : IO.CancelToken) (leanPath? : Option System.SearchPath) (opts0 : Options)
    (compile? : Option CompileSpec := none) : IO CheckOut :=
  Native.withInterpOnly (e.checkIsolatedCore fileName contents mainModule cancelTk leanPath? opts0 compile?)

/-- What a check's attempt to load its header found (`Engine.check`): another check's load of it in
progress, or its own load with its outcome. -/
private inductive HeaderClaim where
  | other (t : Task Unit)
  | loaded (r : Except CheckOut HeaderEntry × Stats)

/-- `leanPath?` is the `LEAN_PATH` of this check (the toolchain library is appended, as `lean` does); without
it the process's own search path is used. -/
def Engine.check (e : Engine) (fileName : String) (contents : String)
    (mainModule : Name := `_stdin) (cancelTk : IO.CancelToken)
    (leanPath? : Option System.SearchPath := none) (isolated := false) (userOpts : Options := {})
    (compile? : Option CompileSpec := none) : IO CheckOut := do
  -- `-D` options: on top of the engine's own, as stock's are on top of its defaults. A header loaded
  -- under them is a state of its own, and so are the results kept under its chain.
  let opts0 := Id.run do
    let mut o := e.opts
    for (n, v) in userOpts do o := o.insert n v
    return o
  let optsTag := if userOpts == {} then "" else s!"|-D{userOpts}"
  if isolated then return ← e.checkIsolated fileName contents mainModule cancelTk leanPath? opts0 compile?
  let t0 ← nowMs
  let leak0 ← e.leaked
  let ictx := Parser.mkInputContext contents fileName
  let mut stats : Stats := {}
  let mut rep : Reporter := { opts := opts0, json := compile?.any (·.json) }
  -- header
  let (hstx, pstate0, hmsgs) ← Parser.parseHeader ictx
  stats := { stats with headerParseMs := (← nowMs) - t0 }
  for m in hmsgs.unreported do rep := rep.add (← m.serialize)
  if hmsgs.hasErrors then
    return { out := rep.out, code := 1, stats }
  let sp ← match leanPath? with
    | some lp => pure (lp ++ [e.libDir])
    | none => searchPathRef.get
  let staticRoots := e.staticRoots.push e.libDir.normalize.toString
  let hstx' : HeaderSyntax := ⟨hstx.raw.unsetTrailing⟩
  let tf ← IO.monoNanosNow
  let fingerprint ← e.deps.fingerprint staticRoots sp hstx'.imports e.libDir.normalize.toString
  stats := { stats with depsUs := ((← IO.monoNanosNow) - tf) / 1000 }
  if let some root ← e.deps.changed.get then
    return { out := "", code := 0, stats, decline? := some s!"static library changed; restart ({root})" }
  let fkey := s!"{headerKey hstx opts0}|{fingerprint}"
  let lookup : IO (Option HeaderEntry) := do
    let headers ← e.headers.get
    return (← e.fronts.get)[fkey]?.bind (headers[·]?)
  let reload := testReloadMark.any fun m => (contents.splitOn m).length > 1
  let mut known? ← if reload then pure none else lookup
  -- Different headers load at the same time (`Image` queues what must not overlap); a header that
  -- another check is loading is waited for. The claim on a header and its load belong to a task of their
  -- own, not to the check's thread: a check stopped by force, or given up (its threads then parked for
  -- good by its check tag), while it loaded its header would keep the claim, and every later check of
  -- that header would wait until it is cancelled. The task works for no check (`tmSwitch 0` when it is
  -- created, as the host's header pass does), so it is not parked with this one; the check waits for it
  -- and for its own cancellation.
  -- read here: `load` runs in a task of no check, where the asker would be 0 (wanted for good) and a
  -- shared index build of this header would never stop for this check's cancel (`primeUnwanted`)
  let asker ← Image.askerNow
  let load (stats : Stats) : IO (Except CheckOut HeaderEntry × Stats) := do
    let mut stats := stats
    let mut rep := rep
    let headers ← e.headers.get
    let ti ← nowMs
    -- the import, the initializers and the tables built from imported entries: interpret only, as
    -- without native libraries; then the libraries' own constants, before any check sees the state
    let (env, msgLog, istats) ← Native.withInterpOnly <| Image.processHeaderStats
      hstx'.startPos hstx'.imports hstx'.isModule opts0 .empty ictx
      (mainModule := `_stdin) (headerStx? := hstx') (origHeaderStx? := hstx)
      (searchPath? := some sp) (staticRoots? := some staticRoots) (asker? := some asker)
    unless msgLog.hasErrors do Native.ensureConstants env (fun act => Image.exclusive act)
    if reload && testLoadSpinMs > 0 then
      discard <| (spinUntil ((← IO.monoMsNow) + testLoadSpinMs) 1 : BaseIO UInt64)
    stats := { stats with importMs := (← nowMs) - ti, headerSrc := istats.source, newInits := istats.newInits
                          importWaitMs := istats.waitMs, headerProcessMs := (← nowMs) - ti
                          headerThreadMs := istats.threadMs, headerGateMs := istats.gateMs }
    let tr ← nowMs
    -- a module replaced while it was being imported: `fkey` no longer names what was loaded
    let fp2 ← e.deps.fingerprint staticRoots sp hstx'.imports e.libDir.normalize.toString
    stats := { stats with headerRecheckMs := (← nowMs) - tr }
    if fp2 != fingerprint then
      return (.error { out := "", code := 0, stats, decline? := some "an imported module changed during the import" }, stats)
    if msgLog.hasErrors then
      for m in msgLog.unreported do rep := rep.add (← m.serialize)
      return (.error { out := rep.out, code := rep.code, stats }, stats)
    let ident := istats.identity
    let hkey := ident ++ optsTag
    -- a header that produced messages is not kept: its messages carry positions
    let plain := hmsgs.unreported.isEmpty && msgLog.unreported.isEmpty
    let entry ← match (if plain then headers[hkey]? else none) with
      | some entry => pure entry
      | none =>
        let ts ← nowMs
        let opts ← Lean.Language.Lean.reparseOptions opts0
        -- the generations of the static roots stand for the content of their files
        let gens := (fingerprint.splitOn "\n").filter (·.startsWith "static ")
        let hid := s!"{gens}|{hkey}"
        -- `evalDecidePar` after the wrapping: the memo leaves it alone
        let st := Command.mkState (withDecidePar (TacticMemo.withHeader (DeclCache.withHeader env hid) hid))
          msgLog opts
        let st := { st with infoState := { enabled := true } }
        stats := { stats with headerStateMs := (← nowMs) - ts }
        let entry : HeaderEntry := {
          state := st, raw := env, ident, chain0 := hashStr s!"leanfast3|{Lean.githash}|{gens}|{hkey}" }
        -- marked here, not inside the ref's `set`, where every reader of `headers` would spin
        let tm ← nowMs
        let entry ← if plain then Runtime.markMultiThreaded entry else pure entry
        stats := { stats with headerMarkMs := (← nowMs) - tm }
        if plain then e.headers.modify (·.insert hkey entry)
        pure entry
    -- the shortcut assumes that static modules import nothing from mutable roots
    if plain && !istats.mutableUnderStatic then e.fronts.modify (·.insert fkey hkey)
    return (.ok entry, stats)
  let mut loaded? : Option (Except CheckOut HeaderEntry) := none
  while known?.isNone && loaded?.isNone do
    let stats0 := stats
    let attempt : IO HeaderClaim := do
      let p ← IO.Promise.new (α := Unit)
      let other? ← e.loading.modifyGet fun m => match m[fkey]? with
        | some t => (some t, m)
        | none => (none, m.insert fkey (p.result?.map (sync := true) fun _ => ()))
      match other? with
      | some t => return .other t
      | none =>
        try return .loaded (← load stats0)
        finally
          e.loading.modify (·.erase fkey)
          p.resolve ()
    let prev ← tmSwitch 0
    let task ← try IO.asTask attempt (prio := .dedicated) finally discard <| tmSwitch prev
    let tw ← nowMs
    let stop ← IO.Promise.new (α := Unit)
    cancelTk.onSet (stop.resolve ())
    let stopped := stop.result?.map (sync := true) fun _ => ()
    discard <| IO.waitAny [task.map (sync := true) fun _ => (), stopped]
    unless ← IO.hasFinished task do
      stats := { stats with lockWaitMs := stats.lockWaitMs + ((← nowMs) - tw) }
      return { out := "", code := 0, stats, decline? := some "cancelled while waiting for an import" }
    match ← IO.ofExcept task.get with
    | .loaded (r, st) =>
      stats := st
      loaded? := some r
    | .other t =>
      discard <| IO.waitAny [t, stopped]
      stats := { stats with lockWaitMs := stats.lockWaitMs + ((← nowMs) - tw) }
      if ← IO.hasFinished stopped then
        return { out := "", code := 0, stats, decline? := some "cancelled while waiting for an import" }
      known? ← lookup
  let entry ← match known?, loaded? with
    | some entry, _ => pure entry
    | none, some (.ok entry) => pure entry
    | none, some (.error out) => return out
    | none, none => throw <| IO.userError "header: neither found nor loaded"
  stats := { stats with headerMs := (← nowMs) - t0 }
  -- registrations made by initializers of modules this header does not import are visible to this check
  let ran ← Image.interpretedInits
  let foreign ← e.foreignFor entry ran
  stats := { stats with
    foreignInits := foreign.inits, foreignLinters := foreign.linters, foreignNames := foreign.names.size }
  if let some why := foreign.decline? e.strictForeign contents then
    return { out := "", code := 0, stats, decline? := some why }
  let hasUserState ← match (← userStateByHeader.get)[entry.ident]? with
    | some b => pure b
    | none => do
      let b := !(userInitState entry.state.env).isEmpty
      userStateByHeader.modify (·.insert entry.ident b)
      pure b
  if hasUserState then
    let r ← e.checkIsolated fileName contents mainModule cancelTk leanPath? opts0 compile?
    return { r with stats := { r.stats with processState := true, headerMs := stats.headerMs } }
  if let some spec := compile? then
    if spec.setup?.any (·.isModule) && !hstx'.isModule then
      return { out := "", code := 0, stats, internal? := some "a --setup with isModule for a file that is not a module" }
    -- the imported environment as `lean` has it: main module and package set, none of the engine's wrappers
    let env := (entry.raw.setMainModule mainModule).setModulePackage (spec.setup?.bind (·.package?))
    let env ← padExtensions env
    let own ← ownImportRealizations env
    let env := own env
    Image.registerNamedTables env
    let st := { entry.state with env, messages := {}, auxDeclNGen := .ofPrefix <| mkPrivateName env .anonymous }
    let hmsgs := checkModuleNamePortability mainModule ictx (hstx.raw.getPos?.getD 0)
      entry.state.messages
    if hmsgs.hasErrors then
      for m in hmsgs.unreported do rep := rep.add (← m.serialize)
      return { out := rep.out, code := rep.code, stats }
    let seq ← e.checks.modifyGet fun n => (n + 1, n + 1)
    let meter : Meter := { tk := cancelTk, seq, base := ← IO.mkRef none, states := ← IO.mkRef 0, ident := entry.ident }
    e.meters.modify (·.push meter)
    let r ← try e.compileFrom ictx pstate0 hstx.raw st hmsgs rep cancelTk spec stats t0
      finally
        e.meters.modify (·.filter (·.seq != seq))
        Image.forgetIndexUses (unsafe ptrAddrUnsafe cancelTk)
    discard <| e.trimStates e.stateBudget
    collectThread true
    discard <| BaseIO.asTask (prio := .dedicated) sweepHeaps
    if (← e.leaked) != leak0 then
      return { r with decline? := some "the file wrote to the process's standard output" }
    return r
  for m in entry.state.messages.unreported do rep := rep.add (← m.serialize)
  let mut st := entry.state
  let mut chain := entry.chain0
  if mainModule != `_stdin then
    let env := st.env.setMainModule mainModule
    st := { st with env, auxDeclNGen := .ofPrefix <| mkPrivateName env .anonymous }
    chain := chain.mix s!"main:{mainModule}"
  st := { st with env := ← padExtensions st.env }
  let own ← ownImportRealizations st.env
  st := { st with messages := {}, env := own st.env }
  Image.registerNamedTables st.env
  let idx ← Image.IndexUse.new entry.ident (unsafe ptrAddrUnsafe cancelTk)
  if System.FilePath.fileName fileName == some "_leanfast_warm.lean" then Image.awaitIndexes entry.ident
  -- the end of a warm-up: every index set queued or being built is ready before the answer
  if System.FilePath.fileName fileName == some "_leanfast_indexes.lean" then Image.awaitAllIndexes
  let seq ← e.checks.modifyGet fun n => (n + 1, n + 1)
  let meter : Meter := { tk := cancelTk, seq, base := ← IO.mkRef none, states := ← IO.mkRef 0, ident := entry.ident }
  e.meters.modify (·.push meter)
  if let some mark := testHoldMark then
    if (contents.splitOn mark).length > 1 then Image.testHoldIndexRefs
  let dcell? ← if DeclCache.enabled then some <$> DeclCache.Ctx.new else pure none
  -- native library code for this import set
  let natClass ← match (← e.nativeClass.get)[entry.ident]? with
    | some c => pure c
    | none => do
      let c ← Native.classify entry.state.env sp
      e.nativeClass.modify (·.insert entry.ident c)
      pure c
  let mut natMode := match natClass with
    | .inactive => 0
    | .native _ => 1
    | .mismatch _ => 2
  let natToken ← if natMode != 0 then Native.checkEnter else pure 0
  let r ← try
      let mut natInterp : Array String := #[]
      let natAgain ← IO.mkRef (#[] : Array NatAgain)
      let mut natWhy : Array String := #[]
      let mut natRerunMs := 0
      let mut natAfter := false
      let mut strict := false
      let mut spec := e.decideSpec
      let mut specReruns := 0
      let mut reruns := 0
      let mut lintersRegistered : Array String := #[]
      let mut r? : Option CheckOut := none
      let mut memoOff := false
      while r?.isNone do
        let hits ← IO.mkRef ({} : TacticMemo.Counts)
        let fps ← IO.mkRef {}
        let run := e.pass ictx contents st own chain pstate0 rep stats strict cancelTk meter idx spec dcell?
          (memoOff, some hits) (some fps)
          { mode := natMode, token := natToken, interp := natInterp, again := some natAgain }
        let passStart ← nowMs
        let pass ← if natMode == 2 then Native.withInterpOnly run else run
        if natAfter then natRerunMs := natRerunMs + ((← nowMs) - passStart)
        natAfter := pass matches .needInterp _
        let again ← idx.endPass (match pass with | .done r => r.code != 130 | _ => true)
        match pass with
        | .done r =>
          -- a kernel error where the tactic memo answered: checked again without it
          if !memoOff && (← hits.get).hits > 0 && (r.out.splitOn ": error: (kernel)").length > 1 then
            memoOff := true
            reruns := reruns + 1
            continue
          unless again do
            let counts ← hits.get
            let memo : Json := if TacticMemo.memoOn then counts.toJson else Json.null
            let memoProf ← TacticMemo.profJson
            let nativeAgain ← natAgain.get
            r? := some { r with stats := { r.stats with
              reruns, lintersRegistered, specReruns, memo, memoProf
              nativeReruns := natInterp.size, nativeWhy := natWhy, nativeAgain, nativeRerunMs := natRerunMs
              nativeMode := if natMode == 0 then "" else if natMode == 1 then "native" else "interp"
              nativeModules := match natClass with | .native n => n | _ => 0 } }
        | .needInterp found =>
          for (k, why) in found do
            unless natInterp.contains k do natInterp := natInterp.push k
            unless natWhy.contains why do natWhy := natWhy.push why
          -- a file that keeps finding such commands is cheaper interpreted as a whole
          if natInterp.size > 32 then natMode := 2
        | .specRerun =>
          spec := false
          specReruns := specReruns + 1
        | .needExact =>
          if strict then throw <| IO.userError "leanfast: exact pass asked for an exact pass"
          strict := true
        | .lintersGrew names =>
          for n in names do
            unless lintersRegistered.contains n do lintersRegistered := lintersRegistered.push n
          if reruns ≥ 3 then
            r? := some { out := "", code := 0, stats := { stats with reruns, lintersRegistered }
                         decline? := some "linters were registered while this check ran" }
          reruns := reruns + 1
      let r := r?.getD { out := "", code := 0, stats }
      pure { r with stats := { r.stats with memEndBytes := ← e.checkMemory cancelTk } }
    finally
      if natMode != 0 then Native.checkLeave natToken
      Image.forgetIndexUses (unsafe ptrAddrUnsafe cancelTk)
      TacticMemo.flush
      let addr := addrOf ictx.fileMap
      firstCommands.modify (·.filter (·.1 != addr))
      -- `decide` workers still running for this check (an answer that came before their command's results,
      -- as after a command that ends `lean`): told to stop, and waited for a while, so that they end with
      -- the check and are counted for it while they run (`forCheck`)
      let mine ← specSlots.modifyGet fun ss => (ss.filter (·.fileMap == addr), ss.filter (·.fileMap != addr))
      let mut told := #[]
      for sl in mine do
        for tk in ← sl.cancels.get do
          unless ← tk.isSet do tk.set
        for t in ← sl.outcomes.get do
          unless ← IO.hasFinished t do told := told.push t
      unless told.isEmpty || (← cancelTk.isSet) do waitAllFor told specStopWaitMs
      e.meters.modify (·.filter (·.seq != seq))
  let r ← match dcell? with
    | some c => do
      let (declHits, declMisses, declSavedMs, declWaitMs) ← c.cell.read
      let (decideHits, decideMisses, decideSavedMs, decideKeyUs) ← c.cell.readDecide
      let (splitDecls, splitPieces, splitWaitMs, splitRestMs) ← c.cell.readSplit
      let (declKeyUs, declKeyAllocs) ← c.cell.readKey
      pure { r with stats := { r.stats with declHits, declMisses, declSavedMs, declWaitMs, declKeyUs, declKeyAllocs,
                                            decideHits, decideMisses, decideSavedMs, decideKeyUs
                                            splitDecls, splitPieces, splitWaitMs, splitRestMs } }
    | none => pure r
  let iw ← idx.waitMs.get
  let ib ← idx.buildMs.get
  let r := { r with stats := { r.stats with totalMs := (← nowMs) - t0, indexMs := iw + ib, indexWaitMs := iw
                                            indexBuildMs := ib, indexSrc := ← idx.src.get
                                            indexReruns := ← idx.reruns.get, indexCause := ← idx.cause.get } }
  -- What elaboration freed sits in the heaps of idle threads (`sweepHeaps`). The sweep has a thread of its
  -- own: the answer does not wait for it.
  if r.stats.elaborated + r.stats.reelab > 0 || r.stats.importMs > 0 then
    discard <| e.trimStates e.stateBudget
    collectThread true
    discard <| BaseIO.asTask (prio := .dedicated) sweepHeaps
  if (← e.leaked) != leak0 then
    return { r with decline? := some "the file wrote to the process's standard output" }
  -- initializers that another check's import ran while this one was elaborating
  let ran' ← Image.interpretedInits
  if ran' != ran && r.decline?.isNone then
    if let some why := (← e.foreignFor entry ran').decline? e.strictForeign contents then
      return { r with decline? := some why }
  return r

end Leanfast
