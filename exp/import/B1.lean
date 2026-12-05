/-
B1: where `finalizeImport` spends time and memory for one import set (default `Lean`).
Per persistent extension: time of `addImportedFn`, heap growth, and the size of the resulting state when
written as a compacted region next to the .olean regions (= its share of an image).
Usage: b1 [Module...]
-/
import Probe
import Leanfast.Image
open Lean

unsafe def compactedSize (tmp : System.FilePath) (key : Name) (x : α) (deps : Array CompactedRegion) : IO Nat := do
  try
    let c ← CompactedRegion.save tmp key x deps none (allowClosures := true)
    Runtime.forget c
    let sz := (← tmp.metadata).byteSize.toNat
    IO.FS.removeFile tmp
    return sz
  catch e =>
    IO.println s!"  (cannot compact {key}: {e})"
    return 0

unsafe def main (args : List String) : IO UInt32 := do
  let mods := if args.isEmpty then [`Lean] else args.map (·.toName)
  let imports : Array Import := #[{ module := `Init }, { module := `Init, isMeta := true }] ++ mods.toArray.map ({ module := · })
  let sysroot ← Lean.findSysroot
  Lean.initSearchPath sysroot
  Leanfast.Image.addStaticRoots #[sysroot / "lib" / "lean"]
  let tmp : System.FilePath := s!"/tmp/lf-b1-{← IO.monoNanosNow}.tmp"
  let kb (bytes : Nat) := Probe.mb (bytes / 1024)
  -- warm the module cache so that file mapping is not counted below
  Lean.enableInitializersExecution
  let (env0, ms) ← Probe.timed <| Leanfast.Image.sharingImport imports {} (loadExts := false)
  Probe.report "first import, no extensions (maps the files)" ms
  let m0 ← Probe.mem
  Lean.enableInitializersExecution
  let (env1, msTables) ← Probe.timed <| Leanfast.Image.sharingImport imports {} (loadExts := false)
  let m1 ← Probe.mem
  Probe.report "tables only (constants, module index, imported entry arrays)" msTables
  IO.println s!"  heap growth {Probe.mb (m1.anon - m0.anon)} MB"
  Lean.enableInitializersExecution
  let (env, msFull) ← Probe.timed <| Leanfast.Image.sharingImport imports {} (loadExts := true)
  let m2 ← Probe.mem
  Probe.report "full import (tables + extension states)" msFull
  IO.println s!"  heap growth {Probe.mb (m2.anon - m1.anon)} MB; modules {env.header.modules.size}, constants {env.constants.fold (fun n _ _ => n + 1) 0}"
  let deps := env.header.regions
  let kenv := env.toKernelEnv
  IO.println s!"compacted: constant table {kb (← compactedSize tmp `c1 kenv.constants deps)} MB, const2ModIdx {kb (← compactedSize tmp `c2 kenv.const2ModIdx deps)} MB, header {kb (← compactedSize tmp `c3 env.header deps)} MB, whole environment {kb (← compactedSize tmp `c4 env deps)} MB, tables-only environment {kb (← compactedSize tmp `c5 env1 deps)} MB"
  -- per extension
  let exts ← persistentEnvExtensionsRef.get
  let mut rows : Array (Name × Nat × Nat × Nat × Nat) := #[]
  let mut keep : Array EnvExtensionState := #[]
  let mut totalUs := 0
  for ext in exts do
    let s := ext.toEnvExtension.getState (asyncMode := .sync) env
    let nEntries := s.importedEntries.foldl (init := 0) (· + ·.size)
    let before ← Probe.mem
    let t0 ← IO.monoNanosNow
    let st ← ext.addImportedFn s.importedEntries { env := env, opts := {} }
    let us := ((← IO.monoNanosNow) - t0) / 1000
    let after ← Probe.mem
    keep := keep.push st
    totalUs := totalUs + us
    let sz ← compactedSize tmp (`e ++ ext.name) st deps
    rows := rows.push (ext.name, us, after.anon - before.anon, sz, nEntries)
  IO.println s!"extensions: {exts.size}, sum of addImportedFn {totalUs / 1000} ms"
  IO.println "by time: extension | ms | heap growth MB | compacted MB | imported entries"
  for (n, us, heap, sz, k) in (rows.qsort fun a b => a.2.1 > b.2.1).extract 0 14 do
    IO.println s!"  {n} | {us / 1000}.{us % 1000 / 100} | {Probe.mb heap} | {kb sz} | {k}"
  IO.println "by compacted size:"
  for (n, us, heap, sz, k) in (rows.qsort fun a b => a.2.2.2.1 > b.2.2.2.1).extract 0 14 do
    IO.println s!"  {n} | {us / 1000}.{us % 1000 / 100} | {Probe.mb heap} | {kb sz} | {k}"
  let totSz := rows.foldl (init := 0) fun n r => n + r.2.2.2.1
  IO.println s!"sum of compacted extension states (each saved alone): {kb totSz} MB"
  let _ := (env0, keep)
  return 0
