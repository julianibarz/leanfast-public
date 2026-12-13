/-
leanfast import: one process, many import sets.

* Module cache: every `.olean`/`.ir` file is mapped at most once per process; every environment built
  here points into the same mapping. (Stock `importModules` maps a file once and copies it onto the heap
  for every further environment that needs it, because the file's address is already taken.)
  Files under static roots are identified by path, files under mutable roots by content, so the same
  statement module under another overlay directory is the same module, and a rebuilt one is another.
* Sharing import: Lean's own import loop (`importModulesCore`) with the file reads replaced by cache
  lookups and the search path passed in, followed by Lean's own `finalizeImport`.
* Images: the environment after a header, written once as a compacted region that points into the mapped
  static module files, and mapped back instead of rebuilding tables and extension states.
* `processHeaderCore`: drop-in for `Lean.Elab.processHeaderCore` that uses the three.

AN IMAGE IS CODE. It holds closures (function addresses inside this executable and its libraries, patched
only by each library's load address) and is mapped without any validation of its object graph. Loading
one written by another build, or by anyone else, runs or corrupts arbitrary memory. Images are read only
from a directory that this server alone writes, and only when the manifest written with them matches:
same executable and Lean libraries, same header and options, the same module files (path and size under
static roots, content elsewhere), same extension table.
-/
import Lean
import Leanfast.Native

open Lean

namespace Leanfast.Image

/-! ## The two private constructors `finalizeImport`'s input is made of -/

open Elab Term in
/-- The private declaration `n` of module `m`, as an ordinary type-checked constant. -/
local elab "private_decl% " m:ident n:ident : term => do
  Meta.mkConstWithFreshMVarLevels (mkPrivateNameCore m.getId n.getId)

abbrev Parts := Array (ModuleData × CompactedRegion)

private abbrev ImportedModule : Type := private_decl% Lean.Environment Lean.ImportedModule

private def mkImportedModule (eff : EffectiveImport) (parts irParts : Parts) (needsIRTrans : Bool) :
    ImportedModule :=
  (private_decl% Lean.Environment Lean.ImportedModule.mk) eff parts irParts needsIRTrans

private def mkImportState (map : Std.HashMap Name ImportedModule) (names : Array Name) : ImportState :=
  (private_decl% Lean.Environment Lean.ImportState.mk) map names

/-! ## Roots

A search-path root is static (its files do not change while this process lives) or mutable. The rule is
the engine's: the toolchain library and Lake package build directories are static, everything else is
mutable. -/

/-- Two independent 64-bit hashes. -/
abbrev Id2 := UInt64 × UInt64

private def mix2 (a b : Id2) : Id2 :=
  (mixHash a.1 b.1, mixHash (mixHash a.2 0x9e3779b97f4a7c15) (b.2 ^^^ 0x5bd1e9955bd1e995))

/-- `*` matches any run of characters (the engine's `globMatch`). -/
private partial def globChars : List Char → List Char → Bool
  | [], s => s.isEmpty
  | '*' :: p, s => globChars p s || (match s with | [] => false | _ :: s => globChars ('*' :: p) s)
  | c :: p, d :: s => c == d && globChars p s
  | _ :: _, [] => false

def globMatch (pat s : String) : Bool := globChars pat.toList s.toList

def lakePackagePattern : String := "*/.lake/packages/*/.lake/build/lib/lean"

/-- Patterns of static roots used when a call does not bring its own: Lake package build directories and
what `addStaticRoots` named (the toolchain library, by `configure`). -/
initialize staticPatternsRef : IO.Ref (Array String) ← IO.mkRef #[lakePackagePattern]

def addStaticRoots (roots : Array System.FilePath) : IO Unit :=
  staticPatternsRef.modify (· ++ roots.map (·.normalize.toString))

/-- Matched against the normalized root, as the engine's dependency fingerprint does. A pattern
`!ROOT` takes that root out (a static root whose files changed under the running process). -/
def isStaticRoot (patterns : Array String) (root : System.FilePath) : Bool :=
  let name := root.normalize.toString
  !patterns.any (· == "!" ++ name) && patterns.any (globMatch · name)

/-! ## Module cache -/

structure Loaded where
  parts  : Parts
  /-- What this module file group adds to a closure fingerprint: path and size under a static root,
  content elsewhere. -/
  ident  : Id2
  static : Bool
  /-- Mutable `module`s only: content of the `.server` and `.private` parts, compared on every hit. -/
  rest   : Id2 := (0, 0)
  deriving Inhabited

structure Cache where
  /-- By root, then module name (no path is built for a module that is already loaded). The maps are
  persistent ones: a value held by a process-wide reference is shared, and a shared `Std.HashMap` is
  copied as a whole by every insertion. -/
  staticOlean  : Std.HashMap String (PersistentHashMap Name Loaded) := {}
  staticIR     : Std.HashMap String (PersistentHashMap Name Loaded) := {}
  /-- By content of the `.olean` file. -/
  contentOlean : PersistentHashMap Id2 Loaded := {}
  /-- By content of `.ir.sig` and `.ir`. -/
  contentIR    : PersistentHashMap Id2 Loaded := {}
  /-- Path → size, modification time, content: a file is read again only when these changed. -/
  fileHashes   : PersistentHashMap String (Nat × Int × UInt32 × Id2) := {}
  fileHashCount : Nat := 0
  deriving Inhabited

structure CacheStats where
  files       : Nat := 0
  bytes       : Nat := 0
  /-- Files that could not be mapped at their own address and were copied onto the heap. -/
  copied      : Nat := 0
  copiedBytes : Nat := 0
  /-- Mutable modules found already loaded, by content. -/
  contentHits : Nat := 0
  deriving Inhabited, Repr

initialize cacheRef : IO.Ref Cache ← IO.mkRef {}
initialize cacheStatsRef : IO.Ref CacheStats ← IO.mkRef {}

private def hashBytes (b : ByteArray) : Id2 :=
  (hash b, mixHash (hash (b.extract (b.size / 2) b.size)) (hash b.size))

/-- Inode, device and status-change time of a file (lean/stathook.c); "" where not known. -/
@[extern "lf_file_id"] opaque fileIdentity (path : @& String) : BaseIO String

private def contentOf (path : System.FilePath) : IO Id2 := do
  let md ← path.metadata
  -- a rebuild that keeps size and mtime (`touch -r`, `cp -p`) changes the inode or the change time
  let key := s!"{path}\x00{← fileIdentity path.toString}"
  if let some (size, sec, nsec, h) := (← cacheRef.get).fileHashes.find? key then
    if size == md.byteSize.toNat && sec == md.modified.sec && nsec == md.modified.nsec then return h
  let h := hashBytes (← IO.FS.readBinFile path)
  cacheRef.modify fun c =>
    -- overlay directories come and go: the table is emptied before it grows without bound
    let (m, n) := if c.fileHashCount > 200000 then ({}, 0) else (c.fileHashes, c.fileHashCount)
    { c with fileHashes := m.insert key (md.byteSize.toNat, md.modified.sec, md.modified.nsec, h)
             fileHashCount := n + 1 }
  return h

private def countLoaded (parts : Parts) : IO Unit :=
  cacheStatsRef.modify fun st => parts.foldl (init := st) fun st (_, r) =>
    let st := { st with files := st.files + 1, bytes := st.bytes + r.size.toNat }
    if r.isMemoryMapped then st
    else { st with copied := st.copied + 1, copiedBytes := st.copiedBytes + r.size.toNat }

private def pathIdent (parts : Parts) : Id2 :=
  parts.foldl (init := (17, 19)) fun h (_, r) =>
    mix2 h (hash r.filePath.toString, hash r.size)

/-- File groups being mapped right now, by path (static roots) or content (mutable roots). Header
requests walk the module files concurrently, and a file must be mapped once: a second mapping cannot
get the file's own address and would be a private copy with other object addresses. -/
initialize loadingRef : IO.Ref (Std.HashMap String (Task (Except String (Option Loaded)))) ← IO.mkRef {}

/-- Runs `act` unless another thread is running it under the same key right now; then waits for that
one's result instead. The calling thread must not be killed meanwhile. -/
private def claimed (key : String) (act : IO (Option Loaded)) : IO (Option Loaded) := do
  let promise ← IO.Promise.new (α := Except String (Option Loaded))
  let other? ← loadingRef.modifyGet fun m =>
    match m[key]? with
    | some t => (some t, m)
    | none => (none, m.insert key promise.result!)
  if let some t := other? then
    match ← IO.wait t with
    | .ok l => return l
    | .error e => throw <| IO.userError e
  try
    let l ← act
    promise.resolve (.ok l)
    return l
  catch e =>
    promise.resolve (.error (toString e))
    throw e
  finally
    loadingRef.modify (·.erase key)

/-- `.olean`, then `.olean.server` and `.olean.private` when the module takes part in the module system
(as `readModuleDataPartsOfMod`). -/
private unsafe def readOleanParts (mFile : System.FilePath) : IO Parts := do
  let main ← CompactedRegion.read (α := ModuleData) mFile #[]
  if !main.1.isModule then
    return #[main]
  let server ← CompactedRegion.read (α := ModuleData) (OLeanLevel.server.adjustFileName mFile) #[main.2]
  let priv ← CompactedRegion.read (α := ModuleData) (OLeanLevel.private.adjustFileName mFile)
    #[main.2, server.2]
  return #[main, server, priv]

private unsafe def readIRParts (irSigFile irFile : System.FilePath) : IO Parts := do
  let irSig ← CompactedRegion.read (α := ModuleData) irSigFile #[]
  let ir ← CompactedRegion.read (α := ModuleData) irFile #[irSig.2]
  return #[irSig, ir]

private def missing (mFile : System.FilePath) (mod : Name) : IO α :=
  throw <| IO.userError s!"object file '{mFile}' of module {mod} does not exist"

/-- What a walk that may not map files of static roots throws at the first one that is not mapped. -/
private def notMapped : String := "leanfast: a module file of a static root is not mapped yet"

private def unwrap (what : System.FilePath) (mod : Name) (l? : Option Loaded) : IO Loaded :=
  match l? with
  | some l => pure l
  | none => throw <| IO.userError s!"file '{what}' of module {mod} keeps changing"

unsafe def loadOlean (root : System.FilePath) (static : Bool) (mod : Name) (mapStatic := true) :
    IO Loaded := do
  let cached (c : Cache) : Option Loaded := c.staticOlean[root.toString]?.bind (·.find? mod)
  if static then
    if let some l := cached (← cacheRef.get) then return l
    unless mapStatic do throw <| IO.userError notMapped
  let mFile := modToFilePath root mod "olean"
  if static then
    return ← unwrap mFile mod <| ← claimed mFile.toString do
      if let some l := cached (← cacheRef.get) then return some l
      -- the existence test is Lean's own message for a missing file; asked only when the read fails
      let parts ← try readOleanParts mFile catch e =>
        unless (← mFile.pathExists) do missing mFile mod
        throw e
      countLoaded parts
      let l : Loaded := { parts, ident := pathIdent parts, static }
      cacheRef.modify fun c => { c with
        staticOlean := c.staticOlean.alter root.toString fun m? => some ((m?.getD {}).insert mod l) }
      return some l
  unless (← mFile.pathExists) do missing mFile mod
  let restOf : IO Id2 := do
    return mix2 (← contentOf (OLeanLevel.server.adjustFileName mFile))
      (← contentOf (OLeanLevel.private.adjustFileName mFile))
  let hit (main : Id2) : IO (Option Loaded) := do
    let some l := (← cacheRef.get).contentOlean.find? main | return none
    if l.parts.size == 1 then return some l
    return if (← restOf) == l.rest then some l else none
  -- a file replaced between hashing and mapping is hashed and mapped again
  for _ in [0:4] do
    let main ← contentOf mFile
    if let some l ← hit main then
      cacheStatsRef.modify fun st => { st with contentHits := st.contentHits + 1 }
      return l
    let l? ← claimed s!"olean {main.1} {main.2}" do
      if let some l ← hit main then return some l
      let parts ← readOleanParts mFile
      let rest ← if parts.size == 1 then pure (0, 0) else restOf
      unless (← contentOf mFile) == main do return none
      countLoaded parts
      let l : Loaded := { parts, ident := mix2 main rest, static, rest }
      cacheRef.modify fun c => { c with contentOlean := c.contentOlean.insert main l }
      return some l
    if let some l := l? then return l
  unwrap mFile mod none

/-- `.ir.sig` and `.ir`, when present (as `readIRPartsOfMod`). -/
unsafe def loadIR (root : System.FilePath) (static : Bool) (mod : Name) (mapStatic := true) :
    IO Loaded := do
  let cached (c : Cache) : Option Loaded := c.staticIR[root.toString]?.bind (·.find? mod)
  if static then
    if let some l := cached (← cacheRef.get) then return l
    unless mapStatic do throw <| IO.userError notMapped
  let mFile := modToFilePath root mod "olean"
  let irSigFile := mFile.withExtension "ir.sig"
  let irFile := mFile.withExtension "ir"
  let none_ : Loaded := { parts := #[], ident := (23, 29), static }
  if static then
    return ← unwrap irFile mod <| ← claimed irSigFile.toString do
      if let some l := cached (← cacheRef.get) then return some l
      -- a missing `.ir.sig` is how Lean tells a plain file from a `module`
      let l ← try
          let parts ← readIRParts irSigFile irFile
          countLoaded parts
          pure { parts, ident := pathIdent parts, static : Loaded }
        catch e =>
          if ← irSigFile.pathExists then throw e
          pure none_
      cacheRef.modify fun c => { c with
        staticIR := c.staticIR.alter root.toString fun m? => some ((m?.getD {}).insert mod l) }
      return some l
  -- looked up every time: a mutable module may change from plain to `module`
  unless (← irSigFile.pathExists) do return none_
  for _ in [0:4] do
    let h := mix2 (← contentOf irSigFile) (← contentOf irFile)
    if let some l := (← cacheRef.get).contentIR.find? h then
      cacheStatsRef.modify fun st => { st with contentHits := st.contentHits + 1 }
      return l
    let l? ← claimed s!"ir {h.1} {h.2}" do
      if let some l := (← cacheRef.get).contentIR.find? h then return some l
      let parts ← readIRParts irSigFile irFile
      unless mix2 (← contentOf irSigFile) (← contentOf irFile) == h do return none
      countLoaded parts
      let l : Loaded := { parts, ident := h, static }
      cacheRef.modify fun c => { c with contentIR := c.contentIR.insert h l }
      return some l
    if let some l := l? then return l
  unwrap irFile mod none

/-! ## Sharing import -/

/-- One module of an import closure: Lean's `ImportedModule` plus where it came from. -/
structure Mod extends EffectiveImport where
  parts        : Parts
  irParts      : Parts
  needsIRTrans : Bool
  root         : System.FilePath
  static       : Bool
  oIdent       : Id2 := (0, 0)
  iIdent       : Id2 := (0, 0)
  deriving Inhabited

namespace Mod

/-! The selectors of `Lean.ImportedModule` (Environment.lean). -/

def publicModule? (self : Mod) : Option ModuleData :=
  if self.hasData then self.parts[0]?.map (·.1) else self.irParts.back?.map (·.1)

def getData? (self : Mod) (level : OLeanLevel) : Option ModuleData := do
  let level := if (← self.publicModule?).isModule then level else .exported
  self.parts[level.ctorIdx]?.map (·.1)

def mainModule? (self : Mod) : Option ModuleData :=
  if self.hasData then self.getData? (if self.importAll then .private else .exported)
  else self.irParts.back?.map (·.1)

def serverData? (self : Mod) (level : OLeanLevel) : Option ModuleData :=
  self.getData? (if self.importAll then .private else if level ≥ .server then level else .exported)

def irData? (self : Mod) : Option ModuleData :=
  if self.irParts.isEmpty || !self.mainModule?.any (·.isModule) then self.mainModule?
  else self.irParts.back?.map (·.1)

/-- Everything `finalizeImport` reads besides the data: name and effective import flags. -/
def flagsHash (m : Mod) : UInt64 :=
  let b (x : Bool) (i : UInt64) : UInt64 := if x then (1 : UInt64) <<< i else 0
  mixHash (hash m.module)
    (b m.importAll 0 ||| b m.isExported 1 ||| b m.isMeta 2 ||| b m.hasData 3 ||| b m.needsIRTrans 4
      ||| (m.irPhases.ctorIdx.toUInt64 <<< 8))

end Mod

private structure LoopState where
  map   : Std.HashMap Name Mod := {}
  names : Array Name := #[]
  /-- First component of a module name → the root that has it, and whether that root is static. -/
  tops  : Std.HashMap Name (System.FilePath × Bool) := {}
  /-- A module under a static root imports one that resolves into a mutable root. -/
  mutableUnderStatic : Bool := false

/-- The root `findOLean` would pick under the given search path. The file system is asked once per first
name component. -/
private def resolve (sp : SearchPath) (static : Array String) (mod : Name) :
    StateRefT LoopState IO (System.FilePath × Bool) := do
  let top := mod.getRoot
  if let some r := (← get).tops[top]? then return r
  let pkg := top.toString (escape := false)
  let root? ← sp.findM? fun p =>
    (p / pkg).isDir <||> ((p / pkg).addExtension "olean").pathExists
  let some root := root?
    | throw <| IO.userError s!"unknown module prefix '{pkg}'\n\n\
        No directory '{pkg}' or file '{pkg}.olean' in the search path entries:\n\
        {"\n".intercalate <| sp.map (·.toString)}"
  let r := (root, isStaticRoot static root)
  modify fun s => { s with tops := s.tops.insert top r }
  return r

/-- `importModulesCore` (Environment.lean) without `arts` and `loadIRSig`, reading through the cache.
The visiting order, and with it every module index, is the stock one. -/
private unsafe def importLoop (sp : SearchPath) (static : Array String) (imports : Array Import)
    (globalLevel : OLeanLevel) (mapStatic : Bool) : StateRefT LoopState IO Unit := do
  go imports (importAll := true) (isExported := globalLevel < .private) (needsData := true)
    (needsIRTrans := false) (parentStatic := false)
  if globalLevel < .private then
    for i in imports do
      if let some mod := (← get).map[i.module]?.bind (·.mainModule?) then
        if !mod.isModule then
          throw <| IO.userError s!"cannot import non-`module` {i.module} from `module`"
where
  go (imports : Array Import) (importAll isExported needsData needsIRTrans parentStatic : Bool) :
      StateRefT LoopState IO Unit := do
    for i in imports do
      let needsData := needsData && (i.isExported || importAll)
      let importAll := globalLevel == .private || importAll && i.importAll
      let isExported := isExported && i.isExported
      let needsIRTrans := needsIRTrans || (needsData && i.isMeta)
      let needsIR := needsIRTrans || importAll || globalLevel > .exported
      if !needsData && !needsIR then
        continue
      let irPhases : IRPhases :=
        if importAll then .all
        else if needsIRTrans then .comptime
        else .runtime
      let goRec (mod : Mod) : StateRefT LoopState IO Unit := do
        if let some data := mod.mainModule? then
          go (importAll := importAll) (isExported := isExported) (needsData := needsData)
            (needsIRTrans := needsIRTrans) (parentStatic := mod.static) data.imports
      if let some mod := (← get).map[i.module]? then
        let importAll := importAll || mod.importAll
        let isExported := isExported || mod.isExported
        let needsData := needsData || mod.hasData
        let needsIRTrans := needsIRTrans || mod.needsIRTrans
        let needsIR := needsIRTrans || importAll
        let irPhases := if irPhases == mod.irPhases then irPhases else .all
        let mut mod' := mod
        if needsData && mod.parts.isEmpty then
          let l ← loadOlean mod.root mod.static i.module mapStatic
          mod' := { mod' with parts := l.parts, oIdent := l.ident }
        if needsIR && mod.irParts.isEmpty then
          let l ← loadIR mod.root mod.static i.module mapStatic
          mod' := { mod' with irParts := l.parts, iIdent := l.ident }
        if importAll != mod.importAll || isExported != mod.isExported ||
            needsIRTrans != mod.needsIRTrans || needsData != mod.hasData || irPhases != mod.irPhases then
          let mod := { mod' with importAll, isExported, irPhases, hasData := needsData, needsIRTrans }
          modify fun s => { s with map := s.map.insert i.module mod }
          goRec mod
        continue
      let (root, static) ← resolve sp static i.module
      if parentStatic && !static then
        modify fun s => { s with mutableUnderStatic := true }
      let mut mod : Mod := { i with
        importAll, isExported, irPhases, parts := #[], irParts := #[], needsIRTrans, hasData := needsData
        root, static }
      if needsData then
        let l ← loadOlean root static i.module mapStatic
        mod := { mod with parts := l.parts, oIdent := l.ident }
      if needsIR then
        let l ← loadIR root static i.module mapStatic
        mod := { mod with irParts := l.parts, iIdent := l.ident }
      goRec mod
      modify fun s => { s with map := s.map.insert i.module mod, names := s.names.push i.module }

/-! ### Reading ahead

A plain header imports every module in full, so the files a module needs do not depend on the path that
leads to it. Tasks map the files of everything the header reaches while the import loop, which fixes the
module order, follows and finds them in the cache (or waits for the one read that is under way). -/

private structure Ahead where
  sp     : SearchPath
  static : Array String
  seen   : IO.Ref NameSet
  tops   : IO.Ref (Std.HashMap Name (Option (System.FilePath × Bool)))
  stop   : IO.Ref Bool

/-- Errors are left for the import loop to report. -/
private unsafe def Ahead.visit (a : Ahead) (mod : Name) : IO Unit := do
  if ← a.stop.get then return
  if ← a.seen.modifyGet fun s => (s.contains mod, s.insert mod) then return
  let top := mod.getRoot
  let r? ← match (← a.tops.get)[top]? with
    | some r => pure r
    | none =>
      let pkg := top.toString (escape := false)
      let root? ← a.sp.findM? fun p => (p / pkg).isDir <||> ((p / pkg).addExtension "olean").pathExists
      let r := root?.map fun root => (root, isStaticRoot a.static root)
      a.tops.modify (·.insert top r)
      pure r
  let some (root, static) := r? | return
  let l ← loadOlean root static mod
  if let some (data, _) := l.parts.back? then
    let seen ← a.seen.get
    for i in data.imports do
      unless seen.contains i.module do discard <| IO.asTask (a.visit i.module)
  discard <| loadIR root static mod

/-- Whether the walk over a plain header's modules reads ahead: `LEANFAST_READ_AHEAD=1`. Off by default:
on Linux with 4 busy cores it made the walk slower (mapping files into one process is serialised by
the kernel, and the walk then waits for reads that sit on a descheduled thread). -/
initialize readAheadRef : IO.Ref Bool ← do IO.mkRef ((← IO.getEnv "LEANFAST_READ_AHEAD") == some "1")

/-- The module files a header needs. -/
structure Closure where
  state   : ImportState
  modules : Array Name
  /-- In module-index order. -/
  mods    : Array Mod
  /-- Regions of files under static roots: what an image may point into. -/
  staticRegions : Array CompactedRegion
  /-- Every module in order: name, effective import flags, and its file group (path and size under
  static roots, content elsewhere). Two headers with the same imports and fingerprint import the same data. -/
  fingerprint : Id2
  /-- `prefixFps[i]`: the fingerprint of modules `0..i`. -/
  prefixFps : Array Id2
  mutableModules : Nat
  mutableUnderStatic : Bool
  deriving Inhabited

/-- Runs the import loop: maps what is not mapped yet and returns what `finalizeImport` and an image need.
With `mapStatic := false` it throws `notMapped` at the first file of a static root that is not mapped. -/
unsafe def closureOf (sp : SearchPath) (imports : Array Import) (level : OLeanLevel)
    (staticRoots? : Option (Array String) := none) (mapStatic := true) : IO Closure := do
  for imp in imports do
    if imp.module matches .anonymous then
      throw <| IO.userError "import failed, trying to import module with anonymous name"
  let static ← staticRoots?.getDM staticPatternsRef.get
  let stop ← IO.mkRef false
  if mapStatic && level == .private && (← readAheadRef.get) then
    let ahead : Ahead := { sp, static, seen := ← IO.mkRef {}, tops := ← IO.mkRef {}, stop }
    for i in imports do discard <| IO.asTask (ahead.visit i.module)
  let (_, s) ← try (importLoop sp static imports level mapStatic).run {} finally stop.set true
  let map := s.map.fold (init := {}) fun m k v =>
    m.insert k (mkImportedModule v.toEffectiveImport v.parts v.irParts v.needsIRTrans)
  let mods := s.names.filterMap (s.map[·]?)
  let mut fp : Id2 := (7, 11)
  let mut prefixFps := Array.emptyWithCapacity mods.size
  let mut staticRegions := #[]
  let mut mutableModules := 0
  for m in mods do
    -- which parts are in use is part of the identity
    fp := mix2 (mix2 (mix2 fp m.oIdent) m.iIdent) (hash m.parts.size, hash m.irParts.size)
    fp := mix2 fp (m.flagsHash, hash m.module.toString)
    prefixFps := prefixFps.push fp
    if m.static then
      staticRegions := staticRegions ++ m.parts.map (·.2) ++ m.irParts.map (·.2)
    else
      mutableModules := mutableModules + 1
  return {
    state := mkImportState map s.names, modules := s.names, mods, staticRegions, fingerprint := fp
    prefixFps, mutableModules, mutableUnderStatic := s.mutableUnderStatic }

/-- `importModules`, with every module file taken from the process-wide cache. Must not run concurrently
with another import (Lean's "importing" flag and initializer tables are process-wide). -/
unsafe def sharingImport (imports : Array Import) (opts : Options) (trustLevel : UInt32 := 0)
    (leakEnv := false) (loadExts := false) (level := OLeanLevel.private)
    (searchPath? : Option SearchPath := none) (staticRoots? : Option (Array String) := none) :
    IO Environment :=
  profileitIO "import" opts do
  withImporting do
    let c ← closureOf (← searchPath?.getDM searchPathRef.get) imports level staticRoots?
    finalizeImport (leakEnv := leakEnv) (loadExts := loadExts) (level := level)
      c.state imports opts trustLevel

/-! ## Process-wide tables that decide whether an image fits this process -/

private def envExtensionsRef : IO.Ref (Array (EnvExtension EnvExtensionState)) :=
  private_decl% Lean.Environment Lean.EnvExtension.envExtensionsRef

/-- Every environment indexes its extension states by the position at which the extension was registered
in this process. An image fits only a process whose table is the same: same count, same names in the same
places. -/
def registryFingerprint : IO String := do
  let all ← envExtensionsRef.get
  let pexts ← persistentEnvExtensionsRef.get
  let mut h : UInt64 := hash all.size
  let mut h2 : UInt64 := 1099511628211
  for e in pexts do
    let x := mixHash (hash e.name) (hash e.toEnvExtension.idx)
    h := mixHash h x
    h2 := mixHash (h2 ^^^ x) 0x9e3779b97f4a7c15
  return s!"{all.size}.{pexts.size}.{h}.{h2}"

/-- Modules with `initialize` declarations whose initializers this process has run. -/
initialize initModulesRef : IO.Ref NameSet ← IO.mkRef {}

private def noteInitModules (env : Environment) (idxs : Array Nat) : IO Unit := do
  let names := env.header.moduleNames
  initModulesRef.modify fun s => idxs.foldl (init := s) fun s i => s.insert names[i]!

/-- How many modules with interpreted `initialize` declarations this process has initialized that are not
among `modules`. Their global effects (linters, options, attributes, deriving handlers, extension slots)
are visible to a check that stock Lean would run without them. Initializers compiled into this executable
do not count: they run at start-up, in stock Lean too. -/
def foreignInits (modules : Array Name) : IO Nat := do
  let ran ← initModulesRef.get
  if ran.isEmpty then return 0
  let interpreted ← interpretedModInits.get
  let have_ : NameSet := modules.foldl (·.insert ·) {}
  return ran.foldl (init := 0) fun n m =>
    if interpreted.contains m && !have_.contains m then n + 1 else n

/-- Modules whose `initialize` declarations this process has run in the interpreter. -/
def interpretedInits : IO Nat := do
  let interpreted ← interpretedModInits.get
  return (← initModulesRef.get).foldl (init := 0) fun n m => if interpreted.contains m then n + 1 else n

/-- What the interpreted initializers that ran in one import registered in tables that do not say which
module an entry comes from. -/
structure InitBatch where
  /-- The modules whose initializers ran. -/
  modules         : Array Name := #[]
  /-- Classes that got a deriving handler (`registerDerivingHandler`). -/
  derivingClasses : Array Name := #[]
  /-- `registerAlias`: names a `syntax` command can use as a parser. -/
  parserAliases   : Array Name := #[]
  /-- `registerGetEqnsFn` and `registerGetUnfoldEqnFn`: called for every definition that is unfolded. -/
  eqnsFns         : Nat := 0
  /-- `registerReservedNamePredicate` and `registerReservedNameAction`. -/
  reservedNames   : Nat := 0
  /-- Attributes registered (`registerBuiltinAttribute`). Some name no declaration as their `ref` (Mathlib's
  `mono`: `ref := `mono`), so the module that registered them is known only from the batch. -/
  attributes      : Array Name := #[]
  deriving Inhabited, Repr, ToJson

initialize initBatchesRef : IO.Ref (Array InitBatch) ← IO.mkRef #[]

private def anonymousTables : IO (Nat × Nat) := do
  let eqns := (← (private_decl% Lean.Meta.Eqns Lean.Meta.getEqnsFnsRef).get).length
    + (← (private_decl% Lean.Meta.Eqns Lean.Meta.getUnfoldEqnFnsRef).get).length
  let reserved := (← reservedNamePredicatesRef.get).size
    + (← (private_decl% Lean.ReservedNameAction Lean.reservedNameActionsRef).get).size
  return (eqns, reserved)

/-- Modules whose interpreted initializer threw, with the error. An initializer runs once per process, so
an import that comes after the failed one would not run it again and would succeed: `lean`, one process
per file, fails every import of such a module (with `IO.Process.exit` in it, exits). -/
initialize initFailuresRef : IO.Ref (NameMap String) ← IO.mkRef {}

/-- The error of the first module of `modules` whose initializer threw. -/
def initFailure? (modules : Array Name) : IO (Option String) := do
  let failed ← initFailuresRef.get
  if failed.isEmpty then return none
  return modules.findSome? failed.find?

/-- Runs `act`, which may run initializers of modules in the order `order`, and records what they
registered, or which module's initializer threw. -/
private def withInitBatch (order : Array Name) (act : IO α) : IO α := do
  let mods0 ← interpretedModInits.get
  let handlers0 ← Elab.derivingHandlersRef.get
  let aliases0 ← Parser.parserAliasesRef.get
  let (eqns0, reserved0) ← anonymousTables
  let attrs0 : NameSet := (← getBuiltinAttributeNames).foldl (·.insert ·) {}
  try act catch e =>
    -- a module is marked as initialized before its initializers run: the thrower is the last one marked
    let now ← interpretedModInits.get
    if let some m := order.reverse.find? fun m => now.contains m && !mods0.contains m then
      initFailuresRef.modify (·.insert m (toString e))
    throw e
  finally
    let modules := (← interpretedModInits.get).foldl (init := #[]) fun a m =>
      if mods0.contains m then a else a.push m
    unless modules.isEmpty do
      let derivingClasses := (← Elab.derivingHandlersRef.get).foldl (init := #[]) fun a c hs =>
        if ((handlers0.find? c).map (·.length)).getD 0 == hs.length then a else a.push c
      let parserAliases := (← Parser.parserAliasesRef.get).foldl (init := #[]) fun a n _ =>
        if aliases0.contains n then a else a.push n
      let (eqns1, reserved1) ← anonymousTables
      let attributes := (← getBuiltinAttributeNames).foldl (init := #[]) fun a n =>
        if attrs0.contains n then a else a.push n
      let b : InitBatch := { modules, derivingClasses, parserAliases, eqnsFns := eqns1 - eqns0
                             reservedNames := reserved1 - reserved0, attributes }
      unless derivingClasses.isEmpty && parserAliases.isEmpty && b.eqnsFns == 0 && b.reservedNames == 0
          && attributes.isEmpty do
        initBatchesRef.modify (·.push b)

/-- Whether attribute `a` was registered in an import all of whose initialized modules are among
`imported` (a module the environment imports). False when no recorded import registered it. -/
def attributeRegisteredWithin (a : Name) (imported : Name → Bool) : IO Bool := do
  let batches ← initBatchesRef.get
  return batches.any fun b => b.attributes.contains a && b.modules.all imported

/-- What interpreted initializers registered, in tables without a module of origin, in imports that also
initialized a module outside `modules`: any of it may come from a module this header does not import.
Stock Lean, checking a file with this header, would then not have it: `deriving C` has no handler (or
fewer) there, the parser alias is unknown there. `modules` is left empty in the result. -/
def foreignRegistrations (modules : Array Name) : IO InitBatch := do
  let batches ← initBatchesRef.get
  if batches.isEmpty then return {}
  let have_ : NameSet := modules.foldl (·.insert ·) {}
  return batches.foldl (init := {}) fun r b =>
    if b.modules.all have_.contains then r else
      { r with derivingClasses := r.derivingClasses ++ b.derivingClasses
               parserAliases := r.parserAliases ++ b.parserAliases
               eqnsFns := r.eqnsFns + b.eqnsFns, reservedNames := r.reservedNames + b.reservedNames }

/-! ## Process-wide indexes of imported declarations

`exact?`, `apply?`, `rw?` and the premise selectors keep their index of the imported declarations in
process-wide references (LibrarySearch.lean, Rewrites.lean, LibrarySuggestions): the first file that uses
one builds it from its own environment, and every later file in the process gets that one, whatever it
imports. Stock Lean has one process per file. A process that checks files with different import sets has
to give each set its own: take the indexes out when a set has been used, put them back before its next
use, and let no file of another set elaborate in between. -/

/-- What stock's build of a tree on a file's first use of it leaves on the thread that uses it, against a
use of the tree installed ready-made (`measureCharges`): names drawn from the name generator, the entries
the evaluation of the dropped keys put into the `Meta` and `Core` caches, and heartbeats beyond those of
putting these entries into the caches (`applyFirst` puts them into the using thread's own, as stock does).
And how long the build takes (ns). -/
structure FirstUse where
  charge    : Nat := 0
  ngen      : Nat := 0
  metaCache : Meta.Cache := {}
  coreCache : Core.Cache := {}
  ns        : Nat := 0
  deriving Inhabited

/-- What stock's first use of each index costs (`FirstUse`; the two maps: heartbeats only, their builds
are folds). Given to the thread that makes a check's first use of an installed index. -/
structure IndexCharges where
  exact : FirstUse := {}
  rw : FirstUse := {}
  symbolFrequency : Nat := 0
  sineQuaNon : Nat := 0
  deriving Inhabited

structure LibraryIndexes where
  exact : Option (Meta.LazyDiscrTree (Name × Meta.LibrarySearch.DeclMod)) := none
  star  : Option (Array (Name × Meta.LibrarySearch.DeclMod)) := none
  rw    : Option (Meta.LazyDiscrTree (Name × Meta.Rewrites.RwDirection)) := none
  symbolFrequency : Option (NameMap Nat) := none
  sineQuaNon : Option (NameMap (List (Name × Float))) := none
  charges : IndexCharges := {}

private def exactIndexRef : IO.Ref (Option (Meta.LazyDiscrTree (Name × Meta.LibrarySearch.DeclMod))) :=
  private_decl% Lean.Meta.Tactic.LibrarySearch Lean.Meta.LibrarySearch.ext

private def starIndexRef : IO.Ref (Option (Array (Name × Meta.LibrarySearch.DeclMod))) :=
  private_decl% Lean.Meta.Tactic.LibrarySearch Lean.Meta.LibrarySearch.starLemmasExt

private def rwIndexRef : IO.Ref (Option (Meta.LazyDiscrTree (Name × Meta.Rewrites.RwDirection))) :=
  private_decl% Lean.Meta.Tactic.Rewrites Lean.Meta.Rewrites.ext

private def symbolFrequencyRef : IO.Ref (Option (NameMap Nat)) :=
  private_decl% Lean.LibrarySuggestions.SymbolFrequency Lean.LibrarySuggestions.symbolFrequencyMapRef

private def localSymbolFrequencyRef : IO.Ref (Option (NameMap Nat)) :=
  private_decl% Lean.LibrarySuggestions.SymbolFrequency Lean.LibrarySuggestions.localSymbolFrequencyMapRef

private def sineQuaNonRef : IO.Ref (Option (NameMap (List (Name × Float)))) :=
  private_decl% Lean.LibrarySuggestions.SineQuaNon Lean.LibrarySuggestions.SineQuaNon.sineQuaNonTriggersRef

/-- The indexes as the last files left them. -/
def getLibraryIndexes : IO LibraryIndexes := do
  return {
    exact := ← exactIndexRef.get, star := ← starIndexRef.get, rw := ← rwIndexRef.get
    symbolFrequency := ← symbolFrequencyRef.get, sineQuaNon := ← sineQuaNonRef.get }

instance : Inhabited LibraryIndexes := ⟨{}⟩

/-- The set installed now, with its charges (none for a set Lean built). -/
initialize installedRef : IO.Ref LibraryIndexes ← IO.mkRef {}

@[extern "lf_ix_install"] private opaque ixInstall (exact rw symbolFrequency sineQuaNon exactNs rwNs : UInt64) :
    BaseIO Unit

@[extern "lf_ix_set_refs"] private opaque ixSetRefs
    (exact : @& IO.Ref (Option (Meta.LazyDiscrTree (Name × Meta.LibrarySearch.DeclMod))))
    (rw : @& IO.Ref (Option (Meta.LazyDiscrTree (Name × Meta.Rewrites.RwDirection))))
    (sf : @& IO.Ref (Option (NameMap Nat))) (sqn : @& IO.Ref (Option (NameMap (List (Name × Float))))) :
    BaseIO Unit

/-- Installs `x` (`{}`: nothing built yet), resuming `current`'s refinements when supplied. The pristine
`x` stays available for a check's first use. Also drops the cached symbol counts of "the current file",
which Lean keeps process-wide too. -/
def setLibraryIndexes (x : LibraryIndexes) (current : Option LibraryIndexes := none) : IO Unit := do
  let c := if x.exact.isSome then x.charges else {}
  -- not an `initialize`: an extern cannot run in the interpreter that compiles importing modules
  ixSetRefs exactIndexRef rwIndexRef symbolFrequencyRef sineQuaNonRef
  installedRef.set { x with charges := c }
  ixInstall c.exact.charge.toUInt64 c.rw.charge.toUInt64 c.symbolFrequency.toUInt64 c.sineQuaNon.toUInt64
    c.exact.ns.toUInt64 c.rw.ns.toUInt64
  let x := current.getD x
  exactIndexRef.set x.exact
  starIndexRef.set x.star
  rwIndexRef.set x.rw
  symbolFrequencyRef.set x.symbolFrequency
  sineQuaNonRef.set x.sineQuaNon
  localSymbolFrequencyRef.set none

/-! ### Building the indexes ahead

What the first `exact?`, `apply?` or `rw?` of a file builds (`LazyDiscrTree.findImportMatches`: an entry for
every imported constant, computed in tasks of 6,500 constants, then the overly general keys taken out),
built here for a header state before any check needs it. A state derived from one whose indexes are built
gets the base's trees with the entries of its appended modules added at their roots (`overlay`): what a full
build of the state gives, at a cost that depends on the appended modules, not on the base.

Installed for a check (`setLibraryIndexes`), they give what stock gives except in one case: stock's first
`exact?` of a file puts the file's own star-keyed lemmas (those `exact?` tries last, conclusion `?p` or
`@Eq ?α ?a ?b`) before the imported ones, and with the indexes built ahead they come after. That order
decides which lemma is tried first in that last pass. `starLemmasUnchanged` says after a check whether it
can have mattered: false when the check added any lemma of its own to that list. -/

private abbrev LSValue := Name × Meta.LibrarySearch.DeclMod
private abbrev RwValue := Name × Meta.Rewrites.RwDirection

private def lsAddImport : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry LSValue)) :=
  private_decl% Lean.Meta.Tactic.LibrarySearch Lean.Meta.LibrarySearch.addImport

private def rwAddImport : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry RwValue)) :=
  private_decl% Lean.Meta.Tactic.Rewrites Lean.Meta.Rewrites.addImport

/-- The number of checks running (`Engine` installs its count). -/
initialize checksRunningRef : IO.Ref (BaseIO Nat) ← IO.mkRef (pure 0)

/-- Chunk tasks a build keeps running at once: 4 while other checks run, as many as the machine has
hardware threads (stock's pool, at most 16) for a check that runs alone or for the warm-up. -/
private def chunkCap : BaseIO Nat := do
  if (← (← checksRunningRef.get)) ≤ 1 then
    return min 16 (max 4 (System.Platform.Internal.getHardwareConcurrency ()).toNat)
  return 4

/-- The error of an index build that `primeUnwanted` stopped. -/
private def primeStoppedMsg : String :=
  "leanfast: index build stopped: every check that wanted it was cancelled"

/-- `constantsPerImportTask` of LibrarySearch.lean and Rewrites.lean. -/
private def constantsPerImportTask : Nat := 6500

/-- The entries of modules `start` to the last of `env`, in the tasks `createImportedDiscrTree` makes for a
whole environment; the number of constants that could not be indexed (stock logs each as an error).
Before each chunk `par` is run: true, a task on a thread of its own for the chunk (at most `chunkCap`
at once); false, the chunk on this thread. -/
private def preEntries (env : Environment) (act : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α)))
    (start : Nat) (par : BaseIO Bool) (stop : BaseIO Bool := pure false) :
    CoreM (Meta.LazyDiscrTree.PreDiscrTree α × Nat) := do
  let cctx := Meta.LazyDiscrTree.createTreeCtx (← read)
  let n := env.header.moduleData.size
  let mut tasks := #[]
  let mut s := start
  let mut cnt := 0
  for idx in [start:n] do
    cnt := cnt + env.header.moduleData[idx]!.constants.size
    if cnt > constantsPerImportTask then
      awaitSlot tasks
      stopped
      tasks := tasks.push (← chunk cctx s (idx + 1))
      s := idx + 1
      cnt := 0
  if s < n then
    awaitSlot tasks
    stopped
    tasks := tasks.push (← chunk cctx s n)
  let r := Meta.LazyDiscrTree.combineGet default tasks
  return (r.tree, r.errors.size)
where
  /-- Between chunks: `stop` ends the build (`primeUnwanted`); the chunks started go on to their end. -/
  stopped : CoreM Unit := do
    if ← stop then throwError primeStoppedMsg
  /-- At most `chunkCap` chunks at once (stock starts all of them in the pool). -/
  awaitSlot (tasks : Array (Task (Meta.LazyDiscrTree.InitResults α))) : CoreM Unit := do
    let cap ← chunkCap
    let open_ ← tasks.filterM fun t => return !(← IO.hasFinished t)
    if open_.size ≥ cap then discard <| IO.wait open_[open_.size - cap]!
  chunk cctx a b : CoreM (Task (Meta.LazyDiscrTree.InitResults α)) := do
    let ngen ← Meta.LazyDiscrTree.getChildNgen
    let go := Meta.LazyDiscrTree.createImportedEnvironmentSeq cctx ngen env act a b
    -- dedicated threads, not the pool: other checks' tasks never queue behind a chunk
    if ← par then go.asTask (prio := .dedicated) else return .pure (← go)

/-- The indexes of one header state, and what a state derived from it needs to extend them. -/
structure IndexSet where
  modules   : Nat
  /-- The `exact?` tree before the star-keyed lemmas are taken out, with the tries they are taken from
  evaluated (`evalDropped`). -/
  exactLazy : Meta.LazyDiscrTree LSValue
  rwTree    : Meta.LazyDiscrTree RwValue
  indexes   : LibraryIndexes
  /-- Entries in the two trees and the star list. -/
  entries   : Nat
  /-- Constants that could not be indexed: such a set is not used (stock reports them in the check). -/
  failures  : Nat
  ms        : Nat
  /-- Made from a base's set. -/
  derived   : Bool := false

private def preSize (p : Meta.LazyDiscrTree.PreDiscrTree α) : Nat := p.tries.foldl (· + ·.size) 0

section Overlay
open Meta.LazyDiscrTree

/-- `base` with the entries of `new` (the appended modules') pending at their roots, after the base's.
A trie evaluates its pending entries as a left fold into what it holds, so a base trie that has been
evaluated already, given more entries, ends as one given all of them at once; every trie below it gets its
entries in the same order and inserts the same keys into its children in the same order. So matching
gives the candidates of `(baseEntries ++ new).toLazy` in the same order; only the trie numbers differ.
Copied from the base: the array of tries (pointers) and the pending entries of the base roots that get
new ones. -/
private def overlay (base : Meta.LazyDiscrTree α) (new : PreDiscrTree α) : Meta.LazyDiscrTree α :=
  new.roots.fold (init := base) fun t k i =>
    let es := new.tries[i]!
    match t with
    | { tries, roots } => match roots[k]? with
      | some j => { tries := tries.modify j (fun | .node vs st cs p => .node vs st cs (p ++ es)), roots }
      | none => { tries := tries.push (.node #[] 0 {} es), roots := roots.insert k tries.size }

/-- Evaluates every trie below `next`, in the order of `collectSubtreeAux`, keeping their values. -/
private partial def evalSubtree (next : TrieIndex) : MatchM α Unit := do
  if next = 0 then return
  let (_, star, children) ← evalNode next
  evalSubtree star
  for (_, c) in children do evalSubtree c

private def evalPath (next : TrieIndex) : List Key → MatchM α Unit
  | [] => evalSubtree next
  | k :: r => do
    if next = 0 then return
    let (_, star, children) ← evalNode next
    evalPath (if k == .star then star else children.getD k 0) r

/-- `t` with the tries that `extractKeys t paths` collects evaluated and their values kept: `extractKeys`
gives the same of it as of `t`, and an `overlay` of it can be taken out from again. -/
private def evalDropped (t : Meta.LazyDiscrTree α) (paths : List (List Key)) : MetaM (Meta.LazyDiscrTree α) :=
  paths.foldlM (init := t) fun t path => match path with
    | [] => pure t
    | k :: rest => Prod.snd <$> runMatch t (evalPath (t.roots.getD k 0) rest)

end Overlay

/-- Builds the indexes of `env`; from `base` (the indexes of a state whose modules are a prefix of `env`'s)
only the entries of the modules after it, added to the base's trees (`overlay`). The star list is the
tries' values taken out in tree order, the same as a full build's; the symbol counts are the base's plus
those of the new modules, as a map the same. -/
private def buildIndexSet (env : Environment) (base? : Option IndexSet) (par : BaseIO Bool := pure true)
    (stop : BaseIO Bool := pure false) : IO IndexSet := do
  let t0 ← IO.monoMsNow
  let start := base?.map (·.modules) |>.getD 0
  let act : MetaM IndexSet := do
    let (exactNew, f1) ← preEntries env lsAddImport start par stop
    let (rwNew, f2) ← preEntries env rwAddImport start par stop
    let exactLazy ← evalDropped (match base? with
      | some b => overlay b.exactLazy exactNew
      | none => exactNew.toLazy) Meta.LibrarySearch.droppedKeys
    let (star, exactTree) ← Meta.LazyDiscrTree.extractKeys exactLazy Meta.LibrarySearch.droppedKeys
    -- the values `dropKeys` drops are not kept: a derived tree drops the new ones again
    let rwTree ← Meta.LazyDiscrTree.dropKeys (match base? with
      | some b => overlay b.rwTree rwNew
      | none => rwNew.toLazy) Meta.Rewrites.droppedKeys
    let symbolFrequency := symbolFrequencyOf env start (base?.bind (·.indexes.symbolFrequency) |>.getD {})
    let sineQuaNon := sineQuaNonOf env start (base?.bind (·.indexes.sineQuaNon) |>.getD {})
    return {
      modules := env.header.moduleData.size, exactLazy, rwTree
      -- stock's list starts with the file's own star lemmas, none in a header state
      indexes := { exact := some exactTree, star := some (#[] ++ star), rw := some rwTree
                   symbolFrequency := some symbolFrequency, sineQuaNon := some sineQuaNon }
      entries := (base?.map (·.entries) |>.getD 0) + preSize exactNew + preSize rwNew
      failures := f1 + f2, ms := 0, derived := base?.isSome }
  let ctx : Core.Context := { fileName := "<leanfast index>", fileMap := default, maxHeartbeats := 0 }
  let (r, _) ← (act.run' {} {}).toIO ctx { env, ngen := { namePrefix := `_lfIndex } }
  return { r with ms := (← IO.monoMsNow) - t0 }
where
  /-- `symbolFrequencyMap`, with its `Add` instance written out, from module `start` on, added to `init`. -/
  symbolFrequencyOf (env : Environment) (start : Nat) (init : NameMap Nat) : NameMap Nat :=
    let ext : PersistentEnvExtension (NameMap Nat) Empty (Array (Array (NameMap Nat))) :=
      private_decl% Lean.LibrarySuggestions.SymbolFrequency Lean.LibrarySuggestions.symbolFrequencyExt
    (ext.getState env).foldl (init := init) (start := start) fun acc maps => maps.foldl (init := acc)
      fun acc map => map.foldl (init := acc) fun x' n c => x'.insert n (x'.getD n 0 + c)
  /-- The left fold of `sineQuaNonTriggers`, from module `start` on, continued from `init`. -/
  sineQuaNonOf (env : Environment) (start : Nat) (init : NameMap (List (Name × Float))) :
      NameMap (List (Name × Float)) :=
    let ext : PersistentEnvExtension (NameMap (List (Name × Float))) Empty
        (Array (Array (NameMap (List (Name × Float))))) :=
      private_decl% Lean.LibrarySuggestions.SineQuaNon Lean.LibrarySuggestions.SineQuaNon.sineQuaNonExt
    let combine : NameMap (List (Name × Float)) → NameMap (List (Name × Float)) → NameMap (List (Name × Float)) :=
      private_decl% Lean.LibrarySuggestions.SineQuaNon Lean.LibrarySuggestions.SineQuaNon.combineTriggers
    (ext.getState env).foldl (init := init) (start := start) fun acc maps => maps.foldl (init := acc) combine

/-! ## Derivation

A header whose module list is a loaded header's list plus modules appended at the end gets its state from
the loaded one instead of from `finalizeImport`: the two constant tables are the base's with the new
constants inserted (the bucket arrays are copied, the chains are shared), and a persistent extension keeps
the base's state unless an appended module has entries for it, in which case its `addImportedFn` runs
again on all entries, in the stock order and on the environment as built so far.

What is assumed, and what `Config.verify` checks against a full import: an extension's imported state
depends on its own entries only, not on the number of modules or on constants of the appended modules. -/

private abbrev PState := PersistentEnvExtensionState EnvExtensionEntry EnvExtensionState
private abbrev PExt := PersistentEnvExtension EnvExtensionEntry EnvExtensionEntry EnvExtensionState

private def kenvExtensions (k : Kernel.Environment) : Array EnvExtensionState :=
  (private_decl% Lean.Environment Lean.Kernel.Environment.extensions) k

private def kenvIrBaseExts (k : Kernel.Environment) : Array EnvExtensionState :=
  (private_decl% Lean.Environment Lean.Kernel.Environment.irBaseExts) k

private def envServerBaseExts (e : Environment) : Array EnvExtensionState :=
  (private_decl% Lean.Environment Lean.Environment.serverBaseExts) e

private def envPublicBase (e : Environment) : Kernel.Environment :=
  (private_decl% Lean.Environment Lean.VisibilityMap.public)
    ((private_decl% Lean.Environment Lean.Environment.base) e)

private def subsumesInfo : Std.HashMap Name ConstantInfo → ConstantInfo → ConstantInfo → Bool :=
  private_decl% Lean.Environment Lean.subsumesInfo

/-- The private and the public header of `finalizeImport` (the public one has no regions). -/
private def mkHeaders (trustLevel : UInt32) (imports : Array Import) (regions : Array CompactedRegion)
    (modules : Array EffectiveImport) (moduleData : Array ModuleData) :
    EnvironmentHeader × EnvironmentHeader :=
  -- the default values of the two computed fields (Environment.lean)
  let moduleName2Idx : Std.HashMap Name ModuleIdx := Id.run do
    let mut m := {}
    for _h : idx in [0:modules.size] do
      let mod := modules[idx]
      m := m.insert mod.module idx
    return m
  let importAllModules := modules.filter (·.importAll)
  let mk (regions : Array CompactedRegion) : EnvironmentHeader :=
    (private_decl% Lean.Environment Lean.EnvironmentHeader.mk) trustLevel default false imports regions modules
      moduleName2Idx importAllModules moduleData
  (mk regions, mk #[])

private def mkKernelEnv (constants : ConstMap) (quotInit : Bool) (const2ModIdx : Std.HashMap Name ModuleIdx)
    (extensions irBaseExts : Array EnvExtensionState) (header : EnvironmentHeader) : Kernel.Environment :=
  (private_decl% Lean.Environment Lean.Kernel.Environment.mk) constants quotInit {} const2ModIdx extensions
    irBaseExts header

/-- The environment `finalizeImport` builds before it runs `addImportedFn`s; the fields that have no
imported content come from `tmpl`, an empty environment. -/
private def mkEnv (tmpl : Environment) (priv pub : Kernel.Environment)
    (serverExts : Array EnvExtensionState) : Environment :=
  (private_decl% Lean.Environment Lean.Environment.mk)
    ((private_decl% Lean.Environment Lean.VisibilityMap.mk) priv pub) serverExts (.pure priv)
    ((private_decl% Lean.Environment Lean.Environment.asyncConstsMap) tmpl)
    ((private_decl% Lean.Environment Lean.Environment.asyncCtx?) tmpl)
    none
    ((private_decl% Lean.Environment Lean.Environment.localRealizationCtxMap) tmpl)
    ((private_decl% Lean.Environment Lean.Environment.allRealizations) tmpl)
    false

private def envPrivateBase (e : Environment) : Kernel.Environment :=
  (private_decl% Lean.Environment Lean.VisibilityMap.private)
    ((private_decl% Lean.Environment Lean.Environment.base) e)

/-! What `finalizePersistentExtensions` does after a round in which the extension table grew. -/

private def envEnsureExtensionsArraySize (env : Environment) : IO Environment :=
  (private_decl% Lean.Environment Lean.ensureExtensionsArraySize) env

private def envSetImportedEntries (env : Environment) (mods : Array ModuleData) (startingAt : Nat) :
    IO Environment := do
  let k := envPrivateBase env
  let exts ← (private_decl% Lean.Environment Lean.setImportedEntries) (kenvExtensions k) mods startingAt
  return (private_decl% Lean.Environment Lean.Environment.setCheckedSync) env
    ((private_decl% Lean.Environment Lean.Kernel.Environment.mk) k.constants k.quotInit k.diagnostics
      k.const2ModIdx exts (kenvIrBaseExts k) k.header)

private def hasInitEntries (d : ModuleData) : Bool :=
  d.entries.any fun (n, es) => n == `Lean.regularInitAttr && !es.isEmpty

/-- The last step of `finalizeImport`: realizations of imported constants start from `env` itself. -/
private unsafe def withImportRealization (env : Environment) (opts : Options) : IO Environment := do
  let ctx := (private_decl% Lean.Environment Lean.RealizationContext.mk) (unsafeCast env) opts (← IO.mkRef {})
  return (private_decl% Lean.Environment Lean.Environment.mk)
    ((private_decl% Lean.Environment Lean.Environment.base) env) (envServerBaseExts env) env.checked
    ((private_decl% Lean.Environment Lean.Environment.asyncConstsMap) env)
    ((private_decl% Lean.Environment Lean.Environment.asyncCtx?) env)
    (some ctx)
    ((private_decl% Lean.Environment Lean.Environment.localRealizationCtxMap) env)
    ((private_decl% Lean.Environment Lean.Environment.allRealizations) env)
    env.isExporting

/-! Imports that leave Lean's initializer flag (`runInitializersRef`, Lean/ImportingFlag.lean) to the checked
files. It is process-wide: `enableInitializersExecution` sets it, Lean's `withImporting` clears it when an
import ends, and `importModules (loadExts := true)` throws if it is clear (Lean/Compiler/InitAttr.lean:200).
An import of the engine's that set or cleared it would change what a file's own `importModules` does in
another check meanwhile, so the engine's imports neither read nor write it. -/

/-- Lean's `withImporting` without clearing the initializer flag. -/
private def withImportingOnly (x : IO α) : IO α :=
  try
    (private_decl% Lean.ImportingFlag Lean.setInitializing) true
    x
  finally
    (private_decl% Lean.ImportingFlag Lean.setInitializing) false

/-- `runInitAttrsForModules` without its check of the initializer flag. -/
private unsafe def runInitsFor (env : Environment) (modIdxs : Array Nat) (opts : Options) : IO Unit := do
  for modIdx in modIdxs do
    if h : modIdx < env.header.modules.size then
      (private_decl% Lean.Compiler.InitAttr Lean.runInitAttrForMod) env opts env.header.modules[modIdx] modIdx

/-- `env` with no realization context, as `finalizeImport` has it before it sets one. -/
private unsafe def withoutImportRealization (env : Environment) : Environment :=
  (private_decl% Lean.Environment Lean.Environment.mk)
    ((private_decl% Lean.Environment Lean.Environment.base) env) (envServerBaseExts env) env.checked
    ((private_decl% Lean.Environment Lean.Environment.asyncConstsMap) env)
    ((private_decl% Lean.Environment Lean.Environment.asyncCtx?) env)
    none
    ((private_decl% Lean.Environment Lean.Environment.localRealizationCtxMap) env)
    ((private_decl% Lean.Environment Lean.Environment.allRealizations) env)
    env.isExporting

/-- `finalizeImport (loadExts := true)` on what `finalizeImport (loadExts := false)` returned: stock's
`finalizePersistentExtensions`, with `[init]` declarations run by `runInitsFor`. -/
private unsafe def loadExtsOf (env : Environment) (opts : Options) (leakEnv : Bool) : IO Environment := do
  let mods := env.header.moduleData
  let mut env := withoutImportRealization env
  let mut i := 0
  repeat
    let pExtDescrs ← persistentEnvExtensionsRef.get
    let some extDescr := pExtDescrs[i]? | break
    let s := extDescr.toEnvExtension.getState (asyncMode := .sync) env
    let prevSize := pExtDescrs.size
    let prevAttrSize ← getNumBuiltinAttributes
    let newState ← extDescr.addImportedFn s.importedEntries { env := env, opts := opts }
    env := extDescr.toEnvExtension.setState (asyncMode := .sync) env { s with state := newState }
    if extDescr.name == `Lean.regularInitAttr then
      runInitsFor env (Array.range env.header.modules.size) opts
    env ← envEnsureExtensionsArraySize env
    if (← persistentEnvExtensionsRef.get).size > prevSize || (← getNumBuiltinAttributes) > prevAttrSize then
      env ← envSetImportedEntries env mods prevSize
      env ← updateEnvAttributes env
    i := i + 1
  if leakEnv then env ← Runtime.markPersistent env
  withImportRealization env opts

/-- Whether `padExtensions` marks what it builds persistent (`Config.freeable` off). -/
initialize padPersistentRef : IO.Ref Bool ← IO.mkRef false

/-- `env`, a header state, with a slot for every extension registered since it was built, each in
the state an import gives an extension for which no imported module has entries; `env` itself when no
slot is missing. An environment has slots only for the extensions that existed when it was built, and
`EnvExtension.getState` panics beyond them. Code that the initializers of another header installed
process-wide (an equations function, a deriving handler) reads its own extension in whatever environment
it is called with, so it must find a slot in every environment that is still in use. Realizations of
imported constants start over in the result. -/
unsafe def padExtensionsUnsafe (env : Environment) : IO Environment := do
  let all ← envExtensionsRef.get
  let kpriv := env.toKernelEnv
  let had := (kenvExtensions kpriv).size
  if had ≥ all.size then return env
  let kpub := envPublicBase env
  let nmods := kpriv.header.moduleData.size
  let pexts := (← persistentEnvExtensionsRef.get).filter (·.toEnvExtension.idx ≥ had)
  let noEntries : Array (Array EnvExtensionEntry) := Array.replicate nmods #[]
  let grow (a : Array EnvExtensionState) (entries : Bool) : IO (Array EnvExtensionState) := do
    let mut a ← EnvExtension.ensureExtensionsArraySize a
    if entries then
      for p in pexts do
        let idx := p.toEnvExtension.idx
        if idx < a.size then
          let s : PState := unsafeCast a[idx]!
          a := a.set! idx (unsafeCast ({ s with importedEntries := noEntries } : PState))
    return a
  -- as `finalizeImport` leaves them: imported entries in the private, IR and server views only
  let priv := mkKernelEnv kpriv.constants kpriv.quotInit kpriv.const2ModIdx
    (← grow (kenvExtensions kpriv) true) (← grow (kenvIrBaseExts kpriv) true) kpriv.header
  let pub := mkKernelEnv kpub.constants kpub.quotInit kpub.const2ModIdx
    (← grow (kenvExtensions kpub) false) (← grow (kenvIrBaseExts kpub) false) kpub.header
  let opts : Options := match (private_decl% Lean.Environment Lean.Environment.importRealizationCtx?) env with
    | some ctx => (private_decl% Lean.Environment Lean.RealizationContext.opts) ctx
    | none => {}
  let mut env' := (private_decl% Lean.Environment Lean.Environment.mk)
    ((private_decl% Lean.Environment Lean.VisibilityMap.mk) priv pub) (← grow (envServerBaseExts env) true)
    (.pure priv)
    ((private_decl% Lean.Environment Lean.Environment.asyncConstsMap) env)
    ((private_decl% Lean.Environment Lean.Environment.asyncCtx?) env)
    none
    ((private_decl% Lean.Environment Lean.Environment.localRealizationCtxMap) env)
    ((private_decl% Lean.Environment Lean.Environment.allRealizations) env)
    env.isExporting
  for p in pexts do
    let s := p.toEnvExtension.getState (asyncMode := .sync) env'
    let state ← p.addImportedFn s.importedEntries { env := env', opts }
    env' := p.toEnvExtension.setState (asyncMode := .sync) env' { s with state }
  -- as the state it replaces: persistent exactly when states are not freeable in this process
  env' ← if ← padPersistentRef.get then Runtime.markPersistent env' else pure env'
  withImportRealization env' opts

@[implemented_by padExtensionsUnsafe]
opaque padExtensions (env : Environment) : IO Environment

/-- The constant-table loop of `finalizeImport` over `datas`, starting from `init`. `none`: a name is
defined twice in a way only the full import can judge; with `strict`, any repeated name is such a case. -/
private def addConstants (init : Std.HashMap Name ConstantInfo) (datas : Array ModuleData) (strict : Bool) :
    Option (Std.HashMap Name ConstantInfo) := Id.run do
  let mut map := init
  for data in datas do
    for cname in data.constNames, cinfo in data.constants do
      match map.getThenInsertIfNew? cname cinfo with
      | (cinfoPrev?, map') =>
        map := map'
        if let some cinfoPrev := cinfoPrev? then
          if strict then return none
          if subsumesInfo map cinfo cinfoPrev then
            map := map.insert cname cinfo
          else if !subsumesInfo map cinfoPrev cinfo then
            return none
  return some map

/-- The module-index loop of `finalizeImport`; `datas[i]` is module `start + i`. -/
private def addModuleIdxs (init : Std.HashMap Name ModuleIdx) (start : Nat) (datas irDatas : Array ModuleData) :
    Std.HashMap Name ModuleIdx := Id.run do
  let mut m := init
  for h : i in [0:datas.size] do
    for cname in datas[i].constNames do
      m := m.insertIfNew cname (start + i)
    if let some ir := irDatas[i]? then
      for cname in ir.extraConstNames do
        m := m.insertIfNew cname (start + i)
  return m

structure ExtCost where
  name    : String
  /-- Entries the appended modules have for this extension. -/
  entries : Nat
  us      : Nat
  deriving Inhabited, Repr, ToJson

structure DeriveInfo where
  /-- Identity of the header state this one was derived from. -/
  base          : String := ""
  baseModules   : Nat := 0
  appended      : Nat := 0
  /-- The constant table had to be built in full (another bucket count than the base's). -/
  rebuiltConsts : Bool := false
  /-- The same for the table from constant to module index. -/
  rebuiltIdxs   : Bool := false
  tablesUs      : Nat := 0
  /-- Extensions that keep the base's state. -/
  shared        : Nat := 0
  /-- Scoped extensions continued from the base's state over the new entries (`Config.continueScoped`). -/
  continued     : Nat := 0
  continuedUs   : Nat := 0
  /-- Extensions whose `addImportedFn` ran again, and the total time of that. -/
  rerunCount    : Nat := 0
  rerunUs       : Nat := 0
  /-- The slowest of them. -/
  rerun         : Array ExtCost := #[]
  totalUs       : Nat := 0
  /-- "": not checked. "ok": equal to a full import. Otherwise what differed; the full import was used. -/
  verify        : String := ""
  verifyMs      : Nat := 0
  deriving Inhabited, Repr, ToJson

/-- A header state that others can be derived from. -/
structure Base where
  env       : Environment
  mods      : Array Mod
  identity  : String
  /-- `finalizeImport`'s capacities: constants over all modules, extra IR constant names. -/
  numConsts : Nat
  numExtra  : Nat
  /-- Fingerprint of its modules without the last one. -/
  parentFp  : Id2
  /-- `importedEntries` arrays extended by empty slots, shared by every state derived from this one:
  (data view, appended modules, extension index) → array. View 2 holds the all-empty array; views 4
  and 5 hold, for an extension without a slot in this state's array, its entries in this state's
  modules for data views 0 and 1. -/
  cache     : IO.Ref (Std.HashMap (Nat × Nat × Nat) (Array (Array EnvExtensionEntry)))

/-- By the header key without imports, module count and closure fingerprint. -/
initialize basesRef : IO.Ref (Std.HashMap (String × Nat × UInt64 × UInt64) Base) ← IO.mkRef {}

/-- Derivation is used when at most this many of `n` modules are appended; beyond that nearly every
extension has new entries and nothing is saved. -/
private def maxAppended (n : Nat) : Nat := max 8 (n / 4)

private def registerBase (envKey : String) (closure : Closure) (identity : String) (env : Environment) :
    IO Unit := do
  let mods := closure.mods
  let key := (envKey, mods.size, closure.fingerprint.1, closure.fingerprint.2)
  if mods.isEmpty || (← basesRef.get).contains key then return
  let mut numConsts := 0
  let mut numExtra := 0
  for m in mods do
    -- a plain header imports everything in full; only that case is derived
    unless m.importAll && !m.isExported do return
    let some d := m.mainModule? | return
    let some ir := m.irData? | return
    numConsts := numConsts + d.constants.size
    numExtra := numExtra + ir.extraConstNames.size
  let kenv := env.toKernelEnv
  unless kenv.header.moduleData.size == mods.size && kenv.constants.map₂.isEmpty do return
  let parentFp := if mods.size ≥ 2 then closure.prefixFps[mods.size - 2]! else (0, 0)
  basesRef.modify (·.insert key { env, mods, identity, numConsts, numExtra, parentFp, cache := ← IO.mkRef {} })

/-- The first `b.mods.size` modules of `closure` are `b`'s: same names and flags, the very same mapped data. -/
private unsafe def isPrefixOf (b : Array Mod) (mods : Array Mod) : Bool := Id.run do
  if b.size > mods.size then return false
  for x in b, y in mods do
    unless x.module == y.module && x.flagsHash == y.flagsHash && x.parts.size == y.parts.size
        && x.irParts.size == y.irParts.size do return false
    for (p, _) in x.parts ++ x.irParts, (q, _) in y.parts ++ y.irParts do
      unless ptrAddrUnsafe p == ptrAddrUnsafe q do return false
  return true

/-- The loaded header state with the longest module list that is a prefix of `closure`'s. The whole
list counts: two headers can name the same modules with different import lines, and then only the
header record differs. -/
private unsafe def findBase (envKey : String) (closure : Closure) : IO (Option Base) := do
  let bases ← basesRef.get
  let n := closure.mods.size
  if bases.isEmpty || n < 1 then return none
  let least := n - min (n - 1) (maxAppended n)
  let mut k := n
  while k ≥ least && k > 0 do
    let fp := closure.prefixFps[k - 1]!
    if let some b := bases[(envKey, k, fp.1, fp.2)]? then
      if isPrefixOf b.mods closure.mods then return some b
    k := k - 1
  return none

private def sharedExtended (base : Base) (view appended idx : Nat) (b : Array (Array EnvExtensionEntry)) :
    IO (Array (Array EnvExtensionEntry)) := do
  let key := (view, appended, idx)
  if let some arr := (← base.cache.get)[key]? then return arr
  let arr ← if b.all (·.isEmpty) then do
      let k0 := (2, appended, 0)
      match (← base.cache.get)[k0]? with
      | some e => pure e
      | none =>
        let e := Array.replicate (b.size + appended) #[]
        base.cache.modify (·.insert k0 e)
        pure e
    else pure (b ++ Array.replicate appended #[])
  let arr ← Runtime.markMultiThreaded arr
  base.cache.modify (·.insert key arr)
  return arr

/-- `importedEntries` of every persistent extension (by position in `pexts`) for one data view of the
derived state (`setImportedEntries`), and how many entries the appended modules bring for each. View 0 is
the `.olean` data, view 1 the IR data. -/
private unsafe def extendEntries (base : Base) (view : Nat) (baseStates : Array EnvExtensionState)
    (pexts : Array PExt) (baseDatas : Unit → Array ModuleData) (newDatas : Array ModuleData) :
    IO (Except String (Array (Array (Array EnvExtensionEntry)) × Array Nat)) := do
  let nb := base.mods.size
  let a := newDatas.size
  let nameIdx : Std.HashMap Name Nat := Id.run do
    let mut m := {}
    for h : j in [0:pexts.size] do
      m := m.insert pexts[j].name j
    return m
  let fill (init : Array (Array (Array EnvExtensionEntry))) (datas : Array ModuleData)
      (only : Nat → Bool) : Array (Array (Array EnvExtensionEntry)) := Id.run do
    let mut r := init
    for h : i in [0:datas.size] do
      for (extName, entries) in datas[i].entries do
        if let some j := nameIdx[extName]? then
          if only j then r := r.modify j (·.set! i entries)
    return r
  let tails := fill (Array.replicate pexts.size (Array.replicate a #[])) newDatas fun _ => true
  -- An extension without a slot in the base's array has no entries there: stock leaves the IR view
  -- without slots for the extensions that initializers register during the import, and an extension
  -- may be newer than the base. Its entries are collected from the base's data, once per base.
  let idxOf (j : Nat) : Nat := pexts[j]!.toEnvExtension.idx
  let isMissing (j : Nat) : Bool := idxOf j ≥ baseStates.size
  let headKey (j : Nat) : Nat × Nat × Nat := (view + 4, 0, idxOf j)
  let cache ← base.cache.get
  let need := (Array.range pexts.size).map fun j => isMissing j && !cache.contains (headKey j)
  if need.any id then
    let heads ← Runtime.markMultiThreaded <| fill (Array.replicate pexts.size (Array.replicate nb #[])) (baseDatas ()) (need[·]!)
    base.cache.modify fun c => Id.run do
      let mut c := c
      for h : j in [0:pexts.size] do
        if need[j]! then c := c.insert (headKey j) heads[j]!
      return c
  let cache ← base.cache.get
  let mut out := Array.emptyWithCapacity pexts.size
  let mut counts := Array.emptyWithCapacity pexts.size
  for h : j in [0:pexts.size] do
    let tail := tails[j]!
    let count := tail.foldl (· + ·.size) 0
    counts := counts.push count
    let mut baseEntries := #[]
    if isMissing j then
      let some e := cache[headKey j]? | return .error s!"no entries collected for extension {pexts[j].name}"
      baseEntries := e
    else
      let b : PState := unsafeCast baseStates[idxOf j]!
      unless b.importedEntries.size == nb do
        return .error s!"extension {pexts[j].name} of the base has entries for {b.importedEntries.size} modules"
      baseEntries := b.importedEntries
    if count == 0 then
      out := out.push (← sharedExtended base view a (idxOf j) baseEntries)
    else
      out := out.push (baseEntries ++ tail)
  return .ok (out, counts)

private abbrev SExt := ScopedEnvExtension EnvExtensionEntry EnvExtensionEntry EnvExtensionState
private abbrev SStack := ScopedEnvExtension.StateStack EnvExtensionEntry EnvExtensionEntry EnvExtensionState

/-- `ScopedEnvExtension.addImportedFn` continued: from the base's imported state over the entries of the
appended modules only. Equal to the full run when the extension's `finalizeImport` is the identity. That
is tested, not known: it must return its argument itself for a fresh initial state, for the base's state
and for the result (the ones in Lean that are not the identity switch a staged map and return another
object). `none`: not applicable, the caller runs `addImportedFn` on all entries. -/
private unsafe def scopedContinue (sext : SExt) (baseState : EnvExtensionState)
    (tail : Array (Array EnvExtensionEntry)) (ctx : ImportM.Context) : IO (Option EnvExtensionState) := do
  let descr := sext.descr
  let s0 ← descr.mkInitial
  unless ptrAddrUnsafe (descr.finalizeImport s0) == ptrAddrUnsafe s0 do return none
  let st : SStack := unsafeCast baseState
  let [top] := st.stateStack | return none
  unless st.newEntries.isEmpty && top.activeScopes.isEmpty do return none
  unless ptrAddrUnsafe (descr.finalizeImport top.state) == ptrAddrUnsafe top.state do return none
  let mut s := top.state
  let mut scopedEntries := st.scopedEntries
  for a in tail do
    for e in a do
      match (unsafeCast e : ScopedEnvExtension.Entry EnvExtensionEntry) with
      | .global a =>
        let b ← descr.ofOLeanEntry s a ctx
        s := descr.addEntry s b
      | .«scoped» ns a =>
        let b ← descr.ofOLeanEntry s a ctx
        scopedEntries := scopedEntries.insert ns b
  unless ptrAddrUnsafe (descr.finalizeImport s) == ptrAddrUnsafe s do return none
  return some (unsafeCast ({ stateStack := [{ state := s }], scopedEntries } : SStack))

/-- The state after `imports` (whose closure is `closure`), from `base` (a proper prefix of it).
`.error`: not derivable, with the reason; the caller imports in full. The result is persistent
(`leakEnv := true`) unless `freeable`. Interpreted initializers of appended modules that have not run in
this process run only when `holdsTurn` (the caller holds the import turn and Lean's importing flag), at the
point of the pass where stock runs them; what they register is then processed as stock processes it. -/
private unsafe def deriveEnv (base : Base) (closure : Closure) (imports : Array Import) (opts : Options)
    (trustLevel : UInt32) (continueScoped : Bool) (freeable : Bool) (holdsTurn : Bool) :
    IO (Except String (Environment × DeriveInfo)) := do
  let t0 ← IO.monoNanosNow
  let mods := closure.mods
  let nb := base.mods.size
  let appended := mods.extract nb mods.size
  unless appended.all (fun m => m.importAll && !m.isExported) do
    return .error "an appended module is not imported in full"
  let mut newData := #[]
  let mut newIr := #[]
  for m in appended do
    let some d := m.mainModule? | return .error s!"missing data file for module {m.module}"
    let some ir := m.irData? | return .error s!"missing IR data file for module {m.module}"
    newData := newData.push d
    newIr := newIr.push ir
  let initIdxs := (Array.range appended.size).filterMap fun i =>
    if hasInitEntries newData[i]! || hasInitEntries newIr[i]! then some (nb + i) else none
  let kbase := base.env.toKernelEnv
  let baseExts := kenvExtensions kbase
  -- `mainOnly` extensions are read from the private base, which can be ahead of the checked one: the
  -- attribute table that `updateEnvAttributes` completes after initializers ran is written there only
  let basePrivExts := kenvExtensions (envPrivateBase base.env)
  let baseIr (_ : Unit) : Array ModuleData := base.mods.filterMap (·.irData?)
  -- constant tables: the base's when stock would give them the same number of buckets
  let numConsts := base.numConsts + newData.foldl (· + ·.constants.size) 0
  let numExtra := base.numExtra + newIr.foldl (· + ·.extraConstNames.size) 0
  let moduleData := kbase.header.moduleData ++ newData
  let force := (← IO.getEnv "LEANFAST_DERIVE_REBUILD").isSome
  let rebuiltConsts := force ||
    Std.HashMap.Internal.numBuckets kbase.constants.map₁ != (numConsts * 4 / 3).nextPowerOfTwo
  let consts? := if rebuiltConsts then
      addConstants (Std.HashMap.emptyWithCapacity (capacity := numConsts)) moduleData false
    else addConstants kbase.constants.map₁ newData true
  let some consts := consts? | return .error "a constant of an appended module is defined twice"
  let rebuiltIdxs := force ||
    Std.HashMap.Internal.numBuckets kbase.const2ModIdx != ((numConsts + numExtra) * 4 / 3).nextPowerOfTwo
  let const2ModIdx := if rebuiltIdxs then
      addModuleIdxs (Std.HashMap.emptyWithCapacity (capacity := numConsts + numExtra)) 0 moduleData
        (baseIr () ++ newIr)
    else addModuleIdxs kbase.const2ModIdx nb newData newIr
  let t1 ← IO.monoNanosNow
  let (header, publicHeader) := mkHeaders trustLevel imports
    (mods.flatMap (·.parts.map (·.2)) ++ mods.flatMap (·.irParts.map (·.2)))
    (mods.map (·.toEffectiveImport)) moduleData
  -- extension states as `finalizeImport` has them before the `addImportedFn`s
  let extCount := (← envExtensionsRef.get).size
  let pexts ← persistentEnvExtensionsRef.get
  let attrCount ← getNumBuiltinAttributes
  let exts ← EnvExtension.mkInitialExtStates
  let (privEntries, counts) ← match ← extendEntries base 0 baseExts pexts (fun _ => kbase.header.moduleData) newData with
    | .ok r => pure r
    | .error e => return .error e
  let (irEntries, _) ← match ← extendEntries base 1 (kenvIrBaseExts kbase) pexts baseIr newIr with
    | .ok r => pure r
    | .error e => return .error e
  let mut privExts := exts
  let mut irExts := exts
  for h : j in [0:pexts.size] do
    let idx := pexts[j].toEnvExtension.idx
    let s0 : PState := unsafeCast exts[idx]!
    privExts := privExts.set! idx (unsafeCast ({ s0 with importedEntries := privEntries[j]! } : PState))
    irExts := irExts.set! idx (unsafeCast ({ s0 with importedEntries := irEntries[j]! } : PState))
  let quotInit := !imports.isEmpty
  let priv := mkKernelEnv (SMap.fromHashMap consts false) quotInit const2ModIdx privExts irExts header
  let pub := mkKernelEnv (SMap.fromHashMap (Std.HashMap.emptyWithCapacity (capacity := 0)) false) quotInit
    const2ModIdx exts exts publicHeader
  -- a plain header has no separate language-server data: that view is the `.olean` view
  let mut env := mkEnv (← mkEmptyEnvironment) priv pub privExts
  unless freeable do env ← Runtime.markPersistent env
  -- `finalizePersistentExtensions`, with the base's state where the appended modules add nothing
  let mut scopedExts : Std.HashMap Nat SExt := {}
  if continueScoped then
    for sext in ← scopedEnvExtensionsRef.get do
      scopedExts := scopedExts.insert sext.ext.toEnvExtension.idx sext
  let mut shared := 0
  let mut continued := 0
  let mut continuedUs := 0
  let mut rerun : Array ExtCost := #[]
  let mut extCount := extCount
  let mut attrCount := attrCount
  let mut j := 0
  -- as stock's loop, which reads the table again in every round: initializers of appended modules may
  -- register extensions, which are then processed in the same pass
  repeat
    let pextsNow ← persistentEnvExtensionsRef.get
    let some ext := pextsNow[j]? | break
    let idx := ext.toEnvExtension.idx
    let s := ext.toEnvExtension.getState (asyncMode := .sync) env
    if j < pexts.size && counts[j]! == 0 && idx < baseExts.size then
      let bs : PState := unsafeCast baseExts[idx]!
      env := ext.toEnvExtension.setState (asyncMode := .sync) env { s with state := bs.state }
      if let some (bp : PState) := basePrivExts[idx]?.map (unsafeCast ·) then
        unless ptrAddrUnsafe bp.state == ptrAddrUnsafe bs.state do
          env := ext.toEnvExtension.setState (asyncMode := .mainOnly) env { s with state := bp.state }
      shared := shared + 1
    else
      let ta ← IO.monoNanosNow
      let mut newState? := none
      if idx < baseExts.size then
        if let some sext := scopedExts[idx]? then
          let bs : PState := unsafeCast baseExts[idx]!
          newState? ← scopedContinue sext bs.state (s.importedEntries.extract nb s.importedEntries.size)
            { env := env, opts := opts }
      match newState? with
      | some newState =>
        env := ext.toEnvExtension.setState (asyncMode := .sync) env { s with state := newState }
        continued := continued + 1
        continuedUs := continuedUs + ((← IO.monoNanosNow) - ta) / 1000
      | none =>
        let newState ← ext.addImportedFn s.importedEntries { env := env, opts := opts }
        env := ext.toEnvExtension.setState (asyncMode := .sync) env { s with state := newState }
        rerun := rerun.push { name := ext.name.toString, entries := counts[j]?.getD 0, us := ((← IO.monoNanosNow) - ta) / 1000 }
    if ext.name == `Lean.regularInitAttr && !initIdxs.isEmpty then
      -- interpreted initializers run once per process: the ones that ran before are skipped, so
      -- outside the import turn (all of them ran) nothing is called that needs the importing flag
      let ran ← interpretedModInits.get
      let pending := initIdxs.filter fun i => !ran.contains mods[i]!.module
      unless pending.isEmpty do
        unless holdsTurn do return .error "initializers would run outside the import turn"
        runInitsFor env pending opts
    let prevPexts := pextsNow.size
    -- outside the turn a registration can only come from another import: the final check refuses that
    if holdsTurn && (← envExtensionsRef.get).size != extCount then
      env ← envEnsureExtensionsArraySize env
      extCount := (kenvExtensions (envPrivateBase env)).size
    if holdsTurn && ((← persistentEnvExtensionsRef.get).size > prevPexts || (← getNumBuiltinAttributes) > attrCount) then
      env ← envSetImportedEntries env moduleData prevPexts
      env ← updateEnvAttributes env
      attrCount ← getNumBuiltinAttributes
    if ext.name == `Lean.regularInitAttr && !initIdxs.isEmpty then
      -- a full import here would build the attribute table from every attribute registered so far,
      -- including the ones these modules registered when they ran in an earlier import
      env ← updateEnvAttributes env
    j := j + 1
  if (← envExtensionsRef.get).size != extCount || (← persistentEnvExtensionsRef.get).size != j
      || (← getNumBuiltinAttributes) != attrCount then
    return .error "the extension table changed during the derivation"
  noteInitModules env initIdxs
  unless freeable do env ← Runtime.markPersistent env
  env ← withImportRealization env opts
  let t2 ← IO.monoNanosNow
  let info : DeriveInfo := {
    base := base.identity, baseModules := nb, appended := appended.size, rebuiltConsts, rebuiltIdxs
    tablesUs := (t1 - t0) / 1000, shared, continued, continuedUs, rerunCount := rerun.size
    rerunUs := rerun.foldl (· + ·.us) 0
    rerun := (rerun.qsort (·.us > ·.us)).extract 0 12, totalUs := (t2 - t0) / 1000 }
  return .ok (env, info)

/-! ### Comparing a derived state with a full import -/

private def u64At (b : ByteArray) (p : Nat) : Nat := Id.run do
  let mut r := 0
  for i in [0:8] do
    r := r ||| (b[p + i]!.toNat <<< (8 * i))
  return r

/-- A closure object has four bytes of padding after its arity fields that the runtime never writes and
the compactor copies as they are. The file lists its closures (module.cpp: 88 bytes of header, the data
size, the data, a count, then for each closure the offset of its function field in the data). -/
private def zeroClosurePadding (b : ByteArray) : ByteArray := Id.run do
  if b.size < 96 || b[5]! != 3 then return b
  let tbl := 96 + u64At b 88
  if tbl + 4 > b.size then return b
  let n := (u64At b tbl) &&& 0xffffffff
  let mut b := b
  for i in [0:n] do
    let pad := 96 + u64At b (tbl + 4 + 8 * i) + 12
    if pad + 4 ≤ tbl then
      for j in [0:4] do
        b := b.set! (pad + j) 0
  return b

private unsafe def compacted (tmp : System.FilePath) (x : α) (deps : Array CompactedRegion) :
    IO (Option ByteArray) := do
  try
    discard <| CompactedRegion.save tmp `_lfcmp x deps none (allowClosures := true)
    let b ← IO.FS.readBinFile tmp
    IO.FS.removeFile tmp
    return some (zeroClosurePadding b)
  catch _ => return none

/-- Whether two values are the same object graph: both are written as compacted regions under one name
(objects inside `deps`, the mapped module files, by address; everything else by content, with equal
subterms merged) and the bytes are compared. `none`: they hold something that cannot be written. -/
private unsafe def sameGraph (tmp : System.FilePath) (a b : α) (deps : Array CompactedRegion) :
    IO (Option Bool) := do
  match ← compacted tmp a deps, ← compacted tmp b deps with
  | some x, some y => return some (x.size == y.size && x.data == y.data)
  | none, none => return none
  | _, _ => return some false

/-- Keys and values of a table in iteration order, by address. Imported names and constants are objects
of the mapped module files, the same ones for every state of this process. -/
private unsafe def tableSeq (m : Std.HashMap Name α) : Array (USize × USize) :=
  m.fold (init := Array.emptyWithCapacity m.size) fun acc k v => acc.push (ptrAddrUnsafe k, ptrAddrUnsafe v)

private unsafe def sameTable (a b : Std.HashMap Name α) : Bool :=
  a.size == b.size && Std.HashMap.Internal.numBuckets a == Std.HashMap.Internal.numBuckets b
    && tableSeq a == tableSeq b

/-- What differs between a derived state and the fully imported one; empty when nothing does.
The two constant tables are compared entry by entry in iteration order (so bucket layout counts); the
header and every extension state as object graphs. No large temporary data: one extension at a time. -/
unsafe def compareStates (tmp : System.FilePath) (derived full : Environment) : IO (Array String) := do
  let deps := full.header.regions.filter (·.isMemoryMapped)
  let mut diffs : Array String := #[]
  let trace := (← IO.getEnv "LEANFAST_VERIFY_TRACE").isSome
  let part {α : Type} (name : String) (a b : α) : IO (Array String) := do
    let t0 ← IO.monoMsNow
    let r ← sameGraph tmp a b deps
    if trace && (← IO.monoMsNow) - t0 ≥ 20 then
      IO.eprintln s!"verify: {name}: {(← IO.monoMsNow) - t0} ms"
    match r with
    | some true => return #[]
    | some false => return #[name]
    | none => return #[s!"{name} (not comparable)"]
  let mut names : Std.HashMap Nat Name := {}
  for e in ← persistentEnvExtensionsRef.get do
    names := names.insert e.toEnvExtension.idx e.name
  let extName (i : Nat) : String := match names[i]? with
    | some n => n.toString
    | none => s!"extension #{i}"
  -- the imported states are large: one extension at a time; the other views are entry arrays and
  -- initial states, compared as a whole first
  let states (what : String) (xs ys : Array EnvExtensionState) (large : Bool) : IO (Array String) := do
    if xs.size != ys.size then return #[s!"{what}: {xs.size} extensions against {ys.size}"]
    if !large then
      if (← sameGraph tmp xs ys deps) == some true then return #[]
    let mut r := #[]
    for h : i in [0:xs.size] do
      r := r ++ (← part s!"{what} of {extName i}" xs[i] ys[i]!)
    return r
  for (view, dk, fk) in [("", derived.toKernelEnv, full.toKernelEnv),
      ("public view: ", envPublicBase derived, envPublicBase full)] do
    diffs := diffs ++ (← part s!"{view}header" dk.header fk.header)
    unless dk.constants.stage₁ == fk.constants.stage₁ && dk.constants.map₂.isEmpty == fk.constants.map₂.isEmpty
        && sameTable dk.constants.map₁ fk.constants.map₁ do
      diffs := diffs.push s!"{view}constant table"
    unless sameTable dk.const2ModIdx fk.const2ModIdx do
      diffs := diffs.push s!"{view}module index of constants"
    unless dk.quotInit == fk.quotInit do
      diffs := diffs.push s!"{view}quotInit"
    for (what, xs, ys) in [("state", kenvExtensions dk, kenvExtensions fk),
        ("IR entries", kenvIrBaseExts dk, kenvIrBaseExts fk)] do
      diffs := diffs ++ (← states s!"{view}{what}" xs ys (view.isEmpty && what == "state"))
  diffs := diffs ++ (← states "server entries" (envServerBaseExts derived) (envServerBaseExts full) false)
  return diffs

/-! ## Images -/

/-- Root object of an image file. -/
structure Payload where
  env         : Environment
  /-- Modules with `initialize` declarations (`getRegularInitAttrModIdxs`). -/
  initModIdxs : Array Nat
  /-- Pairs the image with its manifest. -/
  nonce       : String

structure Manifest where
  version    : Nat
  toolchain  : String
  generation : String
  header     : String
  closure    : String
  registry   : String
  nonce      : String
  imageBytes : Nat
  /-- Static files that were not at their own address when the image was written: their data is inside
  the image and the image does not point into them. Normally empty. -/
  embedded   : Array String
  deriving ToJson, FromJson

def manifestVersion : Nat := 3

inductive SaveMode where
  /-- Never write images. -/
  | off
  /-- Write the image before answering, then answer from the mapped image and free the heap copy.
  The first check under a header waits for the write; the process keeps no heap environment. -/
  | sync
  /-- Answer at once from the heap environment (kept for the life of the process), and build a second,
  private environment in the background to write the image from. -/
  | background
  deriving BEq, Inhabited, Repr

structure Config where
  /-- Directory of images; `none` turns images off. Only this server may write there. -/
  dir?       : Option System.FilePath := none
  save       : SaveMode := .background
  /-- Identity of the executable and Lean libraries; computed when empty. -/
  toolchain  : String := ""
  /-- The engine's generation id of the static roots: images written under another one are not used. -/
  generation : String := ""
  /-- Derive the state of a header from a loaded header whose modules are a prefix of its own. -/
  derive     : Bool := true
  /-- Import every derived header in full as well and compare (slow). A mismatch is reported in
  `Stats.derive` and the full import is what the caller gets. -/
  verify     : Bool := false
  /-- When no loaded header is a prefix: import the candidate prefix (the imports of the first module
  from a mutable root, or the header without its last import) as a header of its own, then derive.
  Also the state of the header without its last module, as the base of that module's siblings
  (`familyOf`). -/
  autoBase   : Bool := true
  /-- For a scoped extension (simp sets, instances, notations, macros, ...) that has new entries: add
  them to the base's state instead of running its `addImportedFn` on all entries, when the extension
  passes the test in `scopedContinue`. Off: "new entries, full rerun" for every extension. -/
  continueScoped : Bool := true
  /-- Appends one JSON line per header state this process had to get (not for states it already held):
  the imports, the time and `Stats`. For sampling `verify` on real headers. -/
  log?       : Option System.FilePath := none
  /-- Where `verify` writes its temporary files (default: the image directory, else the system's). -/
  tmpDir?    : Option System.FilePath := none
  /-- Header states are not marked persistent, so `release` can free them. The price is reference
  counting on their own objects (hash-table chains, extension states) while files are checked; the
  module data itself sits in mapped files and is never counted. Off: states live as long as the
  process, as stock Lean's imports do. -/
  freeable   : Bool := true
  /-- Build the library-search indexes of every header state this module makes or loads, in the background
  (`primeIndexes`). Off: they are built when a check first needs them. -/
  primeIndexes : Bool := true
  /-- Threads that build index sets in the background (`LEANFAST_PRIME_THREADS`, default 1), never the
  shared task pool. -/
  primeThreads : Nat := 1
  /-- Bytes the persistent index sets may take together (`LEANFAST_INDEX_MB`, default 4096). -/
  indexBudget : Nat := 4096 * 1024 * 1024
  /-- Install the library-search indexes per header state and hold them while a command uses them
  (`LEANFAST_INDEX_LOCK=0`: off, Lean's process-wide references as they are, for comparison only). -/
  indexLock : Bool := true
  /-- `LEANFAST_INDEX_LOG`: a file for one line per index wait, build and rerun. -/
  indexLog? : Option System.FilePath := none
  deriving Inhabited

structure Stats where
  /-- "image", "import", "import+image", or "memory" (this process already had the state). -/
  source     : String := "import"
  /-- Walking the import graph through the module cache, mapping what was missing. -/
  closureMs  : Nat := 0
  loadMs     : Nat := 0
  importMs   : Nat := 0
  saveMs     : Nat := 0
  imageBytes : Nat := 0
  /-- The image, or a static module file it points into, is not at its own address: the image was
  patched on load and is private memory of this process. -/
  relocated  : Bool := false
  /-- Why no image was used, when one was looked for. -/
  miss       : String := ""
  /-- See `foreignInits`: not zero means this state can behave differently from stock Lean. -/
  foreignInits : Nat := 0
  /-- Modules whose interpreted `initialize` declarations this call ran: in a full import, or in a
  derivation that appended them, for this header or for the base it made first (`baseSource`); always
  in the import turn. They write process-wide tables without synchronisation: not zero means the call
  was not safe next to a running elaboration. -/
  newInits   : Nat := 0
  modules    : Nat := 0
  mutableModules : Nat := 0
  /-- A module under a static root imports a module from a mutable root. -/
  mutableUnderStatic : Bool := false
  /-- Modules from mutable roots that have `initialize` declarations. Lean runs a module's initializers
  once per process and module name and keeps their values by declaration name, so a rebuilt version of
  such a module gets the first version's: not zero means the check cannot be trusted in this process. -/
  mutableInits : Nat := 0
  /-- Header key and module-file fingerprint: equal for two calls means the same environment. -/
  identity   : String := ""
  /-- Set when the state was derived from a loaded one (source "derived"), or when that was tried with
  `Config.verify` and the comparison failed (source "import"). -/
  derive     : Option DeriveInfo := none
  /-- Time spent getting the base state first, when it was not loaded yet (`Config.autoBase`). -/
  baseMs     : Nat := 0
  /-- When this request made the state of its header without the last module first (`familyOf`): where
  that state came from, and its derivation. -/
  baseSource : String := ""
  baseDerive : Option DeriveInfo := none
  /-- Time spent waiting for other headers' full imports to finish. -/
  waitMs     : Nat := 0
  /-- Module files of this header that are not mapped at their own address but copied to the heap
  (private memory of this process), their size, and the first few of them. -/
  copied      : Nat := 0
  copiedBytes : Nat := 0
  copiedFiles : Array String := #[]
  /-- `Held.bytes` of the state: estimated private memory of its own (0 for a state from an image). -/
  stateBytes  : Nat := 0
  /-- Making the state shareable between threads (`hold`), which visits every object of its own, the
  slots of its two bucket arrays included: part of `importMs` for a derived state, after it for a full
  import. -/
  holdMs      : Nat := 0
  /-- From the call to its thread running (`onOwnThread`). -/
  threadMs    : Nat := 0
  /-- Waiting at the gate while a `release` unmaps module files, which waits for every request in
  flight to end first (`inGate`). -/
  gateMs      : Nat := 0
  deriving Inhabited, Repr, ToJson

structure LoadedImage where
  payload : Payload
  region  : CompactedRegion
  bytes   : Nat

initialize configRef : IO.Ref Config ← IO.mkRef {}
/-- Images mapped by this process, under header key and module-file fingerprint. Never unmapped:
initializer results and file states may point into them. -/
initialize imagesRef : IO.Ref (Std.HashMap String LoadedImage) ← IO.mkRef {}
/-- A header state this process holds, and what `release` and the status need to know about it. -/
structure Held where
  env      : Environment
  /-- The identity of the state it was derived from, with which it shares everything but its own
  tables; "" for a full import. -/
  base     : String := ""
  /-- Private memory of its own, estimated (see `hold`). `measured`: from the growth of the process
  while it was made; otherwise computed from its tables. -/
  bytes    : Nat := 0
  measured : Bool := false
  modules  : Nat := 0
  /-- `Loaded.ident` of its module files from mutable roots. -/
  mutableFiles : Array Id2 := #[]
  /-- `IO.monoMsNow` when it was made, and when it was last handed out or derived from. -/
  created  : Nat := 0
  lastUsed : Nat := 0
  /-- Not marked persistent: its own objects are freed when nothing refers to it any more. -/
  freeable : Bool := true

/-- Heap environments this process built, under the same key. -/
initialize heapRef : IO.Ref (Std.HashMap String Held) ← IO.mkRef {}

initialize memoryProbeRef : IO.Ref (Option (IO Nat)) ← IO.mkRef none

/-- Tells this module how to read the private memory of the process in bytes, when the host knows
better than `privateBytes` does by itself. -/
def setMemoryProbe (probe : IO Nat) : IO Unit := memoryProbeRef.set (some probe)

/-- macOS: the physical footprint of the process (`ri_phys_footprint`, the tenth word of
`rusage_info_v0`), which is what the system's memory limits count. 0 where `proc_pid_rusage` does not
exist. -/
@[extern c inline "({ extern int proc_pid_rusage(int, int, void*) __attribute__((weak)); extern int getpid(void); uint64_t b[64] = {0}; uint64_t r = 0; if (proc_pid_rusage && proc_pid_rusage(getpid(), 0, b) == 0) r = b[9]; r; })"]
private opaque footprintBytes : BaseIO UInt64

/-- Private memory of this process in bytes: the installed probe, else `RssAnon` of
`/proc/self/status`, else the macOS footprint; `none` where none of them exists. -/
def privateBytes : IO (Option Nat) := do
  if let some probe ← memoryProbeRef.get then return some (← probe)
  if let .ok text ← (IO.FS.readFile "/proc/self/status").toBaseIO then
    for line in text.splitOn "\n" do
      if line.startsWith "RssAnon:" then
        let digits := (line.drop 8).toString.toList.filter Char.isDigit
        return (String.ofList digits).toNat?.map (· * 1024)
  let footprint ← footprintBytes
  return if footprint == 0 then none else some footprint.toNat
initialize lastStatsRef : IO.Ref Stats ← IO.mkRef {}
/-- Background image writes that have not finished. -/
initialize pendingRef : IO.Ref (Array (Task (Except IO.Error Unit))) ← IO.mkRef #[]

initialize tagCounterRef : IO.Ref Nat ← IO.mkRef 0

/-- A string no other call and no other process produces. Not from `IO.rand`: that generator is
process-wide, and a file being checked may draw from it. -/
private def freshTag : IO String := do
  let n ← tagCounterRef.modifyGet fun n => (n, n + 1)
  return s!"{← IO.Process.getPID}.{← IO.monoNanosNow}.{n}"

private def fileStamp (p : System.FilePath) : IO String := do
  match ← p.metadata.toBaseIO with
  | .ok md => return s!"{p}:{md.byteSize}:{md.modified.sec}.{md.modified.nsec}"
  | .error _ => return s!"{p}:?"

/-- The running executable, and the Lean shared libraries next to the toolchain's library. -/
def computeToolchainId (sysroot : System.FilePath) : IO String := do
  let mut parts := #[Lean.versionString, Lean.githash, System.Platform.target, ← fileStamp (← IO.appPath)]
  let libDir := sysroot / "lib" / "lean"
  let entries ← (libDir.readDir <|> pure #[])
  let libs := entries.filter (fun e => ["so", "dylib", "dll"].contains (e.path.extension.getD "")) |>.map (·.path)
  for l in libs.qsort (·.toString < ·.toString) do
    parts := parts.push (← fileStamp l)
  -- an image holds closures and states made with or without the native libraries of this process
  let native ← Native.ensureLoaded
  if native != 0 then parts := parts.push s!"native:{native}"
  return "|".intercalate parts.toList

/-- Sets the image directory and mode. The toolchain's own library is a static root; `staticRoots` adds
more (Lake package build directories are recognised by their path). -/
def configure (cfg : Config) (sysroot : System.FilePath) (staticRoots : Array System.FilePath := #[]) :
    IO Unit := do
  let toolchain ← if cfg.toolchain.isEmpty then computeToolchainId sysroot else pure cfg.toolchain
  if let some d := cfg.dir? then IO.FS.createDirAll d
  configRef.set { cfg with toolchain }
  padPersistentRef.set !cfg.freeable
  addStaticRoots (#[sysroot / "lib" / "lean"] ++ staticRoots)

/-- Without an explicit `configure`: `LEANFAST_IMAGES` (directory; unset = no images),
`LEANFAST_IMAGE_SAVE` (`off`, `sync`, `background`), `LEANFAST_STATIC_ROOTS` (`:`-separated directories),
`LEANFAST_GENERATION`, `LEANFAST_SYSROOT`, `LEANFAST_DERIVE=0`, `LEANFAST_DERIVE_VERIFY=1`,
`LEANFAST_AUTO_BASE=0`, `LEANFAST_DERIVE_SCOPED=0`, `LEANFAST_TMP` (directory), `LEANFAST_IMPORT_LOG` (file),
`LEANFAST_FREEABLE=0`, `LEANFAST_PRIME_INDEXES=0`. -/
private def ensureConfigured : IO Config := do
  let cfg ← configRef.get
  unless cfg.toolchain.isEmpty do return cfg
  let sysroot ← match ← IO.getEnv "LEANFAST_SYSROOT" with
    | some r => pure (System.FilePath.mk r)
    | none => Lean.findSysroot
  let save : SaveMode := match ← IO.getEnv "LEANFAST_IMAGE_SAVE" with
    | some "off" => .off
    | some "sync" => .sync
    | _ => .background
  let static := ((← IO.getEnv "LEANFAST_STATIC_ROOTS").getD "").splitOn ":" |>.filter (· ≠ "")
    |>.map System.FilePath.mk
  configure {
    dir? := (← IO.getEnv "LEANFAST_IMAGES").map System.FilePath.mk, save
    generation := (← IO.getEnv "LEANFAST_GENERATION").getD ""
    derive := (← IO.getEnv "LEANFAST_DERIVE") != some "0"
    verify := (← IO.getEnv "LEANFAST_DERIVE_VERIFY") == some "1"
    autoBase := (← IO.getEnv "LEANFAST_AUTO_BASE") != some "0"
    continueScoped := (← IO.getEnv "LEANFAST_DERIVE_SCOPED") != some "0"
    log? := (← IO.getEnv "LEANFAST_IMPORT_LOG").map System.FilePath.mk
    tmpDir? := (← IO.getEnv "LEANFAST_TMP").map System.FilePath.mk
    freeable := (← IO.getEnv "LEANFAST_FREEABLE") != some "0"
    primeIndexes := (← IO.getEnv "LEANFAST_PRIME_INDEXES") != some "0"
    primeThreads := ((← IO.getEnv "LEANFAST_PRIME_THREADS").bind (·.toNat?)).getD 1
    indexBudget := ((← IO.getEnv "LEANFAST_INDEX_MB").bind (·.toNat?)).getD 4096 * 1024 * 1024
    indexLock := (← IO.getEnv "LEANFAST_INDEX_LOCK") != some "0"
    indexLog? := (← IO.getEnv "LEANFAST_INDEX_LOG").map System.FilePath.mk } sysroot static.toArray
  configRef.get

/-- Switches derivation and its verification while running (for sampling). -/
def setDerivation (derive verify : Bool) : IO Unit := do
  let cfg ← ensureConfigured
  configRef.set { cfg with derive, verify }

private def hex (x : UInt64) : String :=
  let s := (Nat.toDigits 16 x.toNat)
  String.ofList (List.replicate (16 - s.length) '0' ++ s)

private def levelOf (isModule : Bool) (opts : Options) : OLeanLevel :=
  if isModule then (if Elab.inServer.get opts then .server else .exported) else .private

/-- What decides the environment after a header besides its imports and the module files. -/
def envKeyOf (isModule : Bool) (opts : Options) (trustLevel : UInt32) : String :=
  -- `Options` iterates in name order
  let os := Id.run do
    let mut os := #[]
    for (k, v) in opts do os := os.push s!"{k}={v}"
    return os
  s!"{(levelOf isModule opts).ctorIdx}|{trustLevel}|{os}"

/-- Everything besides the module files that decides the environment after a header. -/
def headerKey (imports : Array Import) (isModule : Bool) (opts : Options) (trustLevel : UInt32) : String :=
  s!"{imports.map toString}|{envKeyOf isModule opts trustLevel}"

/-- Header key and module-file fingerprint: names the state in memory and the image on disk. No path of
a mutable root is in it. -/
private def identityOf (key : String) (closure : Closure) : String :=
  s!"{key}|{closure.fingerprint.1}.{closure.fingerprint.2}"

private def imagePath (dir : System.FilePath) (identity : String) : System.FilePath :=
  dir / s!"{hex (hash identity)}{hex (hash ("\x02lf\x03" ++ identity))}.lfimg"

private def manifestPath (img : System.FilePath) : System.FilePath := img.addExtension "json"

/-- Writes `env` (which nothing else may be using) as the image for `key`. -/
unsafe def writeImage (cfg : Config) (dir : System.FilePath) (key : String) (env : Environment)
    (closure : Closure) : IO Nat := do
  let nonce ← freshTag
  let payload : Payload := { env, initModIdxs := getRegularInitAttrModIdxs env, nonce }
  -- Only static files at their own address have an address every process agrees on. Everything else
  -- (statement modules, files that had to be copied onto the heap) goes into the image.
  let deps := closure.staticRegions.filter (·.isMemoryMapped)
  let embedded := closure.staticRegions.filter (!·.isMemoryMapped) |>.map (·.filePath.toString)
  let img := imagePath dir (identityOf key closure)
  -- a new file under the final name: a process that has the old file mapped keeps the old file
  let tmpImg := img.addExtension s!"tmp{nonce}"
  -- the name decides the address the image asks for; a fresh one per file keeps images apart
  discard <| CompactedRegion.save tmpImg (Name.mkSimple s!"_lfimg_{nonce}") payload deps none
    (allowClosures := true)
  let bytes := (← tmpImg.metadata).byteSize.toNat
  IO.FS.rename tmpImg img
  let m : Manifest := {
    version := manifestVersion, toolchain := cfg.toolchain, generation := cfg.generation, header := key
    closure := s!"{closure.fingerprint.1}.{closure.fingerprint.2}"
    registry := ← registryFingerprint, nonce, imageBytes := bytes, embedded }
  let tmp := (manifestPath img).addExtension s!"tmp{nonce}"
  IO.FS.writeFile tmp (toJson m).compress
  IO.FS.rename tmp (manifestPath img)
  return bytes

/-- Maps the image for `key` if its manifest fits this process and these module files. `closure` must be the
current one for the header (its regions are what the image points into). -/
unsafe def loadImage (cfg : Config) (dir : System.FilePath) (key : String) (closure : Closure)
    (opts : Options) : IO (Except String LoadedImage) := do
  let identity := identityOf key closure
  if let some li := (← imagesRef.get)[identity]? then
    return .ok li
  let img := imagePath dir identity
  let .ok text ← (IO.FS.readFile (manifestPath img)).toBaseIO | return .error "no image"
  let .ok (m : Manifest) := Json.parse text >>= fromJson? | return .error "unreadable manifest"
  if m.version != manifestVersion then return .error "other manifest version"
  if m.toolchain != cfg.toolchain then return .error "other toolchain"
  if m.generation != cfg.generation then return .error "other generation"
  if m.header != key then return .error "other header"
  if m.closure != s!"{closure.fingerprint.1}.{closure.fingerprint.2}" then return .error "module files changed"
  let .ok md ← img.metadata.toBaseIO | return .error "no image file"
  if md.byteSize.toNat != m.imageBytes then return .error "image and manifest differ"
  -- exactly the regions the image was written against: a region that is passed but sits at another
  -- address makes the reader patch the whole image, even if nothing points into it
  let deps := if m.embedded.isEmpty then closure.staticRegions
    else closure.staticRegions.filter (!m.embedded.contains ·.filePath.toString)
  let t0 ← IO.monoMsNow
  let (payload, region) ← CompactedRegion.read (α := Payload) img deps
  let t1 ← IO.monoMsNow
  if payload.nonce != m.nonce then return .error "image and manifest differ"
  -- the image's extension states exist; what is missing in a process that has not imported these modules
  -- is the global side of their `initialize` declarations (Frontend.lean, "The central incr HACK")
  withInitBatch payload.env.header.moduleNames <| withImportingOnly do
    runInitsFor payload.env payload.initModIdxs opts
  noteInitModules payload.env payload.initModIdxs
  let t2 ← IO.monoMsNow
  if (← registryFingerprint) != m.registry then return .error "other extension table"
  if (← IO.getEnv "LEANFAST_IMAGE_TRACE").isSome then
    IO.eprintln s!"loadImage: read {t1 - t0} ms, init {t2 - t1} ms, mapped {region.isMemoryMapped}"
  let li : LoadedImage := { payload, region, bytes := m.imageBytes }
  imagesRef.modify (·.insert identity li)
  return .ok li

/-! ## One full import at a time, without a lock

Lean's importing flag and the tables that initializers write are process-wide, so full imports are
chained: each waits for the task of the one before it. The waiting and the work happen on a dedicated
thread that nobody kills, so a caller that is killed while waiting for its answer leaves nothing held.
Image writes have a queue of their own: they are long, and an import does not have to wait for one. -/

initialize importTail : IO.Ref (Task Unit) ← IO.mkRef (.pure ())
initialize saveTail : IO.Ref (Task Unit) ← IO.mkRef (.pure ())

/-- Runs `act` when everything queued on `tail` before it has finished. The calling thread must not be
killed between entry and return. -/
private def inTurn (tail : IO.Ref (Task Unit)) (act : IO α) : IO α := do
  let done ← IO.Promise.new (α := Unit)
  let prev ← tail.modifyGet fun prev => (prev, done.result!)
  let _ ← IO.wait prev
  try act finally done.resolve ()

/-- Runs `act` on a thread of its own and waits for it. -/
private def onOwnThread (act : IO α) : IO α := do
  IO.ofExcept (← IO.wait (← IO.asTask (prio := .dedicated) act))

initialize walkTail : IO.Ref (Task Unit) ← IO.mkRef (.pure ())

/-- Requests in flight, and the `release` that is unmapping module files, which new requests wait for. -/
initialize gateRef : IO.Ref (Nat × Option (Task Unit)) ← IO.mkRef (0, none)

/-- Runs a request; not while a `release` unmaps files. -/
private partial def inGate (act : IO α) : IO α := do
  let wait? ← gateRef.modifyGet fun (n, r?) => match r? with
    | some t => (some t, (n, r?))
    | none => (none, (n + 1, none))
  match wait? with
  | some t =>
    discard <| IO.wait t
    inGate act
  | none => try act finally gateRef.modify fun (n, r?) => (n - 1, r?)

/-- `closureOf` for concurrent requests. A walk that finds every file of the static roots mapped runs
beside any other; walks that have to map such files take turns. Several walks mapping the same files at
once hand every file from the thread that maps it to the ones that wait for it, which costs several
times the mapping itself (measured: 4 walks over 6,500 unmapped modules, 5.6 s each against 0.6 s alone). -/
private unsafe def walk (sp : SearchPath) (imports : Array Import) (level : OLeanLevel)
    (static? : Option (Array String)) : IO Closure := do
  try
    closureOf sp imports level static? (mapStatic := false)
  catch e =>
    unless toString e == notMapped do throw e
    inTurn walkTail (closureOf sp imports level static?)

/-! ## Header -/

private unsafe def importFresh (imports : Array Import) (closure : Closure) (opts : Options)
    (trustLevel : UInt32) (leakEnv : Bool) (level : OLeanLevel) : IO Environment :=
  profileitIO "import" opts do
    let env ← withInitBatch (closure.mods.map (·.module)) <| withImportingOnly do
      let env ← finalizeImport (leakEnv := leakEnv) (loadExts := false) (level := level)
        closure.state imports opts trustLevel
      loadExtsOf env opts leakEnv
    noteInitModules env (getRegularInitAttrModIdxs env)
    return env

private def nowMs : IO Nat := IO.monoMsNow

/-- Imports privately, writes the image, frees the environment; nothing when a valid image is mapped or on
disk. The private import takes a turn in the import queue, the write does not. Runs on the calling
thread, which must not be killed meanwhile. -/
private unsafe def ensureImageHere (sp : SearchPath) (static? : Option (Array String))
    (imports : Array Import) (isModule : Bool) (opts : Options) (trustLevel : UInt32) : IO Unit := do
  let job? ← inTurn importTail do
    let cfg ← ensureConfigured
    let some dir := cfg.dir? | return none
    let level := levelOf isModule opts
    let key := headerKey imports isModule opts trustLevel
    let closure ← walk sp imports level static?
    if (← (loadImage cfg dir key closure opts).toBaseIO) matches .ok (.ok _) then return none
    let twin ← importFresh imports closure opts trustLevel (leakEnv := false) level
    return some (cfg, dir, key, twin, closure)
  if let some (cfg, dir, key, twin, closure) := job? then
    inTurn saveTail do discard <| writeImage cfg dir key twin closure

/-- Makes sure the image for this header exists: for building images ahead of use (server start, the
cache writer). Returns when it is written. -/
unsafe def ensureImage (imports : Array Import) (isModule : Bool) (opts : Options) (trustLevel : UInt32 := 0)
    (searchPath? : Option SearchPath := none) (staticRoots? : Option (Array String) := none) : IO Unit := do
  let sp ← searchPath?.getDM searchPathRef.get
  onOwnThread <| inGate (ensureImageHere sp staticRoots? imports isModule opts trustLevel)

/-- Process-wide count of derived states that differed from the full import under `Config.verify`. -/
initialize verifyFailuresRef : IO.Ref Nat ← IO.mkRef 0

private def verifyTmp (cfg : Config) : IO System.FilePath := do
  let name := s!"lfverify-{← freshTag}.tmp"
  match cfg.tmpDir? <|> cfg.dir? with
  | some d => IO.FS.createDirAll d; return d / name
  | none => return (← IO.FS.createTempDir) / name

/-- One header request. -/
private structure Req where
  cfg        : Config
  sp         : SearchPath
  static?    : Option (Array String)
  imports    : Array Import
  isModule   : Bool
  opts       : Options
  trustLevel : UInt32
  /-- Whether this request may first make the state of its header without the last module (`family`). -/
  family     : Bool := true

private def Req.level (r : Req) : OLeanLevel := levelOf r.isModule r.opts
private def Req.key (r : Req) : String := headerKey r.imports r.isModule r.opts r.trustLevel
private def Req.envKey (r : Req) : String := envKeyOf r.isModule r.opts r.trustLevel

/-- Derivations in progress, by identity: a second request for the same header waits for the first. -/
initialize derivingRef : IO.Ref (Std.HashMap String (Task (Except String (Environment × Stats)))) ← IO.mkRef {}

/-- Derivations in flight, by the identity of their base: `release` leaves those bases. -/
initialize derivingFromRef : IO.Ref (Std.HashMap String Nat) ← IO.mkRef {}

private def startStats (closure : Closure) (identity : String) (closureMs : Nat) : Stats := Id.run do
  let hasInit (d? : Option ModuleData) : Bool :=
    d?.any (·.entries.any fun (n, es) => n == `Lean.regularInitAttr && !es.isEmpty)
  let mut copied := 0
  let mut copiedBytes := 0
  let mut copiedFiles := #[]
  let mut mutableInits := 0
  for m in closure.mods do
    for ps in [m.parts, m.irParts] do
      for (_, r) in ps do
        unless r.isMemoryMapped do
          copied := copied + 1
          copiedBytes := copiedBytes + r.size.toNat
          if copiedFiles.size < 8 then copiedFiles := copiedFiles.push r.filePath.toString
    if !m.static && (hasInit m.mainModule? || hasInit m.irData?) then mutableInits := mutableInits + 1
  return {
    closureMs, modules := closure.modules.size, mutableModules := closure.mutableModules
    mutableUnderStatic := closure.mutableUnderStatic, identity, mutableInits
    copied, copiedBytes, copiedFiles
    relocated := closure.staticRegions.any (!·.isMemoryMapped) }

/-- Marks the state `identity` as used now. -/
private def touch (identity : String) : IO Unit := do
  let now ← nowMs
  heapRef.modify fun m => match m[identity]? with
    | some h => m.insert identity { h with lastUsed := now }
    | none => m

/-- The state this process holds for `identity`, with a slot for every extension registered since. -/
private unsafe def heldState (identity : String) : IO (Option Environment) := do
  let some h := (← heapRef.get)[identity]? | return none
  let padded ← Runtime.markMultiThreaded (← padExtensionsUnsafe h.env)
  let now ← nowMs
  heapRef.modify fun m => match m[identity]? with
    | some h' => m.insert identity
        { h' with lastUsed := now, env := if ptrAddrUnsafe h'.env == ptrAddrUnsafe h.env then padded else h'.env }
    | none => m
  return some padded

/-- What the two constant tables of a state take: the part of a derived state that is always its own. -/
private def tableBytes (env : Environment) : Nat :=
  let k := env.toKernelEnv
  8 * (Std.HashMap.Internal.numBuckets k.constants.map₁ + Std.HashMap.Internal.numBuckets k.const2ModIdx)

/-- Private bytes per constant of a fully imported state beyond its two tables: what `import Lean`
(207,000 constants) and a synthetic library of 6,500 modules take. -/
private def bytesPerConst : Nat := 400

/-- Registers a state this process built; from here on it is shared between threads.
Its size is an estimate. Growth of the process while a state is made is not a measure of a derived
state: the runtime's marking pass needs a buffer as large as the tables, freed memory is reused, and
other threads allocate meanwhile. So a derived state counts as its tables, its own entry arrays and
120 bytes for each of the `allocs` small objects its derivation allocated: with that, the estimate is
what a derived state was seen to cost on `import Lean` (17.6 MB) and on a library of 6,500 modules
(36.7 MB). A full import counts as its tables plus `bytesPerConst` per constant, or as the growth of
the process since `before` when that is more, but not more than four times as much: checks that run
meanwhile grow the process too. -/
private unsafe def hold (cfg : Config) (identity base : String) (closure : Closure) (env : Environment)
    (before : Option Nat) (arrays allocs : Nat) : IO (Environment × Nat) := do
  let env ← if cfg.freeable then Runtime.markMultiThreaded env else pure env
  let tables := tableBytes env
  let mut bytes := tables + arrays + 120 * allocs
  let mut measured := false
  if base.isEmpty then
    bytes := tables + bytesPerConst * env.toKernelEnv.constants.map₁.size
    if let (some b, some a) := (before, ← privateBytes) then
      if a - b > bytes then
        bytes := min (a - b) (4 * bytes)
        measured := true
  let now ← nowMs
  let mutableFiles := closure.mods.foldl (init := #[]) fun a m =>
    if m.static then a else (a.push m.oIdent).push m.iIdent
  heapRef.modify (·.insert identity {
    env, base, bytes, measured, modules := closure.mods.size, mutableFiles
    created := now, lastUsed := now, freeable := cfg.freeable })
  return (env, bytes)

/-- What every way of getting a state ends with. -/
private def finish (rq : Req) (closure : Closure) (env : Environment) (stats : Stats) :
    IO (Environment × Stats) := do
  if rq.level == .private then registerBase rq.envKey closure stats.identity env
  let stats := { stats with foreignInits := ← foreignInits closure.modules }
  lastStatsRef.set stats
  return (env, stats)

/-- The state for `closure` without derivation, inside the import turn: one this process holds, a valid
image, else a full import (and the image according to `Config.save`). -/
private unsafe def loadInTurn (rq : Req) (closure : Closure) (stats : Stats) : IO (Environment × Stats) := do
  let cfg := rq.cfg
  let level := rq.level
  let key := rq.key
  let identity := stats.identity
  let mut stats := stats
  if let some env ← heldState identity then
    return (env, { stats with source := "memory" })
  let initsBefore ← interpretedInits
  let t1 ← nowMs
  if let some dir := cfg.dir? then
    let known := (← imagesRef.get).contains identity
    match ← (loadImage cfg dir key closure rq.opts).toBaseIO with
    | .ok (.ok li) =>
      return (li.payload.env, { stats with
        source := if known then "memory" else "image", loadMs := (← nowMs) - t1, imageBytes := li.bytes
        newInits := (← interpretedInits) - initsBefore
        relocated := stats.relocated || !li.region.isMemoryMapped })
    | .ok (.error why) => stats := { stats with miss := if stats.miss.isEmpty then why else stats.miss }
    | .error e => stats := { stats with miss := s!"load failed: {e}" }
  let t2 ← nowMs
  if let (some dir, SaveMode.sync) := (cfg.dir?, cfg.save) then
    let env ← importFresh rq.imports closure rq.opts rq.trustLevel (leakEnv := false) level
    let t3 ← nowMs
    stats := { stats with importMs := t3 - t2, newInits := (← interpretedInits) - initsBefore }
    match ← (writeImage cfg dir key env closure).toBaseIO with
    | .ok bytes =>
      let t4 ← nowMs
      stats := { stats with saveMs := t4 - t3, imageBytes := bytes }
      match ← (loadImage cfg dir key closure rq.opts).toBaseIO with
      | .ok (.ok li) =>
        -- the heap environment is freed when this action ends
        return (li.payload.env, { stats with
          source := "import+image", loadMs := (← nowMs) - t4
          relocated := stats.relocated || !li.region.isMemoryMapped })
      | .ok (.error why) => stats := { stats with miss := s!"written image rejected: {why}" }
      | .error e => stats := { stats with miss := s!"written image failed to load: {e}" }
    | .error e => stats := { stats with miss := s!"{stats.miss}; write failed: {e}" }
    -- no usable image: this environment stays
    let env ← if cfg.freeable then pure env else Runtime.markPersistent env
    let (env, bytes) ← hold cfg identity "" closure env none 0 0
    return (env, { stats with stateBytes := bytes })
  let before ← privateBytes
  let env ← importFresh rq.imports closure rq.opts rq.trustLevel (leakEnv := !cfg.freeable) level
  let th ← nowMs
  stats := { stats with importMs := th - t2, newInits := (← interpretedInits) - initsBefore }
  let (env, bytes) ← hold cfg identity "" closure env before 0 0
  stats := { stats with holdMs := (← nowMs) - th, stateBytes := bytes }
  if cfg.dir?.isSome && cfg.save == .background then
    -- the answer is in use from now on; the image is written from a twin that nobody else sees
    let t ← IO.asTask (prio := .dedicated) <|
      ensureImageHere rq.sp rq.static? rq.imports rq.isModule rq.opts rq.trustLevel
    pendingRef.modify (·.push t)
  return (env, stats)

/-- Headers whose state could serve as the base of `closure`'s, most useful first: everything but the
last module when that is a statement module (the only module from its root: other statement modules
on the same library then share the base), the imports of the first module from a mutable root
(everything static below the first statement module), the header without its last import. -/
private def baseCandidates (rq : Req) (closure : Closure) : Array (Array Import) := Id.run do
  let mut cands : Array (Array Import) := #[]
  let add (cands : Array (Array Import)) (c : Array Import) : Array (Array Import) :=
    if c.isEmpty || c == rq.imports || cands.contains c then cands else cands.push c
  if let some last := closure.mods.back? then
    if !last.static && !closure.mods.pop.any (·.root == last.root) then
      if let some d := last.mainModule? then
        cands := add cands (rq.imports.filter (·.module != last.module) ++ d.imports)
  if let some m := closure.mods.find? (!·.static) then
    if let some d := m.mainModule? then cands := add cands d.imports
  if rq.imports.size > 1 then cands := add cands rq.imports.pop
  return cands

/-- What the import turn hands back. -/
private inductive Turn where
  | done (env : Environment) (stats : Stats)
  /-- A base is loaded now: derive from it, outside the turn. -/
  | derive (base : Base) (stats : Stats)

/-- The serialised part of a request. Full imports run initializers and set Lean's importing flag,
both process-wide, so there is one at a time. -/
private unsafe def inImportTurn (rq : Req) (closure : Closure) (stats : Stats) (tryDerive : Bool) :
    IO Turn := do
  let mut stats := stats
  if let some env ← heldState stats.identity then
    return .done env { stats with source := "memory" }
  if tryDerive then
    -- another request may have loaded a base while this one waited
    let mut base? ← findBase rq.envKey closure
    if base?.isNone && rq.cfg.autoBase then
      let n := closure.mods.size
      for cand in baseCandidates rq closure do
        let crq := { rq with imports := cand }
        let .ok c ← (walk rq.sp cand rq.level rq.static?).toBaseIO | continue
        let k := c.mods.size
        if k == 0 || k ≥ n || n - k > maxAppended n || closure.prefixFps[k - 1]! != c.fingerprint then continue
        let tb ← nowMs
        let cstats := startStats c (identityOf crq.key c) 0
        let .ok (env, cstats) ← (loadInTurn crq c cstats).toBaseIO | continue
        discard <| finish crq c env cstats
        stats := { stats with baseMs := (← nowMs) - tb, newInits := stats.newInits + cstats.newInits }
        base? ← findBase rq.envKey closure
        if base?.isSome then break
    if let some base := base? then return .derive base stats
  let (env, s) ← loadInTurn rq closure stats
  return .done env s

/-- Whether an appended module of `closure` over `base` has interpreted initializers that have not run in
this process. -/
private def pendingInits (base : Base) (closure : Closure) : IO Bool := do
  let ran ← interpretedModInits.get
  return (closure.mods.extract base.mods.size closure.mods.size).any fun m =>
    !ran.contains m.module && (m.mainModule?.any hasInitEntries || m.irData?.any hasInitEntries)

/-- Derives the state from `base`. Outside the import turn, unless an appended module has initializers
that still have to run: those run in the turn, with the importing flag set, as in a full import.
`.error`: not derivable; the caller imports in full. -/
private unsafe def deriveState (rq : Req) (closure : Closure) (stats : Stats) (base : Base) :
    IO (Except Stats (Environment × Stats)) := do
  let cfg := rq.cfg
  let identity := stats.identity
  let promise ← IO.Promise.new (α := Except String (Environment × Stats))
  let other? ← derivingRef.modifyGet fun m =>
    match m[identity]? with
    | some t => (some t, m)
    | none => (none, m.insert identity promise.result!)
  if let some t := other? then
    match ← IO.wait t with
    | .ok (env, s) => return .ok (env, { s with closureMs := stats.closureMs, waitMs := stats.waitMs })
    | .error why => return .error { stats with miss := why }
  derivingFromRef.modify fun m => m.insert base.identity (m.getD base.identity 0 + 1)
  try
    if let some env ← heldState identity then
      let r := (env, { stats with source := "memory" })
      promise.resolve (.ok r)
      return .ok r
    let initsBefore ← interpretedInits
    let mut stats := stats
    let run (holdsTurn : Bool) :=
      deriveEnv base closure rq.imports rq.opts rq.trustLevel cfg.continueScoped cfg.freeable holdsTurn
    let tw ← nowMs
    let (r, td, allocs0) ← if ← pendingInits base closure then
        inTurn importTail do
          let td ← nowMs
          let allocs0 ← IO.getNumHeartbeats
          let r ← (withInitBatch (closure.mods.map (·.module)) <| withImportingOnly (run true)).toBaseIO
          pure (r, td, allocs0)
      else
        let allocs0 ← IO.getNumHeartbeats
        pure (← (run false).toBaseIO, tw, allocs0)
    stats := { stats with
      waitMs := stats.waitMs + (td - tw), newInits := stats.newInits + ((← interpretedInits) - initsBefore) }
    match r with
    | .ok (.ok (env, info)) =>
      let mut info := info
      let mut env := env
      let mut source := "derived"
      if cfg.verify then
        let tv ← nowMs
        -- the full import for the comparison sets the importing flag: in the turn
        let diffs ← inTurn importTail do
          let full ← importFresh rq.imports closure rq.opts rq.trustLevel (leakEnv := false) rq.level
          let diffs ← compareStates (← verifyTmp cfg) env full
          pure (diffs, full)
        if diffs.1.isEmpty then
          info := { info with verify := "ok" }
        else
          verifyFailuresRef.modify (· + 1)
          info := { info with verify := "; ".intercalate (diffs.1.toList.take 40) }
          env ← if cfg.freeable then pure diffs.2 else Runtime.markPersistent diffs.2
          source := "import"
        info := { info with verifyMs := (← nowMs) - tv }
      let derived := source == "derived"
      -- every small allocation of this thread counts one heartbeat; a rerun extension has an entry
      -- array of its own in two views
      let allocs := (← IO.getNumHeartbeats) - allocs0
      let th ← nowMs
      let (held, bytes) ← hold cfg identity (if derived then base.identity else "") closure env none
        (16 * closure.mods.size * info.rerunCount) allocs
      if derived then touch base.identity
      stats := { stats with source, derive := some info, importMs := (← nowMs) - td, holdMs := (← nowMs) - th
                            stateBytes := bytes }
      let r ← finish rq closure held stats
      promise.resolve (.ok r)
      return .ok r
    | .ok (.error why) =>
      promise.resolve (.error s!"not derived: {why}")
      return .error { stats with miss := s!"not derived: {why}" }
    | .error e =>
      promise.resolve (.error s!"derivation failed: {e}")
      return .error { stats with miss := s!"derivation failed: {e}" }
  catch e =>
    promise.resolve (.error s!"derivation failed: {e}")
    throw e
  finally
    derivingRef.modify (·.erase identity)
    derivingFromRef.modify fun m =>
      let n := m.getD base.identity 0
      if n ≤ 1 then m.erase base.identity else m.insert base.identity (n - 1)

/-- Below this many appended modules a header is derived directly: that costs about what one module costs. -/
private def familyMinAppended : Nat := 8

/-- The header without its last module, and that header's closure, when its state would be a better base
than what is loaded: the last module is the header's last import, imported in full and by no other module
of the closure, so that the module list of the header that imports its imports instead is `closure`'s
without it. Its state is a base for every header that imports a sibling of that module (the problem
files of a package, which all import the package's umbrella module). Asked for when a loaded state is a
prefix of `closure` but more than `familyMinAppended` modules are appended (that state is then derived
from it, and initializers run only once), or when nothing loaded is a prefix but a loaded state of a
sibling is: only then, so that a header seen once (`import Mathlib` itself) does not pay for a second
state. -/
private unsafe def familyOf (rq : Req) (closure : Closure) : IO (Option (Req × Closure)) := do
  let n := closure.mods.size
  unless rq.family && n ≥ 2 do return none
  match ← findBase rq.envKey closure with
  | some best => unless best.mods.size + familyMinAppended < n do return none
  | none =>
    let fp := closure.prefixFps[n - 2]!
    let sibling := (← basesRef.get).any fun (k, size, _, _) b =>
      k == rq.envKey && size == n && b.parentFp == fp && isPrefixOf (b.mods.pop) closure.mods
    unless sibling do return none
  let some last := closure.mods.back? | return none
  unless rq.imports.back?.map (·.module) == some last.module && last.importAll && !last.isExported do
    return none
  let some d := last.mainModule? | return none
  let frq := { rq with imports := rq.imports.filter (·.module != last.module) ++ d.imports, family := false }
  let .ok c ← (walk rq.sp frq.imports rq.level rq.static?).toBaseIO | return none
  unless c.mods.size + 1 == n && closure.prefixFps[n - 2]! == c.fingerprint do return none
  return some (frq, c)

/-- `headerEnv` for a header whose closure is known, on a thread of its own. Not serialised: the
answer for a header this process already holds, and a derivation from a loaded state. Serialised: full
imports and images, and a derivation that runs initializers. -/
private unsafe def obtainWith (rq : Req) (closure : Closure) (closureMs : Nat) : IO (Environment × Stats) := do
  let identity := identityOf rq.key closure
  let mut stats := startStats closure identity closureMs
  if let some env ← heldState identity then
    return ← finish rq closure env { stats with source := "memory" }
  let mut tryDerive := rq.cfg.derive && rq.level == .private
  if tryDerive && rq.cfg.autoBase then
    if let some (frq, fclosure) ← familyOf rq closure then
      let tb ← nowMs
      if let .ok (_, fs) ← (obtainWith frq fclosure 0).toBaseIO then
        stats := { stats with
          baseMs := (← nowMs) - tb, newInits := stats.newInits + fs.newInits, baseSource := fs.source
          baseDerive := fs.derive }
  -- with images, an image of this header is preferred to a derivation: that order needs the turn
  if tryDerive && rq.cfg.dir?.isNone then
    if let some base ← findBase rq.envKey closure then
      match ← deriveState rq closure stats base with
      | .ok r => return r
      | .error s => stats := s; tryDerive := false
  for _ in [0:2] do
    let tw ← nowMs
    let turn ← inTurn importTail do
      let waited := (← nowMs) - tw
      inImportTurn rq closure { stats with waitMs := stats.waitMs + waited } tryDerive
    match turn with
    | .done env s => return ← finish rq closure env s
    | .derive base s =>
      match ← deriveState rq closure s base with
      | .ok r => return r
      | .error s => stats := s; tryDerive := false
  throw <| IO.userError "leanfast: import did not settle"

/-- `obtainWith` after the walk over the header's module files, which runs beside other requests. -/
private unsafe def obtain (rq : Req) : IO (Environment × Stats) := do
  let t0 ← nowMs
  let closure ← walk rq.sp rq.imports rq.level rq.static?
  obtainWith rq closure ((← nowMs) - t0)

/-! ### A cancelled check's own index build

Without installed indexes, stock `exact?`, `apply?` and `rw?` build the index of the imported declarations
on the check's behalf (`LazyDiscrTree.findImportMatches`), in a context of their own (`createTreeCtx`) that
has neither the check's cancel token nor a heartbeat limit: a check cancelled there goes on to the end of the
build (seconds, over Mathlib), and so do its pool tasks. Static link: the callers in libLean.a
(LibrarySearch, Rewrites) reach `findMatches` and `findMatchesExt` here through `-Wl,--wrap`
(lean/discrhook.c). While the check's token is not set nothing changes: the stock function runs with an
entry function that only tests the token first. Once it is set, every constant left is skipped, the
process-wide references are put back as they were before (no partial index for a later check), and the
check gets the interrupt that `checkInterrupted` throws. -/

/-- Index builds of a check that its cancel cut short (`cancellableBuild`), since the start. -/
initialize cutShortBuilds : IO.Ref Nat ← IO.mkRef 0

/-- `cutShortBuilds`. -/
def indexBuildsCutShort : BaseIO Nat := cutShortBuilds.get

@[extern "lf_dt_real_find_matches"]
private opaque realFindMatches {α : Type} (ref : @& IO.Ref (Option (Meta.LazyDiscrTree α)))
    (addEntry : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α)))
    (droppedKeys : List (List Meta.LazyDiscrTree.Key)) (constantsPerTask : Nat)
    (droppedEntriesRef : Option (IO.Ref (Option (Array α)))) (ty : Expr) : MetaM (Array α)

@[extern "lf_dt_real_find_matches_ext"]
private opaque realFindMatchesExt {α β : Type} (moduleTreeRef : Meta.LazyDiscrTree.ModuleDiscrTreeRef α)
    (ref : @& IO.Ref (Option (Meta.LazyDiscrTree α)))
    (addEntry : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α)))
    (droppedKeys : List (List Meta.LazyDiscrTree.Key)) (constantsPerTask : Nat)
    (droppedEntriesRef : Option (IO.Ref (Option (Array α)))) (adjustResult : Nat → α → β) (ty : Expr) :
    MetaM (Array β)

@[extern "lf_ix_first"] private opaque ixFirst (mask nonempty : UInt32) (branch pos : UInt64) : BaseIO UInt64
@[extern "lf_ix_open"] private opaque ixOpen (bit : UInt32) : BaseIO UInt8
@[extern "lf_ix_begin"] private opaque ixBegin (check : UInt64) : BaseIO Unit
@[extern "lf_ix_end"] private opaque ixEnd (check : UInt64) : BaseIO Unit
@[extern "lf_ix_mark"] private opaque ixMark (check : UInt64) (mask : UInt32) : BaseIO Unit

/-- Puts `f`'s cache entries into this thread's caches and draws its names. -/
private def mergeFirstUse (f : FirstUse) : MetaM Unit := do
  let m := f.metaCache
  modify fun s => { s with cache := {
    inferType := m.inferType.foldl (·.insert) s.cache.inferType
    funInfo := m.funInfo.foldl (·.insert) s.cache.funInfo
    synthInstance := m.synthInstance.foldl (·.insert) s.cache.synthInstance
    whnf := m.whnf.foldl (·.insert) s.cache.whnf
    defEqTrans := m.defEqTrans.foldl (·.insert) s.cache.defEqTrans
    defEqPerm := m.defEqPerm.foldl (·.insert) s.cache.defEqPerm } }
  let k := f.coreCache
  modifyThe Core.State fun s => { s with
    cache := { instLevelType := k.instLevelType.foldl (·.insert) s.cache.instLevelType
               instLevelValue := k.instLevelValue.foldl (·.insert) s.cache.instLevelValue }
    ngen := { s.ngen with idx := s.ngen.idx + f.ngen } }

/-- Leaves on the calling thread what stock's build of tree `bit` (1: `exact?`'s, 2: `rw?`'s; 0: nothing, to
measure) of the installed set leaves (`FirstUse`). -/
private def applyFirst (bit : UInt32) : MetaM Unit := do
  if bit == 0 then return
  let c := (← installedRef.get).charges
  let f := if bit == 1 then c.exact else c.rw
  mergeFirstUse f
  IO.addHeartbeats f.charge

/-- The tree `bit` of the installed set, as it was installed: stock's own build has evaluated no node yet. -/
private unsafe def installedTreeImpl {α : Type} (bit : UInt32) : BaseIO (Option (Meta.LazyDiscrTree α)) := do
  let x ← installedRef.get
  return if bit == 1 then unsafeCast x.exact else if bit == 2 then unsafeCast x.rw else none

@[implemented_by installedTreeImpl]
private opaque installedTree {α : Type} (bit : UInt32) : BaseIO (Option (Meta.LazyDiscrTree α))

/-- `findMatches` (Lean/Meta/LazyDiscrTree.lean) where `ref` holds an index: the same calls, with what
stock's build of tree `bit` leaves (`applyFirst`) where it would build it, and the search in the tree as
installed, whose nodes stock's fresh tree has to evaluate too (others may have evaluated those of `ref`'s).
`ref` gets the tree it leaves, as stock's build sets it (also over the tree of a build that ended first). -/
private def findMatchesExtFirst {α β : Type} (moduleTreeRef : Meta.LazyDiscrTree.ModuleDiscrTreeRef α)
    (ref : IO.Ref (Option (Meta.LazyDiscrTree α)))
    (addEntry : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α)))
    (droppedKeys : List (List Meta.LazyDiscrTree.Key)) (constantsPerTask : Nat)
    (droppedEntriesRef : Option (IO.Ref (Option (Array α)))) (adjustResult : Nat → α → β) (bit : UInt32)
    (ty : Expr) : MetaM (Array β) := do
  let moduleMatches ← Meta.LazyDiscrTree.findModuleMatches moduleTreeRef ty
  applyFirst bit
  let installed ← installedTree bit
  let src ← if installed.isSome then IO.mkRef installed else pure ref
  let importMatches ← Meta.LazyDiscrTree.findImportMatches src addEntry droppedKeys constantsPerTask
    droppedEntriesRef ty
  if installed.isSome then ref.set (← src.get)
  return Array.mkEmpty (moduleMatches.size + importMatches.size)
          |> moduleMatches.appendResultsAux (f := adjustResult)
          |> importMatches.appendResultsAux (f := adjustResult)

private def findMatchesFirst {α : Type} (ref : IO.Ref (Option (Meta.LazyDiscrTree α)))
    (addEntry : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α)))
    (droppedKeys : List (List Meta.LazyDiscrTree.Key)) (constantsPerTask : Nat)
    (droppedEntriesRef : Option (IO.Ref (Option (Array α)))) (bit : UInt32) (ty : Expr) : MetaM (Array α) := do
  let moduleTreeRef ← Meta.LazyDiscrTree.createModuleTreeRef addEntry droppedKeys droppedEntriesRef
  let incPrio _ v := v
  findMatchesExtFirst moduleTreeRef ref addEntry droppedKeys constantsPerTask droppedEntriesRef incPrio bit ty

/-- Runs the stock function `run` given `addEntry`. When `ref` holds an index: the check's first use of an
installed one (bit `bit` of `lf_ix_first`) runs `first bit` instead (`measure`: always, `first 0`).
Otherwise the stock function builds the index, stoppable unless the check has no token: see the section's
comment. Counts the builds a cancel cut short. -/
@[inline] private def cancellableBuild {α γ : Type} (ref : IO.Ref (Option (Meta.LazyDiscrTree α)))
    (droppedEntriesRef : Option (IO.Ref (Option (Array α))))
    (addEntry : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α))) (bit : UInt32)
    (measure : Bool) (run : (Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α))) → MetaM γ)
    (first : UInt32 → MetaM γ) : MetaM γ := do
  let before ← ref.get
  -- another reference than the two installed ones (a library's own index) is not charged
  let bit : UInt32 := if unsafe ptrAddrUnsafe ref == ptrAddrUnsafe exactIndexRef then bit
    else if unsafe ptrAddrUnsafe ref == ptrAddrUnsafe rwIndexRef then bit else 0
  if before.isSome then
    if measure then return ← first 0
    if bit == 0 || (← ixOpen bit) == 0 then return ← run addEntry
    -- where stock's build would run: `lf_ix_first`
    let env ← getEnv
    let branch : UInt64 := if Elab.async.get (← getOptions) then
      match env.asyncPrefix? with | some n => hash n ||| 1 | none => 0 else 0
    let pos := (← getRef).getPos?.map (·.byteIdx) |>.getD 0
    let n ← ixFirst bit bit branch pos.toUInt64
    return ← if n == 0 then run addEntry else first bit
  if bit != 0 then discard <| ixFirst bit 0 0 0
  let some tk := (← readThe Core.Context).cancelTk? | run addEntry
  let droppedBefore ← droppedEntriesRef.mapM (·.get)
  let add : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α)) := fun c i => do
    if ← tk.isSet then return #[] else addEntry c i
  let r ← run add
  if ← tk.isSet then
    ref.set before
    if let (some d, some v) := (droppedEntriesRef, droppedBefore) then d.set v
    cutShortBuilds.modify (· + 1)
    throwInterruptException
  return r

private def findMatchesHooked {α : Type} (measure : Bool) (ref : IO.Ref (Option (Meta.LazyDiscrTree α)))
    (addEntry : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α)))
    (droppedKeys : List (List Meta.LazyDiscrTree.Key)) (constantsPerTask : Nat)
    (droppedEntriesRef : Option (IO.Ref (Option (Array α)))) (ty : Expr) : MetaM (Array α) :=
  cancellableBuild ref droppedEntriesRef addEntry 1 measure
    (fun add => realFindMatches ref add droppedKeys constantsPerTask droppedEntriesRef ty)
    (fun b => findMatchesFirst ref addEntry droppedKeys constantsPerTask droppedEntriesRef b ty)

private def findMatchesExtHooked {α β : Type} (measure : Bool) (moduleTreeRef : Meta.LazyDiscrTree.ModuleDiscrTreeRef α)
    (ref : IO.Ref (Option (Meta.LazyDiscrTree α)))
    (addEntry : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α)))
    (droppedKeys : List (List Meta.LazyDiscrTree.Key)) (constantsPerTask : Nat)
    (droppedEntriesRef : Option (IO.Ref (Option (Array α)))) (adjustResult : Nat → α → β) (ty : Expr) :
    MetaM (Array β) :=
  cancellableBuild ref droppedEntriesRef addEntry 2 measure
    (fun add => realFindMatchesExt moduleTreeRef ref add droppedKeys constantsPerTask droppedEntriesRef adjustResult ty)
    (fun b => findMatchesExtFirst moduleTreeRef ref addEntry droppedKeys constantsPerTask droppedEntriesRef
      adjustResult b ty)

set_option compiler.ignoreBorrowAnnotation true in
@[export lf_dt_find_matches]
private def findMatchesStoppable {α : Type} (ref : IO.Ref (Option (Meta.LazyDiscrTree α)))
    (addEntry : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α)))
    (droppedKeys : List (List Meta.LazyDiscrTree.Key)) (constantsPerTask : Nat)
    (droppedEntriesRef : Option (IO.Ref (Option (Array α)))) (ty : Expr) : MetaM (Array α) :=
  findMatchesHooked false ref addEntry droppedKeys constantsPerTask droppedEntriesRef ty

set_option compiler.ignoreBorrowAnnotation true in
@[export lf_dt_find_matches_ext]
private def findMatchesExtStoppable {α β : Type} (moduleTreeRef : Meta.LazyDiscrTree.ModuleDiscrTreeRef α)
    (ref : IO.Ref (Option (Meta.LazyDiscrTree α)))
    (addEntry : Name → AsyncConstantInfo → MetaM (Array (Meta.LazyDiscrTree.InitEntry α)))
    (droppedKeys : List (List Meta.LazyDiscrTree.Key)) (constantsPerTask : Nat)
    (droppedEntriesRef : Option (IO.Ref (Option (Array α)))) (adjustResult : Nat → α → β) (ty : Expr) :
    MetaM (Array β) :=
  findMatchesExtHooked false moduleTreeRef ref addEntry droppedKeys constantsPerTask droppedEntriesRef adjustResult ty

/-! ### What a first use costs

Stock builds an index on a file's first use of it, on the thread that uses it (`findImportMatches`,
`symbolFrequencyMap`, `sineQuaNonTriggerMap`), and the small allocations of that build are heartbeats of
that thread: a `maxHeartbeats` limit counts them. With a set installed nothing is built, so the thread
that makes a check's first use of an installed index is charged what stock's build costs instead
(lean/discrhook.c `lf_ix_first`; the check's uses are counted per pass, `IndexUse.beginPass`). So is a use
that in stock would start before that build ends, and build the index again: a theorem body runs beside
the commands after it (`lf_ix_first` places the uses on stock's clock, with the build's time measured
here). A theorem body inherits its spawning command's accumulated build time as well as any pool wait.
The window is the measured stock call's time, never the total time spent computing the charges.
The cost is measured once per set, over the set's environment, by running what stock runs: its own
`findMatches` and `findMatchesExt` with empty references, against the calls a check makes on the installed
set (`findMatchesHooked`), each in a `MetaM` of its own; and the calls of the two maps' builds
(`lf_ix_measure_fold`). The two trees' builds also evaluate the entries under the dropped keys in the
using thread's `MetaM`: they draw names and fill its caches, which the rest of the file then finds filled
(fewer heartbeats, other names of metavariables in messages); `applyFirst` does the same, and putting the
entries into the thread's own caches costs what it costs stock to put them there. A charged use searches
the tree as installed, as stock searches its fresh one. -/

@[extern "lf_ix_wrapped"] private opaque ixWrapped : Unit → UInt8

@[extern "lf_ix_set_measuring"] private opaque ixSetMeasuring (on : UInt8) : BaseIO Unit

@[extern "lf_ix_measure_fold"] private opaque ixMeasureFold {σ : Type} (which : UInt32)
    (ext : @& PersistentEnvExtension σ Empty (Array (Array σ))) (env : @& Environment) : BaseIO UInt64

/-- `act` after `setup`, in a `MetaM` of its own over `env`: the heartbeats it allocates on this thread, and the
caches and the name generator's counter it leaves. -/
private def measured (env : Environment) (setup : MetaM σ) (act : σ → MetaM β) :
    IO (Nat × Meta.Cache × Core.Cache × Nat) := do
  let m : MetaM (Nat × Meta.Cache × Core.Cache × Nat) := do
    let x ← setup
    let h0 ← IO.getNumHeartbeats
    discard <| act x
    let n := (← IO.getNumHeartbeats) - h0
    return (n, (← get).cache, (← getThe Core.State).cache, (← getNGen).idx)
  let ctx : Core.Context := { fileName := "<leanfast index>", fileMap := default, maxHeartbeats := 0 }
  let (r, _) ← (m.run' {} {}).toIO ctx { env }
  return r

/-- Stock's use (`a`) against the check's (`b`): the entries of `a`'s caches that `b`'s lack. -/
private def firstUseOf (a b : Nat × Meta.Cache × Core.Cache × Nat) : FirstUse :=
  let (n1, m1, k1, i1) := a
  let (n2, m2, k2, i2) := b
  let diff {κ ν} [BEq κ] [Hashable κ] (x y : PersistentHashMap κ ν) : PersistentHashMap κ ν :=
    x.foldl (init := {}) fun r k v => if y.contains k then r else r.insert k v
  { charge := n1 - n2, ngen := i1 - i2
    metaCache := { inferType := diff m1.inferType m2.inferType, funInfo := diff m1.funInfo m2.funInfo
                   synthInstance := diff m1.synthInstance m2.synthInstance, whnf := diff m1.whnf m2.whnf
                   defEqTrans := diff m1.defEqTrans m2.defEqTrans, defEqPerm := diff m1.defEqPerm m2.defEqPerm }
    coreCache := { instLevelType := diff k1.instLevelType k2.instLevelType
                   instLevelValue := diff k1.instLevelValue k2.instLevelValue } }

private def symbolFrequencyExt : PersistentEnvExtension (NameMap Nat) Empty (Array (Array (NameMap Nat))) :=
  private_decl% Lean.LibrarySuggestions.SymbolFrequency Lean.LibrarySuggestions.symbolFrequencyExt

private def sineQuaNonExt : PersistentEnvExtension (NameMap (List (Name × Float))) Empty
    (Array (Array (NameMap (List (Name × Float))))) :=
  private_decl% Lean.LibrarySuggestions.SineQuaNon Lean.LibrarySuggestions.SineQuaNon.sineQuaNonExt

/-- What stock's first use of each index of `x` costs the using thread, over `env` (`x`'s environment). The
two trees: stock's whole call from empty references against the check's call on `x`, for a target that
no root matches (nothing of `x` is evaluated). All 0 without the hooks (no static link). -/
private def measureCharges (env : Environment) (x : LibraryIndexes) : IO IndexCharges := do
  if ixWrapped () == 0 then return {}
  let ty := mkRawNatLit 0
  let lsKeys := Meta.LibrarySearch.droppedKeys
  let t0 ← IO.monoNanosNow
  let exactStock ← do
    let ref ← IO.mkRef none
    let d ← IO.mkRef none
    ixSetMeasuring 1
    try
      measured env (pure ()) fun _ =>
        realFindMatches ref lsAddImport lsKeys constantsPerImportTask (some d) ty
    finally ixSetMeasuring 0
  let exactNs := (← IO.monoNanosNow) - t0
  let exactOurs ← do
    let ref ← IO.mkRef x.exact
    let d ← IO.mkRef x.star
    measured env (pure ()) fun _ =>
      findMatchesHooked true ref lsAddImport lsKeys constantsPerImportTask (some d) ty
  let rwKeys := Meta.Rewrites.droppedKeys
  let mod := Meta.LazyDiscrTree.createModuleTreeRef rwAddImport rwKeys
  let t0 ← IO.monoNanosNow
  let rwStock ← do
    let ref ← IO.mkRef none
    measured env mod fun m =>
      realFindMatchesExt m ref rwAddImport rwKeys constantsPerImportTask none Meta.Rewrites.incPrio ty
  let rwNs := (← IO.monoNanosNow) - t0
  let rwOurs ← do
    let ref ← IO.mkRef x.rw
    measured env mod fun m =>
      findMatchesExtHooked true m ref rwAddImport rwKeys constantsPerImportTask none Meta.Rewrites.incPrio ty
  -- the heartbeats of putting the entries into empty caches are in both stock's and `applyFirst`'s
  let net (f : FirstUse) (ns : Nat) : IO FirstUse := do
    let (n, _) ← measured env (pure ()) fun _ => mergeFirstUse f
    return { f with charge := f.charge - n, ns }
  return { exact := ← net (firstUseOf exactStock exactOurs) exactNs
           rw := ← net (firstUseOf rwStock rwOurs) rwNs
           symbolFrequency := (← ixMeasureFold 0 symbolFrequencyExt env).toNat
           sineQuaNon := (← ixMeasureFold 1 sineQuaNonExt env).toNat }

/-! ## Library-search indexes per header state

Built ahead by `primeIndexes` (with `Config.primeIndexes`, in the background for every header state this
module makes), kept per state identity, extended rather than rebuilt for a derived state, and counted in
the state's `Held.bytes`. The tactics read them from process-wide references, so installing them
(`installIndexes`) is right only while no check of another header that can reach `exact?`, `apply?`,
`rw?` or the premise selectors runs: see section I of docs/import-report.md.

A set is shared: whoever first takes its promise (in `indexSetsRef`) builds it, and everyone else waits.
So the builder is never a check's own thread, which may be cancelled or stopped by force (priming
threads, and dedicated tasks for `IndexUse.fetch` and `awaitIndexes`). Its work does not look at any
check's cancel. It resolves the promise on every path, and it never waits for a promise of its own key. -/

/-- Estimated bytes of the persistent index sets (`Config.freeable` off) built in this process: never given
back, and not part of any state's `Held.bytes`. No set is built beyond `Config.indexBudget`; a check of
such a state builds its own. A freeable state's set is counted in its `Held.bytes` instead. -/
initialize indexBytesRef : IO.Ref Nat ← IO.mkRef 0

/-- `indexBytesRef`. -/
def indexBytes : BaseIO Nat := indexBytesRef.get

/-- Index sets by `setKey`. -/
initialize indexSetsRef : IO.Ref (Std.HashMap String (Task (Except IO.Error IndexSet))) ← IO.mkRef {}

/-- A state's identity without the import list as written: two headers that list the same modules
differently (`import Init` before `import Mathlib`, or not) and import the same ones in the same order
have the same fingerprint (module names, flags and files, in module order) and share one set. -/
private def setKey (identity : String) : String :=
  -- the identity starts with the header key, which starts with the imports (no `|` in a module name)
  identity.dropWhile (· != '|') |>.toString

/-- Private bytes per index entry: an entry holds the conclusion of its constant made again over fresh
metavariables. Measured 1.3 KB (synthetic library) to 2.0 KB (`import Lean`). -/
private def bytesPerIndexEntry : Nat := 1500

/-- States whose indexes a check has waited for, by `setKey`. -/
initialize indexesAskedRef : IO.Ref (Std.HashSet String) ← IO.mkRef {}

/-- Callers waiting in a foreground `primeIndexes` (a check, or the warm-up). -/
initialize indexWaitersRef : IO.Ref Nat ← IO.mkRef 0

/-- How a background build of `identity` runs its next chunk: on its own thread (false), or in the pool
(true) once a check asks for that state or any caller waits for indexes, which may hang on this build
through a base or a promise it holds. -/
private def primingInPool (identity : String) : BaseIO Bool := do
  return (← indexesAskedRef.get).contains (setKey identity) || (← indexWaitersRef.get) > 0

/-- The check the calling thread works for in a host that counts memory by thread (embed/src/threadmem.rs);
0 without one. -/
@[extern c inline "({ extern uint64_t lf_tm_current(void) __attribute__((weak)); lf_tm_current ? lf_tm_current() : (uint64_t)0; })"]
private opaque currentCheck : BaseIO UInt64

/-- The check that wants what the calling thread asks for (embed/src/engine.rs `lf_check_asker`): the one
it works for, else the one whose header pass it runs (which works for no check); 0 without such a host. -/
@[extern c inline "({ extern uint64_t lf_check_asker(void) __attribute__((weak)); lf_check_asker ? lf_check_asker() : (uint64_t)0; })"]
private opaque currentAsker : BaseIO UInt64

/-- `currentAsker` for a caller that hands the asker to work on another thread (`headerEnv`'s `asker?`). -/
def askerNow : BaseIO UInt64 := currentAsker

/-- The calling thread works for check `id` (0: none) from now on, and so do the tasks it starts. -/
@[extern c inline "({ extern uint64_t lf_tm_switch(uint64_t) __attribute__((weak)); lf_tm_switch ? lf_tm_switch(#1) : (uint64_t)0; })"]
private opaque switchCheck (id : UInt64) : BaseIO UInt64

/-- Whether check `id`'s cancel was requested (embed/src/engine.rs); false without such a host. -/
@[extern c inline "({ extern uint8_t lf_check_cancelled(uint64_t) __attribute__((weak)); lf_check_cancelled ? lf_check_cancelled(#1) : (uint8_t)0; })"]
private opaque checkCancelled (id : UInt64) : BaseIO Bool

/-- `act` as work of no check: a build of indexes, which every later check of its state shares, is not the
work of the check that happened to start it (its memory is the engine's, `Held.bytes` or `indexBytesRef`).
Otherwise the check's threads would include it: its figure would hold the build, and the threads of a given-up
check are parked at their next allocation. -/
private def asNoCheck (act : IO α) : IO α := do
  discard <| switchCheck 0
  act

/-- The checks that queued or asked for each state's set while it was not built, by `setKey` (0: one that
is not a check, the warm-up or a test, which wants it for good). -/
initialize primeAskersRef : IO.Ref (Std.HashMap String (Array UInt64)) ← IO.mkRef {}

/-- At most this many askers are remembered per state; one more makes it wanted for good (0). -/
private def maxAskers : Nat := 64

private def noteAsker (key : String) (id : UInt64) : BaseIO Unit :=
  primeAskersRef.modify fun m =>
    let a := m.getD key #[]
    if a.contains id || a.contains 0 then m
    else m.insert key (if a.size ≥ maxAskers then a.push 0 else a.push id)

/-- A build of the set of `identity` that nobody wants any more: every check that queued or asked for it
was cancelled (none of them was something else), so it is stopped between chunks rather than finished for
nobody. A check of the state that comes later queues it again. -/
private def primeUnwanted (identity : String) : BaseIO Bool := do
  let some a := (← primeAskersRef.get)[setKey identity]? | return false
  if a.isEmpty || a.contains 0 then return false
  a.allM checkCancelled

/-- `LEANFAST_INDEX_LOG`: one line per index set built (event "prime"), or not built. -/
private def logPrime (identity : String) (background : Bool) (fields : List (String × Json)) : BaseIO Unit := do
  let some log := (← configRef.get).indexLog? | return
  let line := Json.mkObj ([("event", toJson "prime"), ("state", toJson identity),
    ("background", toJson background)] ++ fields)
  discard <| (do (← IO.FS.Handle.mk log .append).putStrLn line.compress : IO Unit).toBaseIO

/-- The indexes of the state `identity`, built now if they are not (on the calling thread, which waits for
the base's first; a second caller waits for the first). `none`: no such state, or the build failed or
could not index some constant (then a check builds them itself, as stock does).
`background`: priming, on a thread of `Config.primeThreads`: the chunks one after another on that thread,
whatever runs meanwhile, so that it never holds the shared task pool; once a check asks for the same state
(or any caller waits for indexes) the remaining chunks run on threads of their own, `chunkCap` at a time. -/
partial def primeIndexes (identity : String) (background : Bool := false) (asker : UInt64 := 0) :
    IO (Option IndexSet) := do
  if background then return ← primeIndexesCore identity true
  indexWaitersRef.modify (· + 1)
  try primeIndexesCore identity false finally indexWaitersRef.modify (· - 1)
where
 primeIndexesCore (identity : String) (background : Bool) : IO (Option IndexSet) := do
  -- a state of the heap, or one mapped from an image (a full import: no base)
  let h? : Option (Environment × String) ← do
    if let some h := (← heapRef.get)[identity]? then pure (some (h.env, h.base))
    else pure <| (← imagesRef.get)[identity]?.map fun li => (li.payload.env, "")
  let some (henv, hbase) := h? | do
    logPrime identity background [("error", toJson "no such state")]
    return none
  -- The set is keyed by the modules (`setKey`), and a state derived without new modules (an import list
  -- that names modules the base already has) shares its base's key. Built from such a base, this build
  -- would wait for its own promise: the base used is the nearest one with other modules.
  let heap ← heapRef.get
  let mut hbase := hbase
  let mut seen : Std.HashSet String := {}
  while !hbase.isEmpty && setKey hbase == setKey identity && !seen.contains hbase do
    seen := seen.insert hbase
    hbase := (heap[hbase]?.map (·.base)).getD ""
  unless background do
    -- the whole base chain: a priming thread that holds the promise of `identity` may be building a base
    let heap ← heapRef.get
    let mut ids := #[identity]
    let mut b := hbase
    while !b.isEmpty && !ids.contains b do
      ids := ids.push b
      b := (heap[b]?.map (·.base)).getD ""
    indexesAskedRef.modify fun s => ids.foldl (·.insert <| setKey ·) s
    for i in ids do noteAsker (setKey i) asker
  let promise ← IO.Promise.new (α := Except IO.Error IndexSet)
  -- `result!` only when this call builds: it is a task on `promise`, and when a promise is dropped
  -- unresolved (another caller builds) such a task runs at once, on the dropping thread, and blocks
  -- for ever in `Option.getOrBlock!`
  let got ← indexSetsRef.modifyGet fun m => match m[setKey identity]? with
    | some t => (Sum.inl t, m)
    | none => let mine := promise.result!; (Sum.inr mine, m.insert (setKey identity) mine)
  let mine ← match got with
    | .inl t =>
      return match ← IO.wait t with
        | .ok s => if s.failures == 0 then some s else none
        | .error _ => none
    | .inr mine => pure mine
  let r ← (do
    if (← indexBytesRef.get) ≥ (← configRef.get).indexBudget then
      throw <| IO.userError "the budget of library-search indexes is used up"
    let base? ← if hbase.isEmpty then pure none else primeIndexes hbase background asker
    -- tests only (tests/test_stall.py, test_index_wait_kill.py): the build takes this much longer, at
    -- work on this thread, mostly in its own code (a thread stopped by force is stopped outside libc)
    if let some ms := (← IO.getEnv "LEANFAST_TEST_SLOW_INDEX_MS").bind (·.toNat?) then
      let stopAt := (← IO.monoMsNow) + ms
      let mut x : UInt64 := 1
      while (← IO.monoMsNow) < stopAt do
        for _ in [0:200000] do x := x * 6364136223846793005 + 1
      if x == 0 then IO.eprint ""
    let before ← privateBytes
    if ← primeUnwanted identity then throw <| IO.userError primeStoppedMsg
    let s ← buildIndexSet henv base? (par := if background then primingInPool identity else pure true)
      (stop := primeUnwanted identity)
    let after ← privateBytes
    -- Stock's full build measures caller-local caches and names too; the chunked/derived build cannot.
    -- Transient, and not part of what the set holds (`after`).
    let t1 ← IO.monoMsNow
    let charges ← if s.failures == 0 then measureCharges henv s.indexes else pure {}
    let s := { s with indexes := { s.indexes with charges } }
    logPrime identity background [("ms", toJson s.ms), ("src", toJson (if s.derived then "derived" else "built")),
      ("entries", toJson s.entries), ("failures", toJson s.failures),
      -- Process growth around this build only; concurrent work and allocator reuse can affect it.
      ("bytes", toJson (match before, after with
        | some b, some a => some (a - b)
        | _, _ => (none : Option Nat))),
      ("bytesKind", toJson "process-private-growth"),
      ("askers", toJson ((← primeAskersRef.get).getD (setKey identity) #[])),
      ("chargeMs", toJson ((← IO.monoMsNow) - t1)),
      ("charges", toJson [charges.exact.charge, charges.rw.charge, charges.symbolFrequency, charges.sineQuaNon]),
      ("ngen", toJson [charges.exact.ngen, charges.rw.ngen]),
      ("buildMs", toJson [charges.exact.ns / 1000000, charges.rw.ns / 1000000])]
    -- Every check of the state reads it: no reference counts, so it is never freed (`indexBytesRef`).
    -- Only over a persistent environment: the set shares names and terms with it, and marking walks
    -- into every counted object it reaches, which in a freeable environment other threads count too.
    -- Otherwise it is marked multi-threaded here, before `promise` makes it reachable to other threads.
    let persistent := !(← configRef.get).freeable
    let s ← if persistent then unsafe Runtime.markPersistent s else Runtime.markMultiThreaded s
    return (s, before, after, persistent)).toBaseIO
  promise.resolve (r.map (·.1))
  match r with
  | .ok (s, before, after, persistent) =>
    primeAskersRef.modify (·.erase (setKey identity))
    let own := s.entries - ((← indexSetsRef.get)[setKey hbase]?.bind (·.get.toOption) |>.map (·.entries) |>.getD 0)
    -- a derived set copies the base's array of tries and the entry arrays of the roots it adds to: more
    -- than its own entries, which the growth of the process shows (other threads grow it too, hence the cap)
    let grown := match before, after with
      | some b, some a => min (a - b) (bytesPerIndexEntry * s.entries)
      | _, _ => 0
    let bytes := max (bytesPerIndexEntry * own) grown
    -- a set of a state mapped from an image is never let go either: images stay mapped
    if persistent || (← imagesRef.get).contains identity then
      indexBytesRef.modify (· + bytes)
    else if (match (← indexSetsRef.get)[setKey identity]? with
        | some (t : Task (Except IO.Error IndexSet)) => unsafe ptrAddrUnsafe t == ptrAddrUnsafe mine
        | none => false) then
      -- counted, freed with the last state of its key (`releaseUnsafe`)
      heapRef.modify fun m =>
        let holder := if m.contains identity then some identity else
          m.fold (fun a id _ => a <|> if setKey id == setKey identity then some id else none) none
        match holder.bind fun id => m[id]?.map (id, ·) with
        | some (id, h') => m.insert id { h' with bytes := h'.bytes + bytes }
        | none => m
    -- else its state was released while it was built, and its key with it: nothing holds the set. It was
    -- counted in `indexBytesRef` before, never given back, and so took the budget (`Config.indexBudget`)
    -- of sets that are kept (locally 2922 MB counted after 260 checks of 110 headers, 644 MB live)
    return if s.failures == 0 then some s else none
  | .error e =>
    logPrime identity background [("error", toJson (toString e)),
      ("askers", toJson ((← primeAskersRef.get).getD (setKey identity) #[]))]
    -- stopped for nobody (`primeUnwanted`): a later check of the state builds it again
    if ((toString e).splitOn primeStoppedMsg).length > 1 then
      indexSetsRef.modify (·.erase (setKey identity))
      primeAskersRef.modify (·.erase (setKey identity))
    return none

/-- States waiting for a priming thread, and the number of priming threads running. -/
initialize primeQueueRef : IO.Ref (Array String × Nat) ← IO.mkRef (#[], 0)

/-- Takes the next queued state, or ends this priming thread (false) when there is none. -/
private def nextPrimeJob : BaseIO (Option String) :=
  primeQueueRef.modifyGet fun (q, n) =>
    if q.isEmpty then (none, (q, n - 1)) else (some q[0]!, (q.extract 1 q.size, n))

private partial def primeWorker : IO Unit := do
  let some id ← nextPrimeJob | return
  discard <| (primeIndexes id (background := true)).toBaseIO
  primeWorker

/-- Queues `identity` for priming; a priming thread (at most `Config.primeThreads`) takes it. Returns at
once. -/
def startPrimeIndexes (identity : String) (asker : UInt64) : IO Unit := do
  let key := setKey identity
  if let some t := (← indexSetsRef.get)[key]? then
    unless ← IO.hasFinished t do noteAsker key asker
    return
  noteAsker key asker
  let threads := max 1 (← configRef.get).primeThreads
  let spawn ← primeQueueRef.modifyGet fun (q, n) =>
    let q := if q.any (setKey · == key) then q else q.push identity
    if n < threads then (true, (q, n + 1)) else (false, (q, n))
  if spawn then discard <| IO.asTask (prio := .dedicated) (asNoCheck primeWorker)

/-- Index sets queued for priming, and being built (by priming or for a check). -/
def indexSetsPending : BaseIO (Nat × Nat) := do
  let queued := (← primeQueueRef.get).1.size
  let mut building := 0
  for (_, t) in (← indexSetsRef.get).toList do
    unless ← IO.hasFinished t do building := building + 1
  return (queued, building)

/-- Waits until no index set is queued or being built (the end of a server's warm-up). -/
partial def awaitAllIndexes : IO Unit := do
  let ts := (← indexSetsRef.get).toList.map (·.2)
  let mut waited := false
  for t in ts do
    unless ← IO.hasFinished t do
      discard <| IO.wait t
      waited := true
  let (q, b) ← indexSetsPending
  if q == 0 && b == 0 then return
  -- a queued state becomes a task when a priming thread takes it
  unless waited do IO.sleep 20
  awaitAllIndexes

/-- The indexes of `identity` when they are built, without waiting. -/
def indexesFor (identity : String) : IO (Option LibraryIndexes) := do
  let some t := (← indexSetsRef.get)[setKey identity]? | return none
  unless ← IO.hasFinished t do return none
  return match t.get with
    | .ok s => if s.failures == 0 then some s.indexes else none
    | .error _ => none

/-- Installs the built indexes of `identity` for the next check (`setLibraryIndexes`); false when they are
not built yet, and then nothing changes. -/
def installIndexes (identity : String) : IO Bool := do
  let some x ← indexesFor identity | return false
  setLibraryIndexes x
  return true

/-- After a check on indexes installed by `installIndexes identity`, when no check of another header
has run meanwhile: keeps the two trees as that check left them, refined where it looked, for the next
check. The list of star-keyed lemmas is not taken over (it holds the check's own lemmas). -/
def keepIndexes (identity : String) : IO Unit := do
  let some t := (← indexSetsRef.get)[setKey identity]? | return
  unless ← IO.hasFinished t do return
  let .ok s := t.get | return
  let cur ← getLibraryIndexes
  let some exact := cur.exact | return
  let some rw := cur.rw | return
  indexSetsRef.modify (·.insert (setKey identity) (.pure (.ok { s with indexes := { s.indexes with exact, rw } })))

/-- After a check on indexes installed by `installIndexes identity`: whether the list of star-keyed lemmas
is still the one installed, that is, the check added none of its own. False: the check may have tried
those lemmas in another order than stock (see the section's comment); check it again on indexes it builds
itself (`setLibraryIndexes {}`) to be sure. -/
def starLemmasUnchanged (identity : String) : IO Bool := do
  let some x ← indexesFor identity | return false
  let now ← starIndexRef.get
  return match now, x.star with
    | some a, some b => unsafe ptrAddrUnsafe a == ptrAddrUnsafe b
    | _, _ => false

/-! ### Who may use the installed indexes

A check runs a command that can reach the indexes (`usesIndexes`) holding them: shared with checks of the
same header state, never at the same time as a check of another (`lockIndexes`). Commands that cannot
reach them take no lock; afterwards it is checked that they did not (`IndexUse.beforeCommand`). -/

/-- A table that Lean or a library keeps process-wide and fills from the environment of the first file that
uses it. The library-search indexes are installed per header state; a table given here is emptied when a
check of another header state takes the lock, and that check fills it again. -/
structure LazyTable where
  name  : String
  /-- Syntax kinds whose elaboration uses it. -/
  kinds : Array SyntaxNodeKind := #[]
  /-- Atoms or identifiers whose presence in a command counts as use. -/
  words : Array String := #[]
  /-- Changes when the table is filled or replaced. -/
  tag   : BaseIO USize
  /-- Back to unfilled. -/
  reset : BaseIO Unit

/-- Syntax that reaches the library-search indexes and the premise selectors: `exact?`, `apply?`, `rw?`,
`exact?%`, `suggestions`, `try?`; any `suggestions` identifier (`grind +suggestions`, `simp? +suggestions`);
Mathlib's `hint` (it runs the registered `exact?`) and `observe`. -/
def indexKinds : Array SyntaxNodeKind := #[`Lean.Parser.Tactic.exact?, `Lean.Parser.Tactic.apply?,
  `Lean.Parser.Tactic.rewrites?, `Lean.Parser.Syntax.exact?, `Lean.Parser.Tactic.suggestions,
  `Lean.Parser.Tactic.tryTrace, `Lean.Parser.Tactic.tryTraceWith,
  `Mathlib.Tactic.Hint.hintStx, `Mathlib.Tactic.LibrarySearch.observe]

def indexWords : Array String := #["suggestions", "observe?"]

initialize lazyTablesRef : IO.Ref (Array LazyTable) ← IO.mkRef #[]

def registerLazyTable (t : LazyTable) : BaseIO Unit :=
  lazyTablesRef.modify fun a => if a.any (·.name == t.name) then a else a.push t

/-- Library tables found by name (`registerNamedTables`): the declaration that holds an `IO.Ref`, the field
of its structure that is the reference (`none`: the declaration is), and the words that reach it. -/
def namedTables : Array (Name × Option Nat × Array String) := #[
  -- Batteries `DeclCache`: field 0 is its `Cache`, an `IO.Ref (MetaM α ⊕ Task _)`
  (`Mathlib.Tactic.Find.findDeclsPerHead, some 0, #["#find", "find"])]

private unsafe def tagOfUnsafe {α : Type} (a : α) : USize := ptrAddrUnsafe a
@[implemented_by tagOfUnsafe] private opaque tagOf {α : Type} (a : α) : USize

@[extern c inline "({ lean_object * r = lean_ctor_get(#1, lean_unbox(#2)); lean_inc(r); r; })"]
private opaque ctorField (o : @& NonScalar) (i : @& Nat) : NonScalar

private unsafe def registerNamedUnsafe (env : Environment) (decl : Name) (field? : Option Nat)
    (words : Array String) : IO Unit := do
  let v ← IO.ofExcept <| env.evalConst NonScalar {} decl (checkMeta := false)
  let ref : IO.Ref NonScalar := match field? with
    | none => unsafeCast v
    | some i => unsafeCast (ctorField v i)
  -- what it holds now is "unfilled": registration comes before the first command of any check
  let init ← ref.get
  registerLazyTable { name := decl.toString, words
                      tag := do return tagOf (← ref.get), reset := ref.set init }

/-- Registers the tables of `namedTables` that `env` declares and this process has initialized. Call it
before the first command of a check under `env`. -/
def registerNamedTables (env : Environment) : IO Unit := do
  let have_ ← lazyTablesRef.get
  for (decl, field?, words) in namedTables do
    if env.contains decl && !have_.any (·.name == decl.toString) then
      try unsafe registerNamedUnsafe env decl field? words catch _ => pure ()

private partial def mentions (kinds : Std.HashSet SyntaxNodeKind) (words : Std.HashSet String) : Syntax → Bool
  | .node _ k args => kinds.contains k || args.any (mentions kinds words)
  | .atom _ v => words.contains v
  | .ident _ _ n _ => words.contains n.toString
  | .missing => false

/-- Whether command `stx` can reach the indexes or a registered table. -/
def usesIndexes (stx : Syntax) : BaseIO Bool := do
  let tables ← lazyTablesRef.get
  let kinds := tables.foldl (fun s t => t.kinds.foldl (·.insert ·) s) (indexKinds.foldl (·.insert ·) {})
  let words := tables.foldl (fun s t => t.words.foldl (·.insert ·) s) (indexWords.foldl (·.insert ·) {})
  return mentions kinds words stx

structure IndexLock where
  /-- The state whose indexes are installed while there are holders. -/
  header   : String := ""
  /-- Held by one check with nothing installed beforehand, as stock starts a file. -/
  own      : Bool := false
  holders  : Nat := 0
  /-- Installing or emptying. -/
  busy     : Bool := false
  /-- The installed indexes may hold what a check put there without the lock, or star lemmas of its own:
  no new holders until they are installed again. -/
  dirty    : Bool := false
  /-- A check of another state waits: no new holders. -/
  wanted   : Bool := false
  installs : Nat := 0
  /-- The state for whose environment the tables of `lazyTablesRef` were filled; "" unknown. -/
  tablesOf : String := ""
  /-- Resolved at the next change that can let a waiter in. Created by the first waiter: an initializer
  that creates an `IO.Promise` makes importing this module hang (4.33.1). -/
  wake     : Option (IO.Promise Unit) := none
  deriving Inhabited

initialize indexLockRef : IO.Ref IndexLock ← IO.mkRef {}

private def wakeWaiters : BaseIO Unit := do
  if let some w ← indexLockRef.modifyGet fun s => (s.wake, { s with wake := none }) then w.resolve ()

/-- Takes the indexes of state `identity` and installs `ixs` when no holder has them installed (`own`:
alone, with nothing installed). `none`: `stop` ended first; else whether this call installed them. -/
private def lockIndexes (identity : String) (own : Bool) (ixs : LibraryIndexes) (stop : Task Unit)
    (current : IO.Ref (Option LibraryIndexes)) :
    IO (Option Bool) := do
  repeat
    let p ← IO.Promise.new (α := Unit)
    let wait (s : IndexLock) : (Option Bool × Option (IO.Promise Unit × Bool × Nat)) × IndexLock :=
      let w := s.wake.getD p
      ((none, some (w, s.busy, s.installs)), { s with wake := some w })
    let r ← indexLockRef.modifyGet fun s =>
      if s.busy then wait s
      else if s.holders == 0 then
        ((some true, none), { s with header := identity, own, holders := 1, busy := true, dirty := false
                                     wanted := false, installs := s.installs + 1 })
      else if !own && !s.own && s.header == identity && !s.dirty && !s.wanted then
        ((some false, none), { s with holders := s.holders + 1 })
      else wait { s with wanted := s.wanted || own || s.header != identity }
    match r with
    | (some false, _) => return some false
    | (some true, _) =>
      if own || (← indexLockRef.get).tablesOf != identity then
        for t in ← lazyTablesRef.get do t.reset
      let current ← if own then pure none else current.get
      setLibraryIndexes (if own then {} else ixs) current
      indexLockRef.modify fun s => { s with busy := false, tablesOf := identity }
      wakeWaiters
      return some true
    | (none, some (w, busy, n)) =>
      if busy then
        -- installing and emptying take microseconds: a thread stopped by force in between is let go
        let timer ← IO.asTask (prio := .dedicated) (IO.sleep 2000)
        discard <| IO.waitAny [w.result?.map (sync := true) fun _ => (), stop, timer.map (sync := true) fun _ => ()]
        unless ← IO.hasFinished w.result? do
          if ← IO.hasFinished timer then
            indexLockRef.modify fun s' => if s'.busy && s'.installs == n then { s' with busy := false } else s'
            wakeWaiters
      else
        discard <| IO.waitAny [w.result?.map (sync := true) fun _ => (), stop]
      if ← IO.hasFinished stop then return none
    | (none, none) => return none
  return none

/-- Empties the process-wide references of the indexes when no check holds them: a check that used them
without holding them filled them from its own state, and the tables of `lazyTablesRef` stay filled for
`tablesOf`, so a released state's set would live on in them. A check that then reads them builds what
it needs, as stock does, and is told (`IndexUse.beforeCommand`). -/
private def emptyIdleIndexes : IO Unit := do
  let mine ← indexLockRef.modifyGet fun s =>
    if s.holders == 0 && !s.busy then (true, { s with busy := true }) else (false, s)
  unless mine do return
  for t in ← lazyTablesRef.get do t.reset
  setLibraryIndexes {}
  indexLockRef.modify fun s => { s with busy := false, tablesOf := "", dirty := false }
  wakeWaiters

private def unlockIndexes : IO Unit := do
  let last ← indexLockRef.modifyGet fun s =>
    if s.holders ≤ 1 then (true, { s with holders := 0, busy := true })
    else (false, { s with holders := s.holders - 1 })
  if last then
    -- the tables of `lazyTablesRef` stay: filled for `tablesOf`, emptied when another state takes over
    setLibraryIndexes {}
    indexLockRef.modify fun s =>
      { s with busy := false, header := "", own := false, dirty := false
               tablesOf := if s.own then "" else s.tablesOf }
  wakeWaiters

/-- What identifies the content of every table: the cells of the five references, then the tables of
`lazyTablesRef`. Lean replaces a cell whenever it fills or refines an index. -/
private def tableTags : IO (Array USize) := do
  let mut a := #[tagOf (← exactIndexRef.get), tagOf (← starIndexRef.get), tagOf (← rwIndexRef.get),
    tagOf (← symbolFrequencyRef.get), tagOf (← sineQuaNonRef.get)]
  for t in ← lazyTablesRef.get do a := a.push (← t.tag)
  return a

private def starTag : IO USize := do
  return match ← starIndexRef.get with
    | some a => tagOf a
    | none => 0

/-- One check's use of the indexes, over its passes. -/
structure IndexUse where
  identity : String
  /-- 0: each command that uses them holds them; 1: the whole pass holds them; 2: the whole pass holds
  them alone, starting from nothing as stock does, and such commands are elaborated, never replayed. -/
  mode     : IO.Ref Nat
  /-- The mode the next pass needs, set by commands of this one. -/
  wanted   : IO.Ref Nat
  holds    : IO.Ref (Array (IO.Ref Bool))
  ixs      : IO.Ref (Option (Option LibraryIndexes))
  /-- This pass's refinements, retained when its last command lets go of the process-wide references. -/
  current  : IO.Ref (Option LibraryIndexes)
  /-- Time blocked by holders of another state (or by a lone holder). -/
  waitMs   : IO.Ref Nat
  /-- Time waiting for the state's indexes to be built. -/
  buildMs  : IO.Ref Nat
  src      : IO.Ref String
  reruns   : IO.Ref Nat
  /-- Why the first rerun was asked for. -/
  cause    : IO.Ref String
  /-- The check its thread works for (`currentCheck`): its first uses of the indexes are counted under it. -/
  check    : UInt64 := 0

/-- The uses of running checks, by an address that identifies the check (its cancel token). -/
initialize indexUsesRef : IO.Ref (Array (USize × IndexUse)) ← IO.mkRef #[]

def IndexUse.new (identity : String) (owner : USize) : BaseIO IndexUse := do
  let u : IndexUse := {
    identity, mode := ← IO.mkRef 0, wanted := ← IO.mkRef 0, holds := ← IO.mkRef #[]
    ixs := ← IO.mkRef none, current := ← IO.mkRef none
    waitMs := ← IO.mkRef 0, buildMs := ← IO.mkRef 0, src := ← IO.mkRef ""
    reruns := ← IO.mkRef 0, cause := ← IO.mkRef "", check := ← currentCheck }
  indexUsesRef.modify (·.push (owner, u))
  return u

/-- `LEANFAST_INDEX_LOG`: one JSON line per wait, build and rerun. -/
private def logIndex (u : IndexUse) (event : String) (fields : List (String × Json)) : BaseIO Unit := do
  let some path := (← configRef.get).indexLog? | return
  let line := Json.mkObj ([("event", toJson event), ("state", toJson u.identity)] ++ fields)
  discard <| (do (← IO.FS.Handle.mk path .append).putStrLn line.compress : IO Unit).toBaseIO

private def IndexUse.want (u : IndexUse) (m : Nat) (why : String) : BaseIO Unit := do
  u.wanted.modify (max m)
  if (← u.cause.get).isEmpty then u.cause.set why
  logIndex u "rerun" [("mode", toJson m), ("cause", toJson why)]

/-- The built indexes of the state, waiting for them (and starting the build when nobody has). `some none`:
they cannot be built ahead, the check needs mode 2. `none`: `stop` ended first. -/
private def IndexUse.fetch (u : IndexUse) (stop : Task Unit) : IO (Option (Option LibraryIndexes)) := do
  if let some x ← u.ixs.get then return some x
  if let some x ← indexesFor u.identity then
    u.ixs.set (some (some x))
    u.src.set "prebuilt"
    return some (some x)
  let t0 ← IO.monoMsNow
  let me ← currentCheck
  let t ← IO.asTask (prio := .dedicated) (asNoCheck <| primeIndexes u.identity (asker := me))
  discard <| IO.waitAny [t.map (sync := true) fun _ => (), stop]
  let ms := (← IO.monoMsNow) - t0
  u.buildMs.modify (· + ms)
  unless ← IO.hasFinished t do return none
  let r := match t.get with
    | .ok (some s) => some s
    | _ => none
  u.src.set <| match r with
    | some s => if s.derived then "derived" else "built"
    | none => "own"
  logIndex u "build" [("ms", toJson ms), ("src", toJson (← u.src.get))]
  let x := r.map (·.indexes)
  u.ixs.set (some x)
  return some x

private def IndexUse.hold (u : IndexUse) (own : Bool) (ixs : LibraryIndexes) (stop : Task Unit) :
    IO (Option (IO.Ref Bool)) := do
  let t0 ← IO.monoMsNow
  let r ← lockIndexes u.identity own ixs stop u.current
  let ms := (← IO.monoMsNow) - t0
  u.waitMs.modify (· + ms)
  if ms ≥ 10 then logIndex u "wait" [("ms", toJson ms), ("alone", toJson own)]
  let some _ := r | return none
  let h ← IO.mkRef false
  u.holds.modify (·.push h)
  return some h

private def releaseHold (h : IO.Ref Bool) : IO Unit := do
  unless ← h.modifyGet fun d => (d, true) do unlockIndexes

private def markDirty : BaseIO Unit :=
  indexLockRef.modify fun s => { s with dirty := s.holders > 0, tablesOf := "" }

/-- Whether the star list now holds a lemma of `env`'s own file beyond the `installed` ones: stock would
have tried it first. Lemmas other checks of the state added are no constants of `env`; `exact?` skips
them when it tries them. -/
private def ownStarLemmas (installed : Nat) (env : Environment) : IO (Option Name) := do
  let some a ← starIndexRef.get | return none
  return (a.extract installed a.size).findSome? fun (n, _) => if env.constants.map₂.contains n then some n else none

/-- The first node of `t` whose syntax reaches the indexes: an `exact?` that a macro produced, say. -/
private partial def infoUses (kinds : Std.HashSet SyntaxNodeKind) (words : Std.HashSet String) :
    Elab.InfoTree → Option String
  | .context _ t => infoUses kinds words t
  | .hole _ => none
  | .node i cs =>
    let k := i.stx.getKind
    if kinds.contains k then some k.toString
    else match i with
      | .ofMacroExpansionInfo m =>
        if mentions kinds words m.output then some s!"macro {m.stx.getKind}"
        else cs.toArray.findSome? (infoUses kinds words)
      | _ => cs.toArray.findSome? (infoUses kinds words)

private def starCount (x : LibraryIndexes) : Nat := x.star.map (·.size) |>.getD 0

/-- Starts a pass: in modes 1 and 2 takes the indexes for all of it. False: `stop` ended first. -/
def IndexUse.beginPass (u : IndexUse) (stop : Task Unit) : IO Bool := do
  ixBegin u.check
  u.current.set none
  u.wanted.set 0
  let mode ← u.mode.get
  if mode == 0 || !(← configRef.get).indexLock then return true
  let ixs? ← if mode == 1 then u.fetch stop else pure (some none)
  let some ixs := ixs? | return false
  if ixs.isNone && mode == 1 then u.mode.set 2
  let some _ ← u.hold (ixs.isNone) (ixs.getD {}) stop | return false
  if ixs.isNone then u.src.set "own"
  return true

/-- The indexes that command `stx` uses as written (bits of `lf_ix_first`). -/
private partial def indexMask : Syntax → UInt32
  | .node _ k args =>
    let m : UInt32 :=
      if k == `Lean.Parser.Tactic.rewrites? then 2
      else if k == `Lean.Parser.Tactic.suggestions then 12
      else if k == `Lean.Parser.Tactic.tryTrace || k == `Lean.Parser.Tactic.tryTraceWith then 13
      else if indexKinds.contains k then 1
      else 0
    args.foldl (fun m a => m ||| indexMask a) m
  | .atom _ v => if v == "suggestions" then 12 else if v == "observe?" then 1 else 0
  | .ident _ _ n _ => if n.toString == "suggestions" then 12 else 0
  | .missing => 0

@[extern "lf_ix_command"] private opaque ixCommand (check pos : UInt64) : BaseIO Unit

/-- Before command `stx` is elaborated in a pass. The action returned runs with the state after the command
when everything the command started has ended: false means its result is not to be kept, and `endPass`
asks for another pass. `none`: `stop` ended while waiting for the indexes. -/
def IndexUse.beforeCommand (u : IndexUse) (stx : Syntax) (stop : Task Unit) :
    IO (Option (Elab.Command.State → IO (Task Bool))) := do
  if indexMask stx != 0 then
    ixCommand u.check (match stx.getPos? with | some p => p.byteIdx | none => 0).toUInt64
  if !(← configRef.get).indexLock then return some fun _ => pure (.pure true)
  let mode ← u.mode.get
  let ownStar (n : Nat) (s : Elab.Command.State) : IO Bool := do
    let some lem ← ownStarLemmas n s.env | return true
    markDirty
    u.want 2 s!"star lemma {lem}"
    return false
  if mode == 2 then return some fun _ => pure (.pure true)
  if mode == 1 then
    let n := ((← u.ixs.get).join.map starCount).getD 0
    return some fun s => return .pure (← ownStar n s)
  if ← usesIndexes stx then
    let some ixs? ← u.fetch stop | return none
    let some h ← u.hold ixs?.isNone (ixs?.getD {}) stop | return none
    let some ixs := ixs? | do
      u.want 2 "no prebuilt indexes"
      return some fun _ => do releaseHold h; return .pure false
    return some fun s => do
      let ok ← ownStar (starCount ixs) s
      u.current.set (some (← getLibraryIndexes))
      releaseHold h
      return .pure ok
  -- not expected to use them: did it, through a macro?
  return some fun s => do
    let tables ← lazyTablesRef.get
    let kinds := tables.foldl (fun a t => t.kinds.foldl (·.insert ·) a) (indexKinds.foldl (·.insert ·) {})
    let words := tables.foldl (fun a t => t.words.foldl (·.insert ·) a) (indexWords.foldl (·.insert ·) {})
    BaseIO.mapTask (t := s.infoState.substituteLazy) fun info => do
      match info.trees.toArray.findSome? (infoUses kinds words) with
      | none => return true
      | some why =>
        markDirty
        u.want 1 s!"hidden use: {why}"
        return false

/-- Command `stx` was replayed from the store in this pass: as stock elaborates it, it used the indexes it
names, and a later command's use of them is no first use. -/
def IndexUse.replayed (u : IndexUse) (stx : Syntax) : BaseIO Unit := do
  let m := indexMask stx
  if m != 0 then ixMark u.check m

/-- Whether command `stx` must be elaborated rather than replayed in this pass. -/
def IndexUse.elaborate (u : IndexUse) (stx : Syntax) : IO Bool := do
  return (← u.mode.get) == 2 && (← usesIndexes stx)

/-- Ends a pass (also a cancelled or failed one): lets go of what it holds. With `finished` (the pass
answered and every task of its commands has ended), returns whether another pass is needed, in the
mode it now has. -/
def IndexUse.endPass (u : IndexUse) (finished : Bool) : IO Bool := do
  let mode ← u.mode.get
  for h in ← u.holds.get do releaseHold h
  u.holds.set #[]
  let w ← u.wanted.get
  if finished && w > mode then
    u.mode.set w
    u.reruns.modify (· + 1)
    return true
  return false

/-- The check `owner` ends, or its thread was stopped by force and never returns: lets go of what it
holds. -/
def forgetIndexUses (owner : USize) : IO Unit := do
  let mine ← indexUsesRef.modifyGet fun a => (a.filter (·.1 == owner), a.filter (·.1 != owner))
  for (_, u) in mine do
    ixEnd u.check
    for h in ← u.holds.get do releaseHold h

/-! ### Checks that run Lean's own command loop (`Engine.checkIsolated`)

No hook runs between its commands, so such a check is guarded as a whole: when its text names any
word that reaches the indexes it holds them alone for all of it, from empty references as stock starts
a file. Otherwise it takes no lock; a macro of the file that reaches them names the word in the text. -/

/-- Whether `contents` contains a word of `indexWords`, of a kind in `indexKinds` as typed, or of a
registered table. Comments count too. -/
def textUsesIndexes (contents : String) : BaseIO Bool := do
  unless (← configRef.get).indexLock do return false
  let typed := #["exact?", "apply?", "rw?", "try?", "hint", "observe"]
  let words := (← lazyTablesRef.get).foldl (fun a t => a ++ t.words) (typed ++ indexWords)
  return words.any fun w => (contents.splitOn w).length > 1

/-- Takes the indexes alone, with nothing installed, for the check `owner` (released by
`forgetIndexUses owner`). False: `stop` ended first. -/
def holdIndexesAlone (owner : USize) (stop : Task Unit) : IO Bool := do
  let u ← IndexUse.new "" owner
  return (← u.hold true {} stop).isSome

/-- Waits for the indexes of state `identity` when they are being built or are to be built ahead
(`Config.primeIndexes`): for a warm-up check. -/
def awaitIndexes (identity : String) : IO Unit := do
  -- on a thread of its own: a set is never built by a check's thread, which may be stopped by force
  -- with the set's promise unresolved
  if (← configRef.get).primeIndexes then
    discard <| IO.wait (← IO.asTask (prio := .dedicated) (primeIndexes identity))

/-- The environment after importing `imports`: one this process already holds, else a valid image, else
derived from a loaded state whose modules are a prefix (`Config.derive`), else a sharing import (and then
the image is written according to `Config.save`). Modules are looked up in `searchPath?` (default: the
process-wide search path); `staticRoots?` are the engine's patterns of roots whose files do not change
(default: Lake package build directories and the toolchain library).
Safe to call from several threads. A header that is loaded or derivable is answered without waiting
for another header's import; full imports are queued. The work runs on a thread of its own, so the
caller may be killed while it waits. Throws what `importModules` would throw. -/
unsafe def headerEnv (imports : Array Import) (isModule : Bool) (opts : Options) (trustLevel : UInt32 := 0)
    (searchPath? : Option SearchPath := none) (staticRoots? : Option (Array String) := none)
    (asker? : Option UInt64 := none) :
    IO (Environment × Stats) := do
  let sp ← searchPath?.getDM searchPathRef.get
  let tq ← nowMs
  -- taken here: the work below runs on a thread of its own. `asker?` from a caller that runs this on a
  -- thread of no check for one (Engine's header load), where `currentAsker` is 0, "wanted for good".
  let asker ← asker?.getDM currentAsker
  onOwnThread do
  let tt ← nowMs
  inGate do
    let tg ← nowMs
    let cfg ← ensureConfigured
    let t0 ← nowMs
    let (env, stats) ← obtain { cfg, sp, static? := staticRoots?, imports, isModule, opts, trustLevel }
    let stats := { stats with threadMs := tt - tq, gateMs := tg - tt }
    -- every state this process holds, also one answered from memory and the bases and family states
    -- made on the way; queued once (`startPrimeIndexes` skips a state that has or is getting its set)
    if cfg.primeIndexes then
      startPrimeIndexes stats.identity asker
      for (id, _) in (← heapRef.get).toList do startPrimeIndexes id asker
      for (id, _) in (← imagesRef.get).toList do startPrimeIndexes id asker
    if let some log := cfg.log? then
      if stats.source != "memory" then
        let line := Json.mkObj [("imports", toJson (imports.map (·.module.toString))),
          ("ms", toJson ((← nowMs) - t0)), ("stats", toJson stats)]
        discard <| (do (← IO.FS.Handle.mk log .append).putStrLn line.compress : IO Unit).toBaseIO
    return (env, stats)

/-- Waits for background image writes (tests, shutdown). -/
def waitPending : IO Unit := do
  let ts ← pendingRef.modifyGet fun ts => (ts, #[])
  for t in ts do
    if let .error e ← IO.wait t then
      IO.eprintln s!"leanfast: image write failed: {e}"

/-! ## Releasing header states

A state is freed when nothing refers to it: this module's tables (`release` takes it out of them), and
whoever was given it (the engine's kept header states and everything built on them). Only states made
with `Config.freeable` can be freed; the others are marked persistent, which the runtime never frees.
A derived state shares most of its base, so a base goes only after the states derived from it. -/

/-- A held state, for the status and for `ReleaseStats`. -/
structure StateInfo where
  identity : String
  /-- "" for a full import, else the identity of the state it was derived from. -/
  base     : String
  /-- Estimated private memory of its own, and whether process growth was measured for it. -/
  bytes    : Nat
  measured : Bool
  modules  : Nat
  /-- Held states derived from it. -/
  derived  : Nat
  ageMs    : Nat
  idleMs   : Nat
  freeable : Bool
  deriving Inhabited, Repr, ToJson

private def infoOf (now : Nat) (held : Std.HashMap String Held) (identity : String) (h : Held) : StateInfo := {
  identity, base := h.base, bytes := h.bytes, measured := h.measured, modules := h.modules
  derived := held.fold (init := 0) fun n _ o => if o.base == identity then n + 1 else n
  ageMs := now - h.created, idleMs := now - h.lastUsed, freeable := h.freeable }

/-- The header states this process holds, most recently used first. -/
def states : IO (Array StateInfo) := do
  let held ← heapRef.get
  let now ← nowMs
  let infos := held.fold (init := #[]) fun a id h => a.push (infoOf now held id h)
  return infos.qsort (·.idleMs < ·.idleMs)

structure ReleaseStats where
  freed      : Array StateInfo := #[]
  kept       : Array StateInfo := #[]
  freedBytes : Nat := 0
  keptBytes  : Nat := 0
  /-- Module files from mutable roots that no kept state uses, and their size. They stay mapped, and
  in the module cache, unless `unmap` was asked for; then `unmapped` of them were given back. -/
  unusedFiles     : Nat := 0
  unusedFileBytes : Nat := 0
  unmapped        : Nat := 0
  /-- `privateBytes` before and after (0 where it cannot be read). "After" is read when the releasing
  thread has given back what it freed; what other threads have to give back is still in it. -/
  privateBefore : Nat := 0
  privateAfter  : Nat := 0
  ms : Nat := 0
  deriving Inhabited, Repr, ToJson

initialize releaseTail : IO.Ref (Task Unit) ← IO.mkRef (.pure ())

/-- The calling thread gives the memory it has freed back to the system. The runtime's allocator
(mimalloc) does that on its own only when the thread goes on allocating, and a thread that ends leaves
its freed pages committed until some thread collects. Nothing where the runtime has no mimalloc.
Not reached: the C library's allocator, which serves the runtime's C++ side. The marking pass every new
state goes through has a work list as large as the state's tables there, and glibc keeps such a block in
the arena of the thread that used it (see docs/import-report.md for the setting that avoids it). -/
@[extern c inline "({ extern void mi_collect(_Bool) __attribute__((weak)); if (mi_collect) mi_collect(#1); lean_box(0); })"]
private opaque returnFreed (force : Bool) : BaseIO Unit

/-- Which states go: least recently used first, until the estimates of what stays sum to at most
`budget`. Never one in `keep`, one used after `usedBefore`, one that is not freeable, or one that a
remaining state was derived from or that a derivation in flight (`busy`) uses. -/
private def selectReleased (held : Std.HashMap String Held) (keep : Std.HashSet String)
    (busy : Std.HashMap String Nat) (budget usedBefore : Nat) :
    Array (String × Held) × Std.HashMap String Held := Id.run do
  let mut held := held
  let mut total := held.fold (init := 0) fun n _ h => n + h.bytes
  let mut gone := #[]
  for _ in [0:held.size] do
    if total ≤ budget then break
    let bases : Std.HashSet String := held.fold (init := busy.fold (fun s id _ => s.insert id) {}) fun s _ h =>
      s.insert h.base
    let mut best : Option (String × Held) := none
    for (id, h) in held do
      if h.freeable && h.lastUsed ≤ usedBefore && !keep.contains id && !bases.contains id then
        if best.all (h.lastUsed < ·.2.lastUsed) then best := some (id, h)
    let some (id, h) := best | break
    held := held.erase id
    total := total - h.bytes
    gone := gone.push (id, h)
  return (gone, held)

/-- Drops header states until the estimated memory of the ones that stay is at most `budgetBytes`:
least recently used first, never one whose identity is in `keep` (states that running checks use), and a
state that others were derived from only after those. What is dropped is no longer answered from
memory and no longer derived from; it is made again when asked for.

A state handed out in the last `graceMs` stays: the check that asked for it may not be among the
caller's running checks yet, and a state dropped here while its check goes on lives on unseen by this
module, outside every later estimate.

The memory is freed when the last reference goes, on the thread that drops it. A caller that holds
copies of the released states (or anything built on them) drops them first: then they are freed here,
and this thread gives the pages back to the system before it returns. What is dropped later is freed on
the dropping thread and stays with the process until that thread collects (`mi_collect`).

`unmap` also gives back the mapped module files from mutable roots that no kept state uses. It waits
for the requests in flight and holds new ones meanwhile. THE CALLER MUST THEN KNOW that nothing in the
process still points into those files: no check running on a released state, no kept state or result
of such a check, and no cache of an interpreted library filled by one. A stray pointer is a crash.
The library-search indexes are emptied for that reason, and the file of a module with `initialize`
declarations stays. Not done while this process has images loaded. -/
unsafe def releaseUnsafe (keep : Array String) (budgetBytes : Nat) (unmap := false) (graceMs := 1000) :
    IO ReleaseStats :=
  onOwnThread <| inTurn releaseTail do
    let t0 ← nowMs
    let before ← privateBytes
    let keepSet : Std.HashSet String := keep.foldl (·.insert ·) {}
    let busy ← derivingFromRef.get
    let gone ← heapRef.modifyGet fun held => selectReleased held keepSet busy budgetBytes (t0 - graceMs)
    let goneIds : Std.HashSet String := gone.foldl (fun s (id, _) => s.insert id) {}
    basesRef.modify fun bases => bases.filter fun _ b => !goneIds.contains b.identity
    let held ← heapRef.get
    -- a set goes with the last state of its key
    let kept : Std.HashSet String := (← imagesRef.get).fold (fun s id _ => s.insert (setKey id))
      (held.fold (fun s id _ => s.insert (setKey id)) {})
    let goneKeys : Std.HashSet String := goneIds.fold (fun s id =>
      if kept.contains (setKey id) then s else s.insert (setKey id)) {}
    indexSetsRef.modify fun m => m.filter fun k _ => !goneKeys.contains k
    unless goneKeys.isEmpty do emptyIdleIndexes
    let now ← nowMs
    -- infos first: with `gone` the last references of this module go
    let mut stats : ReleaseStats := {
      freed := gone.map fun (id, h) => infoOf now {} id h
      freedBytes := gone.foldl (fun n (_, h) => n + h.bytes) 0 }
    let kept := held.fold (init := #[]) fun a id h => a.push (infoOf now held id h)
    stats := { stats with
      kept := kept.qsort (·.idleMs < ·.idleMs), keptBytes := kept.foldl (· + ·.bytes) 0 }
    -- module files from mutable roots that no state of this module uses any more
    let used : Std.HashSet Id2 := held.fold (init := {}) fun s _ h => h.mutableFiles.foldl (·.insert ·) s
    let unusedOf (m : PersistentHashMap Id2 Loaded) : Array (Id2 × Loaded) :=
      m.foldl (init := #[]) fun a k l => if used.contains l.ident then a else a.push (k, l)
    let cache ← cacheRef.get
    let unused := unusedOf cache.contentOlean ++ unusedOf cache.contentIR
    stats := { stats with
      unusedFiles := unused.foldl (· + ·.2.parts.size) 0
      unusedFileBytes := unused.foldl (fun n (_, l) => l.parts.foldl (fun n (_, r) => n + r.size.toNat) n) 0 }
    if unmap && !unused.isEmpty && (← imagesRef.get).isEmpty then
      let opened ← IO.Promise.new (α := Unit)
      gateRef.modify fun (n, _) => (n, some opened.result!)
      try
        while (← gateRef.get).1 > 0 do IO.sleep 2
        -- again: a request that was in flight may have used one of them
        let held ← heapRef.get
        let used : Std.HashSet Id2 := held.fold (init := {}) fun s _ h => h.mutableFiles.foldl (·.insert ·) s
        -- what an `initialize` declaration registered process-wide points into its module's file
        let hasInit (l : Loaded) : Bool := l.parts.any fun (d, _) =>
          d.entries.any fun (n, es) => n == `Lean.regularInitAttr && !es.isEmpty
        let dead (m : PersistentHashMap Id2 Loaded) : Array (Id2 × Loaded) :=
          m.foldl (init := #[]) fun a k l => if used.contains l.ident || hasInit l then a else a.push (k, l)
        let regions ← cacheRef.modifyGet fun c =>
          let o := dead c.contentOlean
          let i := dead c.contentIR
          ((o ++ i).flatMap (·.2.parts.map (·.2)),
            { c with contentOlean := o.foldl (·.erase ·.1) c.contentOlean
                     contentIR := i.foldl (·.erase ·.1) c.contentIR })
        setLibraryIndexes {}
        for r in regions do r.free
        stats := { stats with unmapped := regions.size }
      finally
        gateRef.modify fun (n, _) => (n, none)
        opened.resolve ()
    unless stats.freed.isEmpty && stats.unmapped == 0 do returnFreed true
    stats := { stats with privateBefore := before.getD 0, privateAfter := (← privateBytes).getD 0 }
    return { stats with ms := (← nowMs) - t0 }

@[implemented_by releaseUnsafe]
opaque release (keep : Array String) (budgetBytes : Nat) (unmap := false) (graceMs := 1000) : IO ReleaseStats

/-- `Lean.Elab.processHeaderCore` with the search path (and the engine's static-root patterns) as
arguments, and where the environment came from. The process-wide `searchPathRef` is not read when
`searchPath?` is given. `leakEnv` is ignored: environments from images are never freed, and heap
environments are leaked exactly when they stay in use (`SaveMode`). Calls are queued, so several threads
may call at once. `Stats.foreignInits ≠ 0` means the check can differ from stock Lean. -/
unsafe def processHeaderStatsUnsafe
    (startPos : String.Pos.Raw) (imports : Array Import) (isModule : Bool)
    (opts : Options) (messages : MessageLog) (inputCtx : Parser.InputContext)
    (trustLevel : UInt32 := 0) (plugins : Array Plugin := #[]) (leakEnv := false)
    (mainModule := Name.anonymous) (package? : Option PkgId := none)
    (arts : NameMap ImportArtifacts := {})
    (headerStx? : Option Elab.HeaderSyntax := none)
    (origHeaderStx? : Option Elab.HeaderSyntax := none)
    (searchPath? : Option SearchPath := none) (staticRoots? : Option (Array String) := none)
    (asker? : Option UInt64 := none)
    : IO (Environment × MessageLog × Stats) := do
  -- plugins and explicit artifact paths are Lake's business; none of our callers pass them
  if !plugins.isEmpty || !arts.isEmpty then
    let (env, messages) ← Elab.processHeaderCore startPos imports isModule opts messages inputCtx
      trustLevel plugins leakEnv mainModule package? arts headerStx? origHeaderStx?
    return (env, messages, { source := "stock" })
  let (env, messages, stats) ← try
    let (env, stats) ← headerEnv imports isModule opts trustLevel searchPath? staticRoots? asker?
    if let some err ← initFailure? env.header.moduleNames then throw (IO.userError err)
    pure (env, messages, stats)
  catch e =>
    let env ← mkEmptyEnvironment
    let pos := inputCtx.fileMap.toPosition startPos
    pure (env, messages.add { fileName := inputCtx.fileName, data := toString e, pos := pos },
      { source := "failed" })
  let env := env.setMainModule mainModule |>.setModulePackage package?
  let messages := Elab.checkDeprecatedImports env imports opts inputCtx startPos messages headerStx? origHeaderStx?
  let messages := Elab.checkModuleNamePortability mainModule inputCtx startPos messages
  return (env, messages, stats)

@[implemented_by processHeaderStatsUnsafe]
opaque processHeaderStats
    (startPos : String.Pos.Raw) (imports : Array Import) (isModule : Bool)
    (opts : Options) (messages : MessageLog) (inputCtx : Parser.InputContext)
    (trustLevel : UInt32 := 0) (plugins : Array Plugin := #[]) (leakEnv := false)
    (mainModule := Name.anonymous) (package? : Option PkgId := none)
    (arts : NameMap ImportArtifacts := {})
    (headerStx? : Option Elab.HeaderSyntax := none)
    (origHeaderStx? : Option Elab.HeaderSyntax := none)
    (searchPath? : Option SearchPath := none) (staticRoots? : Option (Array String) := none)
    (asker? : Option UInt64 := none)
    : IO (Environment × MessageLog × Stats)

/-- Drop-in for `Lean.Elab.processHeaderCore`: `processHeaderStats` without the statistics. -/
def processHeaderCore
    (startPos : String.Pos.Raw) (imports : Array Import) (isModule : Bool)
    (opts : Options) (messages : MessageLog) (inputCtx : Parser.InputContext)
    (trustLevel : UInt32 := 0) (plugins : Array Plugin := #[]) (leakEnv := false)
    (mainModule := Name.anonymous) (package? : Option PkgId := none)
    (arts : NameMap ImportArtifacts := {})
    (headerStx? : Option Elab.HeaderSyntax := none)
    (origHeaderStx? : Option Elab.HeaderSyntax := none)
    (searchPath? : Option SearchPath := none) (staticRoots? : Option (Array String) := none)
    : IO (Environment × MessageLog) := do
  let (env, messages, _) ← processHeaderStats startPos imports isModule opts messages inputCtx trustLevel
    plugins leakEnv mainModule package? arts headerStx? origHeaderStx? searchPath? staticRoots?
  return (env, messages)

/-- The command state every file with this header starts from, built as `Lean.Language.Lean.process`
builds it. Header errors are in its `messages`. -/
def headerState (header origHeader : Elab.HeaderSyntax) (opts : Options) (inputCtx : Parser.InputContext)
    (mainModule : Name := `_stdin) (searchPath? : Option SearchPath := none)
    (staticRoots? : Option (Array String) := none) : IO Elab.Command.State := do
  let (env, msgLog) ← processHeaderCore header.startPos header.imports header.isModule opts .empty inputCtx
    (mainModule := mainModule) (headerStx? := header) (origHeaderStx? := origHeader)
    (searchPath? := searchPath?) (staticRoots? := staticRoots?)
  let opts ← Lean.Language.Lean.reparseOptions opts
  let st := Elab.Command.mkState env msgLog opts
  return { st with infoState := { enabled := true } }

/-! ## Isolated checks

The header of a check that must not rest on anything another check made: the module files are read
through the module cache (their mapped bytes are the files' bytes and nothing writes them), and
`finalizeImport` builds an environment of its own, in the import turn, that is neither held, nor a base
for derivations, nor written as an image. It is freed with the check. -/

private unsafe def isolatedEnv (imports : Array Import) (isModule : Bool) (opts : Options) (trustLevel : UInt32)
    (sp : SearchPath) (static? : Option (Array String)) : IO Environment :=
  onOwnThread <| inGate do
    let level := levelOf isModule opts
    let closure ← walk sp imports level static?
    let env ← inTurn importTail <| importFresh imports closure opts trustLevel (leakEnv := false) level
    Runtime.markMultiThreaded env

/-- `Lean.Elab.processHeaderCore` with an environment of the check's own (`isolatedEnv`). -/
unsafe def isolatedHeaderUnsafe (startPos : String.Pos.Raw) (imports : Array Import) (isModule : Bool)
    (opts : Options) (inputCtx : Parser.InputContext) (mainModule : Name)
    (headerStx? origHeaderStx? : Option Elab.HeaderSyntax) (searchPath? : Option SearchPath)
    (staticRoots? : Option (Array String)) : IO (Environment × MessageLog) := do
  let sp ← searchPath?.getDM searchPathRef.get
  let (env, messages) ← try
      let env ← isolatedEnv imports isModule opts 0 sp staticRoots?
      if let some err ← initFailure? env.header.moduleNames then throw (IO.userError err)
      pure (env, MessageLog.empty)
    catch e =>
      let env ← mkEmptyEnvironment
      let pos := inputCtx.fileMap.toPosition startPos
      pure (env, MessageLog.empty.add { fileName := inputCtx.fileName, data := toString e, pos := pos })
  let env := env.setMainModule mainModule
  let messages := Elab.checkDeprecatedImports env imports opts inputCtx startPos messages headerStx? origHeaderStx?
  let messages := Elab.checkModuleNamePortability mainModule inputCtx startPos messages
  return (env, messages)

@[implemented_by isolatedHeaderUnsafe]
opaque isolatedHeader (startPos : String.Pos.Raw) (imports : Array Import) (isModule : Bool)
    (opts : Options) (inputCtx : Parser.InputContext) (mainModule : Name)
    (headerStx? origHeaderStx? : Option Elab.HeaderSyntax) (searchPath? : Option SearchPath)
    (staticRoots? : Option (Array String)) : IO (Environment × MessageLog)

/-- Runs `act` in the import turn: no import, and so no initializer, runs meanwhile. `act` must not import. -/
def exclusive (act : IO α) : IO α := inTurn importTail act


/-- lr-alloc's `lr_alloc_stats_t` with its page walk, as little-endian words (crates/lr-alloc/link/lr_alloc.h
on the runtime branch: 0 committed, 1 resident, 5 large live, 10 live, 11 free in used pages, 16 abandoned
pages, 17 live in abandoned pages); empty where the runtime has no lr-alloc. The walk reads every page
header in use: for a report, not for every status. -/
@[extern c inline "({ extern size_t lr_alloc_stats(void *, size_t) __attribute__((weak)); lean_object * b = lean_alloc_sarray(1, 0, 256); size_t n = lr_alloc_stats ? lr_alloc_stats(lean_sarray_cptr(b), 256) : 0; lean_sarray_set_size(b, n > 256 ? 256 : n); b; })"]
private opaque allocStatsRaw : BaseIO ByteArray

/-- `allocStatsRaw`: live, live in abandoned pages, large live, committed (bytes); `none` without lr-alloc. -/
def allocLive : BaseIO (Option (Nat × Nat × Nat × Nat)) := do
  let b ← allocStatsRaw
  let word (i : Nat) : Nat := (List.range 8).foldl (fun n k => n + (b.get! (8 * i + k)).toNat <<< (8 * k)) 0
  if b.size < 18 * 8 then return none
  return some (word 10, word 17, word 5, word 0)

/-- What this module's process-wide references hold: entry counts, and estimates in bytes where the module
has one (`Held.bytes`, `LoadedImage.bytes`, index entries at `bytesPerIndexEntry`). Reads sizes only. -/
def census : BaseIO (List (String × Json)) := do
  let held ← heapRef.get
  let heldBytes : Nat := held.fold (fun n _ h => n + h.bytes) 0
  let notFreeable : Nat := held.fold (fun n _ h => if h.freeable then n else n + 1) 0
  let derived : Nat := held.fold (fun n _ h => if h.base.isEmpty then n else n + 1) 0
  let imageBytes : Nat := (← imagesRef.get).fold (fun n _ i => n + i.bytes) 0
  let images ← imagesRef.get
  let bases ← basesRef.get
  let mut baseCache : Nat := 0
  for (_, b) in bases do baseCache := baseCache + (← b.cache.get).size
  let mut built : Nat := 0
  let mut entries : Nat := 0
  for (_, t) in (← indexSetsRef.get).toList do
    if ← IO.hasFinished t then
      built := built + 1
      if let .ok s := t.get then entries := entries + s.entries
  let installed : Nat := (if (← exactIndexRef.get).isSome then 1 else 0) + (if (← rwIndexRef.get).isSome then 1 else 0)
    + (if (← starIndexRef.get).isSome then 1 else 0)
  let cache ← cacheRef.get
  let cstats ← cacheStatsRef.get
  let pcount {κ : Type} [BEq κ] [Hashable κ] (p : PersistentHashMap κ Loaded) : Nat := p.foldl (fun n _ _ => n + 1) 0
  let staticCount (m : Std.HashMap String (PersistentHashMap Name Loaded)) : Nat :=
    m.fold (fun n _ p => n + pcount p) 0
  let interpreted ← (interpretedInits.toBaseIO <&> (·.toOption.getD 0))
  return [
    ("heap_states", Json.mkObj [("count", held.size), ("bytes", heldBytes), ("not_freeable", notFreeable),
      ("derived", derived)]),
    ("images", Json.mkObj [("count", images.size), ("bytes", imageBytes)]),
    ("bases", Json.mkObj [("count", bases.size), ("cache_arrays", baseCache)]),
    ("deriving", (← derivingRef.get).size), ("deriving_from", (← derivingFromRef.get).size),
    ("index_sets", Json.mkObj [("count", (← indexSetsRef.get).size), ("built", built), ("entries", entries),
      ("bytes", entries * bytesPerIndexEntry), ("persistent_bytes", ← indexBytesRef.get)]),
    ("library_indexes_installed", installed), ("lazy_tables", (← lazyTablesRef.get).size),
    ("index_uses", (← indexUsesRef.get).size), ("prime_askers", (← primeAskersRef.get).size),
    ("prime_queue", (← primeQueueRef.get).1.size),
    ("module_cache", Json.mkObj [("static_olean", staticCount cache.staticOlean),
      ("static_ir", staticCount cache.staticIR), ("content_olean", pcount cache.contentOlean),
      ("content_ir", pcount cache.contentIR), ("file_hashes", cache.fileHashCount),
      ("copied_files", cstats.copied), ("copied_bytes", cstats.copiedBytes)]),
    ("init_modules", (← initModulesRef.get).size), ("interpreted_init_modules", interpreted),
    ("init_batches", (← initBatchesRef.get).size), ("pending_image_writes", (← pendingRef.get).size),
    ("env_extensions", (← envExtensionsRef.get).size)]

/-- Reads every process-wide reference of this module. Returns only if no thread is stopped while it has
the value of one taken out (an `IO.Ref` read spins until it is put back): the careful stop of a check
thread (embed/src/engine.rs) asks this, so that a thread stopped by force holds none of them. -/
def probeShared : BaseIO Unit := do
  discard staticPatternsRef.get
  discard cacheRef.get
  discard cacheStatsRef.get
  discard loadingRef.get
  discard readAheadRef.get
  discard initModulesRef.get
  discard initBatchesRef.get
  discard initFailuresRef.get
  discard checksRunningRef.get
  discard padPersistentRef.get
  discard basesRef.get
  discard configRef.get
  discard imagesRef.get
  discard heapRef.get
  discard memoryProbeRef.get
  discard lastStatsRef.get
  discard pendingRef.get
  discard tagCounterRef.get
  discard importTail.get
  discard saveTail.get
  discard walkTail.get
  discard gateRef.get
  discard verifyFailuresRef.get
  discard derivingRef.get
  discard derivingFromRef.get
  discard indexBytesRef.get
  discard indexSetsRef.get
  discard indexesAskedRef.get
  discard indexWaitersRef.get
  discard primeQueueRef.get
  discard lazyTablesRef.get
  discard indexLockRef.get
  discard indexUsesRef.get
  discard releaseTail.get

/-- Tests only (tests/test_index_wait_kill.py): takes the index sets' reference in and out for ever, as a
check that ignores its cancel there would. -/
def testHoldIndexRefs : IO Unit := do
  while true do
    indexSetsRef.modify id
    primeQueueRef.modify id

end Leanfast.Image
