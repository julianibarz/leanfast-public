import TL
import TN
-- 3e5 rounds of Expr construction, beta reduction, traversal and hashing in library code
example : True := by
  tl_burn_expr 300000
  trivial
