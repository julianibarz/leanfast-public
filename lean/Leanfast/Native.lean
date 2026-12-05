/-
Native code for library modules (docs/native-libs.md).

`linux/build-native-lib.py` compiles the C that Lake keeps next to a library's `.olean` files into
one shared library. `LEANFAST_NATIVE_LIBS=DIR[:DIR]` loads such libraries before the first import.
From then on the IR interpreter calls a library declaration's native code instead of interpreting
it, except where it must not: the interpreter of this executable is patched
(embed/runtime/lean-819816b-interp-native-lib.patch) to ignore the libraries for a thread or check
that is marked "interpret only" (`withInterpOnly`), and for a declaration that merely has the name of
a library declaration. An interpret-only section runs exactly what a process without the libraries
runs; it is how imports, initializers, and every command whose outcome could depend on the
difference are run.

What the libraries change for the rest: allocations. Interpreted code allocates where compiled code
does not, and `maxHeartbeats` counts allocations (docs/native-libs.md, "Heartbeats").

Initialization. A library has no module initializers under the names Lean looks for, so `[init]`
declarations run in the interpreter as without the libraries (interpret only, during the import).
What is left of each module's initializer, the assignment of its constants, is `Mod.init`;
`ensureConstants` runs it once per process for the modules of an import set, after their `[init]`
declarations, inside the import turn.
-/
import Lean

open Lean

namespace Leanfast.Native

@[extern "lf_native_interp_enter"] opaque interpEnter : BaseIO UInt64
@[extern "lf_native_interp_leave"] opaque interpLeave (token : UInt64) : BaseIO Unit
@[extern "lf_native_supported"] private opaque interpreterPatched : BaseIO Bool
@[extern "lf_native_open"] private opaque openLib (path anchor : @& String) : BaseIO String
@[extern "lf_native_call_init"] private opaque callInit (sym : @& String) : IO Bool
/-- A loaded library defines the C symbol. -/
@[extern "lf_native_defines"] opaque definesSymbol (sym : @& String) : BaseIO Bool
/-- Marks the calling thread and its tasks as one check for the heartbeat count; the token for the
other two. Gives the thread a check tag of its own where the host has not. -/
@[extern "lf_native_check_enter"] opaque checkEnter : BaseIO UInt64
@[extern "lf_native_check_leave"] opaque checkLeave (token : UInt64) : BaseIO Unit
/-- Heartbeats (small allocations) of all threads and tasks of the check so far. Grows monotonically;
0 where the runtime carries no check tag. -/
@[extern "lf_native_check_hb"] opaque checkHb (token : UInt64) : BaseIO UInt64
/-- The calling thread begins the elaboration of a command of the check: the command's number
(nativehook.c). -/
@[extern "lf_native_cmd_begin"] opaque cmdBegin (token : UInt64) : BaseIO UInt64
/-- That elaboration has returned: the heartbeats the calling thread used for it. -/
@[extern "lf_native_cmd_end"] opaque cmdEnd : BaseIO UInt64
/-- The number of task runs recorded for the check so far. -/
@[extern "lf_native_check_seq"] opaque checkSeq (token : UInt64) : BaseIO UInt64
/-- The most heartbeats one task of the check used, of the runs recorded from `seq0` up to `seq1`
that began when command `cmd` had begun; `UInt64` all ones when they are no longer all known. Runs
below `runFloor` are not recorded. -/
@[extern "lf_native_check_peak"] opaque checkPeak (token seq0 seq1 cmd : UInt64) : BaseIO UInt64
@[extern "lf_native_run_floor"] opaque runFloor : BaseIO UInt64
/-- How often code of the check that may run library code natively has read the heartbeat count. -/
@[extern "lf_native_check_reads"] opaque checkReads (token : UInt64) : BaseIO UInt64

structure Mod where
  /-- The module's constant initializer in the library. -/
  init  : String
  /-- The module's `.olean` (first) and the other files its code was generated with: path, size. -/
  files : Array (String × Nat)

structure State where
  /-- 0: no library is loaded and nothing here has any effect. -/
  fingerprint : UInt64 := 0
  libs        : Array String := #[]
  mods        : Std.HashMap Name Mod := {}
  /-- Modules that are not in a library and declare a name that a library module declares too, in the
  same package: the two have one symbol, so in an environment with such a module the library's code
  would run for a declaration it was not compiled from. -/
  shadowed    : NameSet := {}
  /-- Why a library of `LEANFAST_NATIVE_LIBS` was not loaded. -/
  notes       : Array String := #[]

instance : Inhabited State := ⟨{}⟩

initialize stateRef : IO.Ref State ← IO.mkRef {}
initialize loadCalled : IO.Ref Bool ← IO.mkRef false
/-- Modules whose constants are assigned. Written in the import turn only. -/
initialize constsDone : IO.Ref NameSet ← IO.mkRef {}
/-- Milliseconds spent in constant initializers. -/
initialize constsMs : IO.Ref Nat ← IO.mkRef 0

def fingerprint : BaseIO UInt64 := return (← stateRef.get).fingerprint

def active : BaseIO Bool := return (← stateRef.get).fingerprint != 0

private def fileHash (path : System.FilePath) : IO UInt64 := return hash (← IO.FS.readBinFile path)

private def loadOne (dir : System.FilePath) (verifyHash : Bool) :
    IO (Except String (String × UInt64 × Array (Name × Mod) × Array Name)) := do
  let mpath := dir / "manifest.json"
  let bytes ← try IO.FS.readBinFile mpath catch e => return .error s!"{dir}: no manifest ({e})"
  let some text := String.fromUTF8? bytes | return .error s!"{dir}: manifest is not UTF-8"
  let j ← match Json.parse text with
    | .ok j => pure j
    | .error e => return .error s!"{dir}: manifest: {e}"
  let str (j : Json) (k : String) : String := (j.getObjValAs? String k).toOption.getD ""
  let nat (j : Json) (k : String) : Nat := (j.getObjValAs? Nat k).toOption.getD 0
  -- version 2 has no `shadowed` list: its script kept no module that shares a symbol with another
  unless nat j "version" == 2 || nat j "version" == 3 do return .error s!"{dir}: unknown manifest version"
  let shadowed := (j.getObjValAs? (Array String) "shadowed").toOption.getD #[] |>.map String.toName
  unless str j "toolchain" == Lean.githash do
    return .error s!"{dir}: built for toolchain {str j "toolchain"}, this is {Lean.githash}"
  let lib := dir / str j "lib"
  let libOk ← try
      pure ((← lib.metadata).byteSize.toNat == nat j "libSize" && toString (← fileHash lib) == str j "libHash")
    catch _ => pure false
  unless libOk do return .error s!"{dir}: {lib} is not the library of the manifest"
  let manifestTime := (← mpath.metadata).modified
  let .ok (mods : Array Json) := j.getObjValAs? (Array Json) "modules" | return .error s!"{dir}: no modules"
  let mut out : Array (Name × Mod) := #[]
  for m in mods do
    let name := (str m "name").toName
    let .ok (files : Array Json) := m.getObjValAs? (Array Json) "files" | return .error s!"{dir}: {name}: no files"
    let mut fs : Array (String × Nat) := #[]
    for f in files do
      let path := str f "path"
      let same ← try
          let md ← (System.FilePath.mk path).metadata
          if md.byteSize.toNat != nat f "size" then pure false
          else if !verifyHash && md.modified ≤ manifestTime then pure true
          else pure (toString (← fileHash path) == str f "hash")
        catch _ => pure false
      unless same do return .error s!"{dir}: {path} is not the file the library was built from"
      fs := fs.push (path, nat f "size")
    if fs.isEmpty then return .error s!"{dir}: {name}: no files"
    out := out.push (name, { init := str m "init", files := fs })
  let some (_, first) := out[0]? | return .error s!"{dir}: no modules"
  let lib ← IO.FS.realPath lib
  let err ← openLib lib.toString first.init
  unless err.isEmpty do return .error s!"{dir}: {err}"
  return .ok (lib.toString, hash bytes, out, shadowed)

/--
Loads the libraries of `LEANFAST_NATIVE_LIBS` (directories written by `linux/build-native-lib.py`,
separated by `:`), once per process, and returns their fingerprint; 0 if none is loaded. A library is
refused as a whole when its manifest names another toolchain, when the library file or any module
file it was built from is not the recorded one (size; content hash for a file newer than the
manifest, or for every file with `LEANFAST_NATIVE_VERIFY=hash`), or when it does not load. Without
the patched interpreter and a runtime with check tags nothing is loaded. Must run before the first
import.
-/
def ensureLoaded : IO UInt64 := do
  if ← loadCalled.swap true then return (← stateRef.get).fingerprint
  let some spec ← IO.getEnv "LEANFAST_NATIVE_LIBS" | return 0
  let dirs := (spec.splitOn ":").filter (!·.isEmpty)
  if dirs.isEmpty then return 0
  unless ← interpreterPatched do
    let why := "this executable lacks the patched IR interpreter (LF_LEANCPP_ARCHIVE) or the runtime with check tags (LF_LEANRT_ARCHIVE)"
    stateRef.modify fun s => { s with notes := s.notes.push why }
    IO.eprintln s!"leanfast native: not loaded: {why}"
    return 0
  let verifyHash := (← IO.getEnv "LEANFAST_NATIVE_VERIFY") == some "hash"
  let mut st : State := {}
  let mut fp : UInt64 := 0
  for d in dirs do
    match ← loadOne d verifyHash with
    | .error why => st := { st with notes := st.notes.push why }
    | .ok (lib, h, mods, shadowed) =>
      fp := mixHash fp h
      st := { st with libs := st.libs.push lib, mods := mods.foldl (fun ms (n, m) => ms.insert n m) st.mods,
                      shadowed := shadowed.foldl NameSet.insert st.shadowed }
  if !st.libs.isEmpty then st := { st with fingerprint := if fp == 0 then 1 else fp }
  stateRef.set st
  for n in st.notes do IO.eprintln s!"leanfast native: not loaded: {n}"
  unless st.libs.isEmpty do
    IO.eprintln s!"leanfast native: {st.mods.size} modules run native code from {st.libs}"
  return st.fingerprint

/-- Runs `act` with the libraries ignored on this thread and, where the runtime carries check tags, in
every task started from it: library code is interpreted, as in a process without the libraries. -/
@[inline] def withInterpOnly [Monad m] [MonadLiftT BaseIO m] [MonadFinally m] (act : m α) : m α := do
  if !(← active) then return ← act
  let tok ← interpEnter
  try act finally interpLeave tok

inductive Imports where
  /-- No library is loaded, or no module of this import set has library code. -/
  | inactive
  /-- `n` modules of the import set run library code. -/
  | native (n : Nat)
  /-- A module of the import set is not the file the library was built from, or shares a symbol with
  a library module (`State.shadowed`): every check on this import set runs interpret only. -/
  | mismatch (why : String)
  deriving Repr, Inhabited

/-- Classifies an import set. `sp` is the search path the modules were found under. -/
def classify (env : Environment) (sp : SearchPath) : IO Imports := do
  let s ← stateRef.get
  if s.fingerprint == 0 then return .inactive
  let mut n := 0
  for name in env.header.moduleNames do
    if s.shadowed.contains name then
      return .mismatch s!"module {name} declares a name that a library module declares too"
    let some m := s.mods[name]? | continue
    let some olean ← sp.findWithExt "olean" name | return .mismatch s!"module {name}: no .olean"
    let (path, size) := m.files[0]!
    let same ← try
        pure ((olean.toString == path || (← IO.FS.realPath olean) == (← IO.FS.realPath path))
          && (← olean.metadata).byteSize.toNat == size)
      catch _ => pure false
    unless same do return .mismatch s!"module {name} is {olean}, the library was built from {path}"
    n := n + 1
  return if n == 0 then .inactive else .native n

/-- Assigns the constants of every library module of `env` that has not had them assigned, in import
order. `exclusive` runs an action in the import turn. Call it after the import (the `[init]`
declarations of these modules have run) and before any check uses `env`. -/
def ensureConstants (env : Environment) (exclusive : IO Unit → IO Unit) : IO Unit := do
  let s ← stateRef.get
  if s.fingerprint == 0 then return
  let done ← constsDone.get
  unless env.header.moduleNames.any (fun n => s.mods.contains n && !done.contains n) do return
  exclusive do
    let t0 ← IO.monoMsNow
    let mut done ← constsDone.get
    for n in env.header.moduleNames do
      let some m := s.mods[n]? | continue
      if done.contains n then continue
      unless ← callInit m.init do throw <| IO.userError s!"native library: no initializer {m.init}"
      done := done.insert n
    constsDone.set done
    constsMs.modify (· + ((← IO.monoMsNow) - t0))

/-- For the host's status report. -/
def status : BaseIO Json := do
  let s ← stateRef.get
  return Json.mkObj [
    ("libs", toJson s.libs), ("modules", s.mods.size), ("fingerprint", toString s.fingerprint),
    ("modules_initialized", (← constsDone.get).size), ("init_ms", ← constsMs.get),
    ("not_loaded", toJson s.notes)]

end Leanfast.Native
