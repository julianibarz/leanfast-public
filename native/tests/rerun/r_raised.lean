import TL
import TN
-- A proof under a limit raised for it: natively two thirds of the file's limit, a tenth of its own.
set_option maxHeartbeats 15000
set_option maxHeartbeats 100000 in
theorem raised : True := by
  tl_burn_meta 200000
  trivial
