import D.UseMain1

@[noinline] def useMain2 (n : Nat) : Nat := Dup.f (useMain1 n) + Dup.onlyMain n
