/-
B3: two images in one process, with the stock region name (`_snap` for every file, as
`runFrontend`'s `saveSnap` does) and with a name per file.
  b3 save DIR same|own     writes images of `import Lean` and `import Lean.Elab.Command, Std` through the raw API
  b3 load DIR              maps both in a fresh process and reports where they landed and what they cost
-/
import Probe
import Leanfast.Image
open Lean Leanfast

def sets : List (String × Array Import) := [
  ("a", #[{ module := `Init }, { module := `Init, isMeta := true }, { module := `Lean }]),
  ("b", #[{ module := `Init }, { module := `Init, isMeta := true }, { module := `Lean.Elab.Command }, { module := `Std }])]

unsafe def main (args : List String) : IO UInt32 := do
  Lean.enableInitializersExecution
  let sysroot ← Lean.findSysroot
  Lean.initSearchPath sysroot
  Image.addStaticRoots #[sysroot / "lib" / "lean"]
  match args with
  | ["save", dir, mode] =>
    IO.FS.createDirAll dir
    for (name, imports) in sets do
      Lean.enableInitializersExecution
      let env ← Image.sharingImport imports {} (loadExts := true)
      let key := if mode == "same" then `_snap else Name.mkSimple s!"_img_{name}"
      let (c, ms) ← Probe.timed <| CompactedRegion.save (dir ++ "/" ++ name ++ ".img") key env
        (env.header.regions.filter (·.isMemoryMapped)) none (allowClosures := true)
      let _ := c
      Probe.report s!"saved {name} under region name {key}" ms
    return 0
  | ["load", dir] =>
    Probe.report "start" 0
    let mut keep : Array Environment := #[]
    for (name, imports) in sets do
      let closure ← Image.closureOf (← searchPathRef.get) imports .private
      let before ← Probe.mem
      let ((env, region), ms) ← Probe.timed <|
        CompactedRegion.read (α := Environment) (dir ++ "/" ++ name ++ ".img") closure.staticRegions
      let after ← Probe.mem
      Probe.report s!"loaded {name}: mapped at its own address = {region.isMemoryMapped}, size {Probe.mb (region.size.toNat / 1024)} MB" ms
      IO.println s!"    heap growth {Probe.mb (after.anon - before.anon)} MB; constants {env.constants.fold (fun n _ _ => n + 1) 0}"
      keep := keep.push env
    let _ := keep
    return 0
  | _ => IO.eprintln "usage: b3 save DIR same|own | b3 load DIR"; return 2
