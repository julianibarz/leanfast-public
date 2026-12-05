-- an `#eval` loop run by the interpreter (the definition is in this file, so it has no native code)
def spin (n acc : Nat) : Nat :=
  match n with
  | 0 => acc
  | n + 1 => spin n (acc ^^^ n)

#eval spin 4000000000 0
