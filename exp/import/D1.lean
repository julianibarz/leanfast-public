/-
D1: is the comparison used by `Config.verify` stable? Two full imports of one header in one process are
compared with `Image.compareStates`; any difference reported here is not caused by derivation.
Usage: d1 TMPDIR [Module...]
-/
import Probe
import Leanfast.Image
open Lean Leanfast

unsafe def main (args : List String) : IO UInt32 := do
  let tmpDir :: mods := args | return 2
  let mods := if mods.isEmpty then [`Lean] else mods.map (·.toName)
  let imports : Array Import := #[{ module := `Init }, { module := `Init, isMeta := true }] ++ mods.toArray.map ({ module := · })
  let sysroot ← Lean.findSysroot
  Lean.initSearchPath sysroot
  Image.addStaticRoots #[sysroot / "lib" / "lean"]
  IO.FS.createDirAll tmpDir
  let tmp : System.FilePath := tmpDir / "d1.tmp"
  for leak in [false, true] do
    Lean.enableInitializersExecution
    let a ← Image.sharingImport imports {} (leakEnv := leak) (loadExts := true)
    Lean.enableInitializersExecution
    let b ← Image.sharingImport imports {} (leakEnv := false) (loadExts := true)
    let m0 ← Probe.mem
    let (diffs, ms) ← Probe.timed <| Image.compareStates tmp a b
    let m1 ← Probe.mem
    IO.println s!"first import leaked={leak}: {diffs.size} differences in {ms} ms, heap growth {Probe.mb (m1.anon - m0.anon)} MB"
    for d in diffs do IO.println s!"  {d}"
  return 0
