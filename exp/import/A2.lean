/-
A2: the same sequence as A1 through the sharing import (module files mapped once per process).
Usage: a2 [leak]
-/
import Probe
import Leanfast.Image
open Lean

unsafe def main (args : List String) : IO UInt32 := do
  let leak := args.contains "leak"
  Lean.enableInitializersExecution
  let sysroot ← Lean.findSysroot
  Lean.initSearchPath sysroot
  Leanfast.Image.addStaticRoots #[sysroot / "lib" / "lean"]
  Probe.report "start" 0
  let step (label : String) (imports : Array Import) (opts : Options) : IO Environment := do
    Lean.enableInitializersExecution
    let (env, ms) ← Probe.timed <| Leanfast.Image.sharingImport imports opts (leakEnv := leak) (loadExts := true)
    Probe.report label ms (Probe.regionStats env)
    return env
  let e1 ← step "1 import Lean" #[{ module := `Lean }] {}
  let e2 ← step "2 import Lean.Elab.Command, Std" #[{ module := `Lean.Elab.Command }, { module := `Std }] {}
  let e3 ← step "3 import Lean (other options)" #[{ module := `Lean }] (({} : Options).setBool `pp.all true)
  let e4 ← step "4 import Lean (same as 1)" #[{ module := `Lean }] {}
  IO.println s!"constants: {e1.constants.fold (fun n _ _ => n + 1) 0} {e2.constants.fold (fun n _ _ => n + 1) 0} {e3.constants.fold (fun n _ _ => n + 1) 0} {e4.constants.fold (fun n _ _ => n + 1) 0}"
  IO.println s!"cache: {repr (← Leanfast.Image.cacheStatsRef.get)}"
  return 0
