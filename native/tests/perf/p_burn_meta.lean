import TL
import TN
-- 1e5 rounds of MetaM work whose primitives are compiled in both set-ups
example : True := by
  tl_burn_meta 100000
  trivial
