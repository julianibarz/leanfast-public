/-
A3: the sharing import builds the same environment as stock `importModules`.
For several headers (plain, `module` at the exported and server levels, with public/meta/all flags) both
are run in one process and compared: module order and flags, which part of each module is used, constant
tables, module index of every constant, and the imported entries of every persistent extension.
-/
import Probe
import Leanfast.Image
open Lean

def effStr (m : EffectiveImport) : String :=
  s!"{m.module} all={m.importAll} exp={m.isExported} meta={m.isMeta} ir={repr m.irPhases} data={m.hasData}"

def sortedNames (env : Kernel.Environment) : Array Name :=
  (env.constants.fold (fun acc n _ => acc.push n) #[]).qsort Name.quickLt

unsafe def compare (label : String) (a b : Environment) : IO Nat := do
  let mut bad := 0
  let fail (msg : String) : IO Unit := IO.println s!"  MISMATCH {label}: {msg}"
  let ma := a.header.modules; let mb := b.header.modules
  if ma.size != mb.size then fail s!"module count {ma.size} vs {mb.size}"; bad := bad + 1
  for x in ma, y in mb do
    if effStr x != effStr y then
      if bad < 5 then fail s!"module {effStr x} vs {effStr y}"
      bad := bad + 1
  for x in a.header.moduleData, y in b.header.moduleData, m in ma do
    if x.constNames.size != y.constNames.size || x.entries.size != y.entries.size
        || x.extraConstNames.size != y.extraConstNames.size || x.imports.size != y.imports.size then
      if bad < 5 then fail s!"module data of {m.module}"
      bad := bad + 1
  if a.header.regions.size != b.header.regions.size then
    fail s!"regions {a.header.regions.size} vs {b.header.regions.size}"; bad := bad + 1
  -- private and public constant tables
  for (which, ka, kb) in [("private", a.toKernelEnv, b.toKernelEnv),
      ("public", (a.setExporting true).toKernelEnv, (b.setExporting true).toKernelEnv)] do
    let na := sortedNames ka; let nb := sortedNames kb
    if na != nb then fail s!"{which} constant names {na.size} vs {nb.size}"; bad := bad + 1
    for n in na do
      if ka.const2ModIdx[n]? != kb.const2ModIdx[n]? then
        if bad < 5 then fail s!"module index of {n}"
        bad := bad + 1
      match ka.constants.find? n, kb.constants.find? n with
      | some ca, some cb =>
        -- same kind and same type, structurally
        if ca.type != cb.type || ca.isTheorem != cb.isTheorem || ca.hasValue != cb.hasValue then
          if bad < 5 then fail s!"constant {n}"
          bad := bad + 1
      | _, _ => pure ()
    IO.println s!"  {label}: {which} constants {na.size}"
  -- imported entries of every persistent extension, per module, for the three views
  let exts ← persistentEnvExtensionsRef.get
  let mut cells := 0
  for ext in exts do
    for i in [0:ma.size] do
      for level in [OLeanLevel.exported, OLeanLevel.server] do
        let x := ext.getModuleEntries (level := level) a i
        let y := ext.getModuleEntries (level := level) b i
        cells := cells + x.size
        if x.size != y.size then
          if bad < 5 then fail s!"entries of {ext.name} for module {ma[i]!.module} (server={level == .server})"
          bad := bad + 1
      let x := ext.getModuleIREntries a i
      let y := ext.getModuleIREntries b i
      if x.size != y.size then
        if bad < 5 then fail s!"IR entries of {ext.name} for module {ma[i]!.module}"
        bad := bad + 1
  IO.println s!"  {label}: {ma.size} modules, {exts.size} extensions, {cells} imported entries compared, {bad} mismatches"
  return bad

unsafe def main (_ : List String) : IO UInt32 := do
  let sysroot ← Lean.findSysroot
  Lean.initSearchPath sysroot
  Leanfast.Image.addStaticRoots #[sysroot / "lib" / "lean"]
  let imp (m : Name) (all := false) (exp := true) (isMeta := false) : Import :=
    { module := m, importAll := all, isExported := exp, isMeta := isMeta }
  let init : Array Import := #[imp `Init, imp `Init (isMeta := true)]
  let cases : List (String × Array Import × OLeanLevel) := [
    ("plain Init", init, .private),
    ("plain Lean.Elab.Command+Std", init ++ #[imp `Lean.Elab.Command, imp `Std], .private),
    ("plain Lean", init ++ #[imp `Lean], .private),
    ("plain Lake", init ++ #[imp `Lake], .private),
    ("module exported: public Std, private Lean.Elab.Command", init ++ #[imp `Std, imp `Lean.Elab.Command (exp := false)], .exported),
    ("module exported: meta Lean.Elab.Tactic, all Init.Data.List.Basic, Lean.Meta",
      init ++ #[imp `Lean.Elab.Tactic (exp := false) (isMeta := true), imp `Init.Data.List.Basic (all := true) (exp := false),
               imp `Lean.Meta (exp := false)], .exported),
    ("module server: public meta Lean.Parser, Std.Data.HashMap, all Lean.Elab.Command",
      init ++ #[imp `Lean.Parser (isMeta := true), imp `Std.Data.HashMap (exp := false), imp `Lean.Elab.Command (all := true) (exp := false)], .server),
    ("module exported: Lean (private) then Lean.Elab.Command (public)", init ++ #[imp `Lean (exp := false), imp `Lean.Elab.Command], .exported)]
  let mut bad := 0
  for (label, imports, level) in cases do
    Lean.enableInitializersExecution
    let (a, msA) ← Probe.timed <| importModules imports {} (leakEnv := false) (loadExts := true) (level := level)
    Lean.enableInitializersExecution
    let (b, msB) ← Probe.timed <| Leanfast.Image.sharingImport imports {} (leakEnv := false) (loadExts := true) (level := level)
    IO.println s!"{label}: stock {msA} ms, sharing {msB} ms"
    bad := bad + (← compare label a b)
  IO.println s!"total mismatches: {bad}"
  return if bad == 0 then 0 else 1
