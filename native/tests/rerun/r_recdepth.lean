import TL
import TN
-- "maximum recursion depth has been reached": a depth that Lean code counts, the same natively and
-- interpreted. Not elaborated twice.
set_option maxRecDepth 60 in
example : True := by
  tl_repeat 200 skip
  trivial
example : 1 + 1 = 2 := rfl
