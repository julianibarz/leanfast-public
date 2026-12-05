-- one long call into compiled code: `Nat.toDigits` is native, quadratic on a big number
#eval (Nat.toDigits 10 (10 ^ 1500000)).length
