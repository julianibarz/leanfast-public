import Lean
open Lean Elab Command

/-! Test module with `initialize` declarations of the kinds Mathlib has: an environment extension,
an option, a global reference, and a linter. -/

initialize lfTestExt : SimplePersistentEnvExtension Nat (Array Nat) ←
  registerSimplePersistentEnvExtension {
    addEntryFn := Array.push
    addImportedFn := fun ass => ass.foldl (· ++ ·) #[]
  }

register_option lft.flag : Bool := { defValue := false, descr := "leanfast test option" }

register_option linter.lftNoisy : Bool := { defValue := true, descr := "leanfast test linter" }

initialize lfCounter : IO.Ref Nat ← IO.mkRef 100

syntax (name := lfAdd) "lf_add " num : command

@[command_elab lfAdd] def elabLfAdd : CommandElab := fun stx => do
  modifyEnv (lfTestExt.addEntry · stx[1].toNat)

elab "lf_show" : command => do
  let n ← lfCounter.modifyGet fun n => (n, n + 1)
  logInfo m!"ext {lfTestExt.getState (← getEnv)} flag {lft.flag.get (← getOptions)} counter {n}"

/-- A linter that reports every `def`: visible in every file checked by a process that has run this
initializer, whether or not the file imports this module. -/
def lftLinter : Linter where
  run stx := do
    if linter.lftNoisy.get (← getOptions) && stx.isOfKind ``Lean.Parser.Command.declaration then
      logInfo m!"lft linter saw a declaration; ext has {(lfTestExt.getState (← getEnv)).size} entries"

initialize addLinter lftLinter
