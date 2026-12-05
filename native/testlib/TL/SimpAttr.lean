module

public meta import Lean.Meta.Tactic.Simp.Attr
public meta import Lean.Meta.Tactic.Simp.RegisterCommand

/-! A simp set, registered by an initializer. -/

public meta section

/-- Simp lemmas of the test package. -/
register_simp_attr tl_simps
