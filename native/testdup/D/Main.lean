/-! `Dup.f` is declared three times in this package, by `D.Main`, `D.Alt` and `Cache.Lean`, each with
another body: three modules that are never imported together, and one symbol. More modules use
`D.Main` than `D.Alt`. -/

@[noinline] def Dup.f (n : Nat) : Nat := n + 1

@[noinline] def Dup.onlyMain (n : Nat) : Nat := n * 7
