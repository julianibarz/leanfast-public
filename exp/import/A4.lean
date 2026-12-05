/-
A4: does importing write into the mapped .olean files (copy-on-write pages)?
-/
import Probe
import Leanfast.Image
open Lean

unsafe def main (args : List String) : IO UInt32 := do
  let sysroot ← Lean.findSysroot
  Lean.initSearchPath sysroot
  let imports : Array Import := #[{ module := `Init }, { module := `Init, isMeta := true }, { module := `Lean }]
  let cow (label : String) : IO Unit := do
    IO.println s!"{label}: copied-on-write inside .olean {Probe.mb (← Probe.cowIn ".olean")} MB, inside .ir {Probe.mb (← Probe.cowIn ".ir")} MB"
  Lean.enableInitializersExecution
  if args.contains "stock" then
    let env ← importModules imports {} (leakEnv := args.contains "leak") (loadExts := !args.contains "noexts")
    cow "after stock import"
    let _ := env
  else
    let env ← Leanfast.Image.sharingImport imports {} (leakEnv := args.contains "leak") (loadExts := !args.contains "noexts")
    cow "after sharing import"
    let _ := env
  Probe.report "end" 0
  return 0
