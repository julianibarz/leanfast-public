import TL

-- `TB.gcdExt` is `@[extern]` in a library: stock has no native code for it
example : True := by
  tl_gcd 12 18
  trivial

#eval TB.gcdUser 12 18
