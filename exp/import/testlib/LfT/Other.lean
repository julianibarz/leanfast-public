import Lean
open Lean

/-! A second, unrelated extension: importing it before or after `LfT.Ext` changes the order of the
process-wide extension table. -/

initialize lfOtherExt : SimplePersistentEnvExtension String (Array String) ←
  registerSimplePersistentEnvExtension {
    addEntryFn := Array.push
    addImportedFn := fun ass => ass.foldl (· ++ ·) #[]
  }

elab "lf_other " s:str : command => do
  Lean.Elab.Command.liftCoreM <| modifyEnv (lfOtherExt.addEntry · s.getString)
  logInfo m!"other {lfOtherExt.getState (← getEnv)}"
