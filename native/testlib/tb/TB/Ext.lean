module

public meta import Lean.Elab.Command
public import TB.Data

/-! Initializers of a base package: an `IO.Ref`, a persistent environment extension, an attribute,
an option and a trace class. -/

public meta section

open Lean

namespace TB

/-- Counts calls of `TB.bump` in this process; an initializer run twice would reset it. -/
initialize callCounter : IO.Ref Nat ← IO.mkRef 0

/-- Set by the anonymous initializer below, to check that initializers run in order. -/
initialize initLog : IO.Ref (Array String) ← IO.mkRef #[]

initialize initLog.modify (·.push "TB.Ext:1")

def bump : IO Nat := callCounter.modifyGet fun n => (n + 1, n + 1)

/-- Declarations tagged `@[tb_fact]`, with a weight. -/
initialize factExt : SimplePersistentEnvExtension (Name × Nat) (Array (Name × Nat)) ←
  registerSimplePersistentEnvExtension {
    addEntryFn := Array.push
    addImportedFn := fun ess => ess.foldl (· ++ ·) #[]
  }

syntax (name := tbFact) "tb_fact" (num)? : attr

initialize registerBuiltinAttribute {
  name := `tbFact
  descr := "records a declaration in `TB.factExt`"
  add := fun decl stx _ => do
    let w := match stx with
      | `(attr| tb_fact $n:num) => n.getNat
      | _ => 1
    modifyEnv (factExt.addEntry · (decl, w))
}

initialize initLog.modify (·.push "TB.Ext:2")

end TB

register_option tb.verbose : Bool := {
  defValue := false
  descr := "makes the test tactics report more"
}

namespace TB

initialize registerTraceClass `tb.step

def facts (env : Environment) : Array (Name × Nat) :=
  (factExt.getState env).qsort fun a b => a.1.toString < b.1.toString

end TB
