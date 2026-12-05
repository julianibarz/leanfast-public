/- D2: writes the compacted state of one extension after two full imports (for looking at what differs). -/
import Probe
import Leanfast.Image
open Lean Leanfast

unsafe def main (args : List String) : IO UInt32 := do
  let [tmpDir, extName] := args | return 2
  let imports : Array Import := #[{ module := `Init }, { module := `Init, isMeta := true }, { module := `Lean }]
  let sysroot ← Lean.findSysroot
  Lean.initSearchPath sysroot
  Image.addStaticRoots #[sysroot / "lib" / "lean"]
  IO.FS.createDirAll tmpDir
  let mut i := 0
  for _ in [0:2] do
    Lean.enableInitializersExecution
    let env ← Image.sharingImport imports {} (leakEnv := true) (loadExts := true)
    let deps := env.header.regions.filter (·.isMemoryMapped)
    for ext in ← persistentEnvExtensionsRef.get do
      if ext.name.toString == extName then
        let s := ext.toEnvExtension.getState (asyncMode := .sync) env
        discard <| CompactedRegion.save (tmpDir / s!"d2-{i}.bin") `_lfcmp s.state deps none (allowClosures := true)
        discard <| CompactedRegion.save (tmpDir / s!"d2-{i}-nodeps.bin") `_lfcmp s.state #[] none (allowClosures := true)
    i := i + 1
  return 0
