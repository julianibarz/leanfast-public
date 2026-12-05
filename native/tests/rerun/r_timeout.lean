import TL
import TN
-- A command that reaches its heartbeat limit: elaborated again, interpreted; the message is the
-- interpreter's.
set_option maxHeartbeats 1000 in
example : True := by
  tl_burn_meta 100000
  trivial
example : 1 + 1 = 2 := rfl
